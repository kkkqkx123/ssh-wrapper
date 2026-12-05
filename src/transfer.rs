use crate::config::{Connection, UploadResumeMeta};
use crate::error::{AppError, AppResult};
use crate::ssh::{connect_russh, open_sftp_session, RusshClient};
use russh::client;
use russh::Disconnect;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use std::fs;
use std::io::SeekFrom;
use std::path::Path;
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub const TRANSFER_CHUNK_BYTES: usize = 1024 * 1024;
const TRANSFER_MAX_RETRIES: usize = 3;

pub fn temporary_remote_path(remote_path: &str) -> String {
    format!("{}.part", remote_path)
}

pub fn temporary_remote_meta_path(remote_path: &str) -> String {
    format!("{}.part.meta", remote_path)
}

pub fn build_upload_resume_meta(metadata: &std::fs::Metadata) -> UploadResumeMeta {
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    UploadResumeMeta {
        file_size: metadata.len(),
        modified_ms,
        chunk_bytes: TRANSFER_CHUNK_BYTES,
    }
}

pub async fn upload_file_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let result = upload_file_with_sftp_async(&sftp, connection, local_path, remote_path).await;
    let _ = sftp.close().await;
    result
}

pub async fn upload_file_with_sftp_async(
    sftp: &SftpSession,
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
) -> AppResult<()> {
    let local_metadata = fs::metadata(local_path)?;
    let resume_meta = build_upload_resume_meta(&local_metadata);
    let file_size = resume_meta.file_size;
    let temp_remote_path = temporary_remote_path(remote_path);
    let temp_remote_meta_path = temporary_remote_meta_path(remote_path);
    let mut last_error: Option<AppError> = None;

    for attempt in 1..=TRANSFER_MAX_RETRIES {
        let upload_result = upload_file_once(
            sftp,
            connection,
            local_path,
            remote_path,
            &temp_remote_path,
            &temp_remote_meta_path,
            &resume_meta,
            file_size,
            attempt,
        )
        .await;

        match upload_result {
            Ok(()) => return Ok(()),
            Err(error) if attempt < TRANSFER_MAX_RETRIES => {
                eprintln!(
                    "Upload failed (attempt {}/{}), retrying: {}",
                    attempt + 1,
                    TRANSFER_MAX_RETRIES,
                    error
                );
                last_error = Some(error);
            }
            Err(error) => last_error = Some(error),
        }
    }

    Err(AppError::new(format!(
        "Upload failed after {} attempts: {}",
        TRANSFER_MAX_RETRIES,
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    )))
}

#[allow(clippy::too_many_arguments)]
async fn upload_file_once(
    sftp: &SftpSession,
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
    temp_remote_path: &str,
    temp_remote_meta_path: &str,
    resume_meta: &UploadResumeMeta,
    file_size: u64,
    attempt: usize,
) -> AppResult<()> {
    ensure_upload_resume_meta(sftp, temp_remote_path, temp_remote_meta_path, resume_meta).await?;
    let resume_offset = resolve_upload_resume_offset(sftp, temp_remote_path, file_size).await?;
    let mut local_file = tokio::fs::File::open(local_path).await?;
    if resume_offset > 0 {
        local_file.seek(SeekFrom::Start(resume_offset)).await?;
        eprintln!(
            "Resuming upload from offset {} / {} bytes",
            resume_offset, file_size
        );
    }

    let open_flags = if resume_offset > 0 {
        OpenFlags::CREATE | OpenFlags::APPEND | OpenFlags::WRITE
    } else {
        OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE
    };
    let mut remote_file = sftp
        .open_with_flags(temp_remote_path.to_string(), open_flags)
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to open remote temp file on {}: {}",
                connection.name, error
            ))
        })?;

    let mut buffer = vec![0_u8; TRANSFER_CHUNK_BYTES];
    let mut uploaded = resume_offset;
    print_upload_progress(uploaded, file_size, attempt)?;
    loop {
        let read_bytes = local_file.read(&mut buffer).await?;
        if read_bytes == 0 {
            break;
        }
        remote_file.write_all(&buffer[..read_bytes]).await?;
        remote_file.flush().await?;
        uploaded += read_bytes as u64;
        print_upload_progress(uploaded, file_size, attempt)?;
    }

    remote_file.shutdown().await?;
    verify_remote_temp_size(sftp, temp_remote_path, file_size).await?;
    if let Err(first) = sftp
        .rename(temp_remote_path.to_string(), remote_path.to_string())
        .await
    {
        let _ = sftp.remove_file(remote_path.to_string()).await;
        sftp.rename(temp_remote_path.to_string(), remote_path.to_string())
            .await
            .map_err(|retry| {
                AppError::new(format!(
                    "Failed to rename temp file on {}: {} (rename: {})",
                    connection.name, retry, first
                ))
            })?;
    }
    let _ = sftp.remove_file(temp_remote_meta_path.to_string()).await;
    eprintln!("Upload completed: {} bytes", file_size);
    Ok(())
}

async fn ensure_upload_resume_meta(
    sftp: &SftpSession,
    temp_remote_path: &str,
    temp_remote_meta_path: &str,
    resume_meta: &UploadResumeMeta,
) -> AppResult<()> {
    let expected = serde_json::to_vec(resume_meta)?;
    let current = sftp.read(temp_remote_meta_path.to_string()).await.ok();
    if current.as_deref() == Some(expected.as_slice()) {
        return Ok(());
    }

    let _ = sftp.remove_file(temp_remote_path.to_string()).await;
    let _ = sftp.remove_file(temp_remote_meta_path.to_string()).await;
    let mut meta_file = sftp
        .open_with_flags(
            temp_remote_meta_path.to_string(),
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
        )
        .await
        .map_err(|error| {
            AppError::new(format!("Failed to open resume metadata file: {}", error))
        })?;
    meta_file
        .write_all(&expected)
        .await
        .map_err(|error| AppError::new(format!("Failed to write resume metadata: {}", error)))?;
    meta_file.shutdown().await.map_err(|error| {
        AppError::new(format!("Failed to close resume metadata file: {}", error))
    })?;
    Ok(())
}

async fn resolve_upload_resume_offset(
    sftp: &SftpSession,
    temp_remote_path: &str,
    file_size: u64,
) -> AppResult<u64> {
    let metadata = match sftp.metadata(temp_remote_path.to_string()).await {
        Ok(metadata) => metadata,
        Err(_) => return Ok(0),
    };
    let remote_size = metadata.size.unwrap_or(0);
    if remote_size == file_size {
        return Ok(remote_size);
    }
    if remote_size < file_size {
        return Ok(remote_size);
    }
    let _ = sftp.remove_file(temp_remote_path.to_string()).await;
    Ok(0)
}

async fn verify_remote_temp_size(
    sftp: &SftpSession,
    temp_remote_path: &str,
    expected_size: u64,
) -> AppResult<()> {
    let metadata = sftp
        .metadata(temp_remote_path.to_string())
        .await
        .map_err(|error| AppError::new(format!("Failed to stat remote temp file: {}", error)))?;
    let actual_size = metadata.size.unwrap_or(0);
    if actual_size != expected_size {
        return Err(AppError::new(format!(
            "Remote file size mismatch: expected {}, got {}",
            expected_size, actual_size
        )));
    }
    Ok(())
}

fn print_upload_progress(uploaded: u64, total: u64, attempt: usize) -> AppResult<()> {
    if total == 0 {
        eprintln!("Uploading empty file (attempt {})", attempt);
        return Ok(());
    }
    let percent = uploaded.saturating_mul(100) / total;
    eprintln!(
        "Upload progress: {}% ({}/{} bytes, attempt {})",
        percent, uploaded, total, attempt
    );
    Ok(())
}

pub async fn upload_bytes_with_sftp_async(
    sftp: &SftpSession,
    bytes: &[u8],
    remote_path: &str,
) -> AppResult<()> {
    let mut remote_file = sftp
        .open_with_flags(
            remote_path.to_string(),
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
        )
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to open remote file {}: {}",
                remote_path, error
            ))
        })?;
    remote_file.write_all(bytes).await?;
    remote_file.shutdown().await?;
    Ok(())
}

/// Per-process/per-tick temp name so two writers never share the same scratch
/// file. `remote_path` is already an SFTP path (see `utils::sftp_path`).
pub fn unique_remote_temp_path(remote_path: &str) -> String {
    format!("{}.{}.tmp", remote_path, crate::utils::unique_tmp_tag())
}

/// Atomic byte upload: write a unique temp file, then rename into place. Falls
/// back to remove+rename for servers without POSIX overwrite-rename.
pub async fn upload_bytes_atomic(
    sftp: &SftpSession,
    bytes: &[u8],
    remote_path: &str,
) -> AppResult<()> {
    let temp_path = unique_remote_temp_path(remote_path);
    upload_bytes_with_sftp_async(sftp, bytes, &temp_path).await?;
    if let Err(error) = sftp
        .rename(temp_path.clone(), remote_path.to_string())
        .await
    {
        let _ = sftp.remove_file(remote_path.to_string()).await;
        sftp.rename(temp_path.clone(), remote_path.to_string())
            .await
            .map_err(|retry_error| {
                AppError::new(format!(
                    "Failed to finalize remote file {} -> {}: {} (rename: {})",
                    temp_path, remote_path, retry_error, error
                ))
            })?;
    }
    Ok(())
}

// --- download ---

pub async fn download_file_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let result = download_file_with_sftp_async(&sftp, connection, remote_path, local_path).await;
    let _ = sftp.close().await;
    result
}

pub async fn download_file_with_sftp_async(
    sftp: &SftpSession,
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
) -> AppResult<()> {
    let mut remote_file = sftp.open(remote_path.to_string()).await.map_err(|error| {
        AppError::new(format!(
            "Failed to open remote file on {}: {}",
            connection.name, error
        ))
    })?;
    let mut local_file = tokio::fs::File::create(local_path).await?;
    tokio::io::copy(&mut remote_file, &mut local_file).await?;
    local_file.shutdown().await?;
    Ok(())
}

// --- async wrappers ---

pub async fn upload_path_async(
    configs: &[Connection],
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<()> {
    let session = connect_russh(configs, connection, host_key).await?;
    let result = if local_path.is_dir() {
        upload_directory_with_session_async(&session, connection, local_path, remote_path).await
    } else {
        upload_file_with_session_async(&session, connection, local_path, remote_path).await
    };
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

pub async fn download_path_async(
    configs: &[Connection],
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<()> {
    let session = connect_russh(configs, connection, host_key).await?;
    let sftp = open_sftp_session(&session, connection).await?;
    let remote_is_dir = sftp
        .metadata(remote_path.to_string())
        .await
        .map(|file| file.is_dir())
        .unwrap_or(false);
    let result = if remote_is_dir {
        download_directory_with_sftp_async(&sftp, connection, remote_path, local_path).await
    } else {
        download_file_with_sftp_async(&sftp, connection, remote_path, local_path).await
    };
    let _ = sftp.close().await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

// --- directory transfer ---

pub async fn upload_directory_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    local_dir: &Path,
    remote_dir: &str,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let result = upload_directory_with_sftp_async(&sftp, connection, local_dir, remote_dir).await;
    let _ = sftp.close().await;
    result
}

pub async fn download_directory_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_dir: &str,
    local_dir: &Path,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let result = download_directory_with_sftp_async(&sftp, connection, remote_dir, local_dir).await;
    let _ = sftp.close().await;
    result
}

async fn upload_directory_with_sftp_async(
    sftp: &SftpSession,
    connection: &Connection,
    local_dir: &Path,
    remote_dir: &str,
) -> AppResult<()> {
    if !local_dir.is_dir() {
        return Err(AppError::new(format!(
            "Local path is not a directory: {}",
            local_dir.display()
        )));
    }
    let _ = sftp.create_dir(remote_dir.to_string()).await;
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    collect_local_entries(local_dir, local_dir, &mut files, &mut dirs)?;
    for relative in &dirs {
        let remote_sub = join_remote(remote_dir, relative);
        let _ = sftp.create_dir(remote_sub).await;
    }
    for (local_file, relative) in &files {
        let remote_target = join_remote(remote_dir, relative);
        eprintln!("Uploading {} -> {}", local_file.display(), remote_target);
        upload_file_with_sftp_async(sftp, connection, local_file, &remote_target).await?;
    }
    eprintln!("Directory upload completed: {} file(s)", files.len());
    Ok(())
}

fn collect_local_entries(
    root: &Path,
    current: &Path,
    files: &mut Vec<(std::path::PathBuf, String)>,
    dirs: &mut Vec<String>,
) -> AppResult<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") || name.ends_with(".part.meta") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map(|item| item.to_string_lossy().to_string())
            .unwrap_or(name);
        if path.is_dir() {
            dirs.push(relative);
            collect_local_entries(root, &path, files, dirs)?;
        } else if path.is_file() {
            files.push((path, relative));
        }
    }
    Ok(())
}

async fn download_directory_with_sftp_async(
    sftp: &SftpSession,
    connection: &Connection,
    remote_dir: &str,
    local_dir: &Path,
) -> AppResult<()> {
    fs::create_dir_all(local_dir)?;
    let mut file_count = 0_u64;
    download_dir_recursive(sftp, connection, remote_dir, local_dir, &mut file_count).await?;
    eprintln!("Directory download completed: {} file(s)", file_count);
    Ok(())
}

async fn download_dir_recursive(
    sftp: &SftpSession,
    connection: &Connection,
    remote_dir: &str,
    local_dir: &Path,
    file_count: &mut u64,
) -> AppResult<()> {
    let entries = sftp
        .read_dir(remote_dir.to_string())
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to list remote directory {}: {}",
                remote_dir, error
            ))
        })?;
    for entry in entries {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let remote_child = join_remote(remote_dir, &name);
        let local_child = local_dir.join(&name);
        if entry.metadata().is_dir() {
            fs::create_dir_all(&local_child)?;
            Box::pin(download_dir_recursive(
                sftp,
                connection,
                &remote_child,
                &local_child,
                file_count,
            ))
            .await?;
        } else {
            if let Some(parent) = local_child.parent() {
                fs::create_dir_all(parent)?;
            }
            eprintln!("Downloading {} -> {}", remote_child, local_child.display());
            download_file_with_sftp_async(sftp, connection, &remote_child, &local_child).await?;
            *file_count += 1;
        }
    }
    Ok(())
}

fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{}{}", dir, name)
    } else {
        format!("{}/{}", dir, name)
    }
}

// --- sync wrappers ---

pub fn upload_file(
    configs: &[Connection],
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<()> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    runtime.block_on(upload_path_async(
        configs,
        connection,
        local_path,
        remote_path,
        host_key,
    ))
}

pub fn download_file(
    configs: &[Connection],
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
    _timeout_ms: u64,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<()> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    runtime.block_on(download_path_async(
        configs,
        connection,
        remote_path,
        local_path,
        host_key,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_paths_stay_stable_across_processes() {
        assert_eq!(temporary_remote_path("/data/x"), "/data/x.part");
        assert_eq!(temporary_remote_meta_path("/data/x"), "/data/x.part.meta");
    }

    #[test]
    fn atomic_temp_paths_are_unique_and_pid_tagged() {
        let first = unique_remote_temp_path("/data/manifest.json");
        let second = unique_remote_temp_path("/data/manifest.json");
        assert!(first.starts_with("/data/manifest.json."));
        assert!(first.ends_with(".tmp"));
        assert!(first.contains(&std::process::id().to_string()));
        assert_ne!(first, second);
    }
}
