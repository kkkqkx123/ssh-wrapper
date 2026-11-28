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
    let local_metadata = fs::metadata(local_path)?;
    let resume_meta = build_upload_resume_meta(&local_metadata);
    let file_size = resume_meta.file_size;
    let temp_remote_path = temporary_remote_path(remote_path);
    let temp_remote_meta_path = temporary_remote_meta_path(remote_path);
    let mut last_error: Option<AppError> = None;

    for attempt in 1..=TRANSFER_MAX_RETRIES {
        let sftp = open_sftp_session(session, connection).await?;
        let upload_result = upload_file_once(
            &sftp,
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
        let _ = sftp.close().await;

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
    let _ = sftp.remove_file(remote_path.to_string()).await;
    sftp.rename(temp_remote_path.to_string(), remote_path.to_string())
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to rename temp file on {}: {}",
                connection.name, error
            ))
        })?;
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
    let current = match sftp.read(temp_remote_meta_path.to_string()).await {
        Ok(bytes) => Some(bytes),
        Err(_) => None,
    };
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
        .map_err(|error| AppError::new(format!("Failed to open resume metadata file: {}", error)))?;
    meta_file
        .write_all(&expected)
        .await
        .map_err(|error| AppError::new(format!("Failed to write resume metadata: {}", error)))?;
    meta_file
        .shutdown()
        .await
        .map_err(|error| AppError::new(format!("Failed to close resume metadata file: {}", error)))?;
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

// --- download ---

pub async fn download_file_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let mut remote_file = sftp.open(remote_path.to_string()).await.map_err(|error| {
        AppError::new(format!(
            "Failed to open remote file on {}: {}",
            connection.name, error
        ))
    })?;
    let mut local_file = tokio::fs::File::create(local_path).await?;
    tokio::io::copy(&mut remote_file, &mut local_file).await?;
    local_file.shutdown().await?;
    let _ = sftp.close().await;
    Ok(())
}

// --- async wrappers ---

pub async fn upload_file_async(
    configs: &[Connection],
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
) -> AppResult<()> {
    let session = connect_russh(configs, connection).await?;
    let result =
        upload_file_with_session_async(&session, connection, local_path, remote_path).await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

pub async fn download_file_async(
    configs: &[Connection],
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
) -> AppResult<()> {
    let session = connect_russh(configs, connection).await?;
    let result =
        download_file_with_session_async(&session, connection, remote_path, local_path).await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

// --- sync wrappers ---

pub fn upload_file(
    configs: &[Connection],
    connection: &Connection,
    local_path: &Path,
    remote_path: &str,
) -> AppResult<()> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    runtime.block_on(upload_file_async(
        configs,
        connection,
        local_path,
        remote_path,
    ))
}

pub fn download_file(
    configs: &[Connection],
    connection: &Connection,
    remote_path: &str,
    local_path: &Path,
    timeout_ms: u64,
) -> AppResult<()> {
    crate::utils::run_with_timeout(
        timeout_ms,
        download_file_async(configs, connection, remote_path, local_path),
    )
}
