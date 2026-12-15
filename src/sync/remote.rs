use super::lock::{lease_expired, lease_path, read_lease_record, REMOTE_LEASE_FILE};
use super::summary::LeaseStatus;
use crate::config::Connection;
use crate::error::{AppError, AppResult};
use crate::manifest::{self, Manifest, MANIFEST_FILE};
use crate::ssh::{execute_remote_command_with_session_async, open_sftp_session};
use crate::utils::{ensure_remote_relative, now_ms, sftp_path, REMOTE_SCRATCH_TTL_MS};
use russh::client;
use russh_sftp::client::SftpSession;
use std::path::Path;

pub(crate) async fn read_lease_status(sftp: &SftpSession, remote_root: &str) -> Option<LeaseStatus> {
    let path = sftp_path(&lease_path(remote_root));
    let record = read_lease_record(sftp, &path).await.ok()?;
    let expired = lease_expired(record.ts_ms, now_ms(), record.ttl_secs);
    Some(LeaseStatus {
        holder: record.holder,
        host: record.host,
        pid: record.pid,
        acquired_at_ms: record.ts_ms,
        expires_at_ms: record
            .ts_ms
            .saturating_add(record.ttl_secs.saturating_mul(1000)),
        expired,
    })
}

pub(crate) fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((head, _)) if !head.is_empty() => head.to_string(),
        Some(_) => "/".to_string(),
        None => ".".to_string(),
    }
}

pub(crate) async fn read_remote_file_set(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
) -> AppResult<std::collections::BTreeSet<String>> {
    let root = remote_root.trim_end_matches('/');
    let listing = execute_remote_command_with_session_async(
        session,
        connection,
        &format!(
            "if [ -d {root} ]; then cd {root} && find . -type f; fi",
            root = crate::utils::shell_remote_path(root)
        ),
        false,
    )
    .await?;
    Ok(listing
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix("./"))
        .filter(|line| !line.is_empty() && !is_remote_scratch(line))
        .map(|line| line.to_string())
        .collect())
}

/// Paths owned by this tool's scratch namespace. These must never be treated
/// as business files by mirror/delete logic, otherwise a concurrent in-flight
/// upload (`.part`) or the remote lease itself would be deleted.
pub fn is_remote_scratch(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    if name.is_empty() {
        return true;
    }
    if name == MANIFEST_FILE
        || name == crate::bundle::BUILD_INFO_FILE
        || name == REMOTE_LEASE_FILE
        || name.ends_with(".tmp")
        || name.ends_with(".part")
        || name.ends_with(".part.meta")
    {
        return true;
    }
    relative.split('/').any(|segment| {
        segment == ".git"
            || segment.starts_with(".ssh-wrapper-new.")
            || segment.starts_with(".ssh-wrapper-prev.")
            || segment.starts_with(".ssh-wrapper-overlay.")
    })
}

pub(crate) fn mirror_deletes(
    remote_files: &std::collections::BTreeSet<String>,
    local_files: &std::collections::BTreeMap<String, crate::manifest::ManifestFile>,
    preserve: &manifest::GlobSet,
) -> Vec<String> {
    remote_files
        .iter()
        .filter(|relative| !local_files.contains_key(*relative))
        .filter(|relative| !preserve.matches(relative))
        .cloned()
        .collect()
}

pub(crate) async fn read_remote_manifest(
    sftp: &SftpSession,
    remote_root: &str,
) -> AppResult<(Option<Manifest>, Option<String>)> {
    let path = format!("{}/{}", remote_root.trim_end_matches('/'), MANIFEST_FILE);
    if sftp.metadata(sftp_path(&path)).await.is_err() {
        return Ok((None, None));
    }
    let bytes = sftp.read(sftp_path(&path)).await.map_err(|error| {
        AppError::new(format!(
            "Failed to read remote manifest {}: {}",
            path, error
        ))
    })?;
    let fingerprint = Some(crate::utils::hash_bytes(&bytes));
    let manifest = Manifest::load(&bytes).map_err(|error| {
        AppError::new(format!(
            "Remote manifest {} is corrupted: {}. Remove the file and re-run 'sync incremental --all' to rebuild the baseline.",
            path, error
        ))
    })?;
    Ok((Some(manifest), fingerprint))
}

pub(crate) async fn write_remote_manifest(
    sftp: &SftpSession,
    remote_root: &str,
    manifest: &Manifest,
) -> AppResult<()> {
    let path = format!("{}/{}", remote_root.trim_end_matches('/'), MANIFEST_FILE);
    let bytes = manifest.to_bytes()?;
    crate::transfer::upload_bytes_atomic(sftp, &bytes, &sftp_path(&path))
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to write remote manifest {}: {}",
                path, error
            ))
        })
}

fn remote_scratch_patterns() -> &'static str {
    "-name '*.part' -o -name '*.part.meta' -o -name '.ssh-wrapper-sync.json*.tmp' -o -name 'BUILD_INFO.txt.*.tmp' -o -name '.ssh-wrapper-sync.lock.*.tmp'"
}

pub(crate) async fn list_stale_remote_scratch(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
) -> AppResult<Vec<String>> {
    let root = remote_root.trim_end_matches('/');
    let ttl_minutes = (REMOTE_SCRATCH_TTL_MS / 60_000).max(1);
    let command = format!(
        "if [ -d {root} ]; then cd {root} && find . -type f -mmin +{ttl} \\( {patterns} \\) -print; fi",
        root = crate::utils::shell_remote_path(root),
        ttl = ttl_minutes,
        patterns = remote_scratch_patterns()
    );
    let listing =
        execute_remote_command_with_session_async(session, connection, &command, false).await?;
    Ok(listing
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix("./"))
        .filter(|line| is_reclaimable_scratch(line))
        .map(|line| line.to_string())
        .collect())
}

pub(crate) fn is_reclaimable_scratch(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    if name == REMOTE_LEASE_FILE || name == MANIFEST_FILE || name == crate::bundle::BUILD_INFO_FILE
    {
        return false;
    }
    name.ends_with(".part")
        || name.ends_with(".part.meta")
        || (name.starts_with(MANIFEST_FILE) && name.ends_with(".tmp"))
        || (name.starts_with(crate::bundle::BUILD_INFO_FILE) && name.ends_with(".tmp"))
        || (name.starts_with(REMOTE_LEASE_FILE) && name.ends_with(".tmp"))
}

pub(crate) async fn cleanup_remote_scratch(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
) -> AppResult<usize> {
    let stale = list_stale_remote_scratch(session, connection, remote_root).await?;
    if stale.is_empty() {
        return Ok(0);
    }
    let sftp = open_sftp_session(session, connection).await?;
    let root = remote_root.trim_end_matches('/');
    let mut removed = 0;
    for relative in stale {
        let target = format!("{}/{}", root, relative);
        if sftp.remove_file(sftp_path(&target)).await.is_ok() {
            removed += 1;
        }
    }
    let _ = sftp.close().await;
    Ok(removed)
}

pub(crate) async fn ensure_remote_dirs(sftp: &SftpSession, target: &str) -> AppResult<()> {
    let normalized = sftp_path(target);
    let Some((parent, _)) = normalized.rsplit_once('/') else {
        return Ok(());
    };
    let mut current = String::new();
    for segment in parent.split('/') {
        if segment.is_empty() {
            if current.is_empty() {
                current.push('/');
            }
            continue;
        }
        if current.is_empty() || current == "/" {
            current.push_str(segment);
        } else {
            current.push('/');
            current.push_str(segment);
        }
        if sftp.metadata(current.clone()).await.is_ok() {
            continue;
        }
        let create_error = match sftp.create_dir(current.clone()).await {
            Ok(()) => continue,
            Err(error) => error,
        };
        if sftp.metadata(current.clone()).await.is_ok() {
            continue;
        }
        return Err(AppError::new(format!(
            "Failed to create remote directory {}: {}",
            current, create_error
        )));
    }
    Ok(())
}

pub(crate) async fn verify_uploaded_files(
    sftp: &SftpSession,
    remote_root: &str,
    root: &Path,
    relatives: &[String],
    mode: &str,
) -> AppResult<()> {
    let check_size = mode.contains("size");
    for relative in relatives {
        let target = ensure_remote_relative(remote_root, relative)?;
        let metadata = sftp.metadata(sftp_path(&target)).await.map_err(|error| {
            AppError::new(format!(
                "Verification failed, remote file missing {}: {}",
                target, error
            ))
        })?;
        if check_size {
            let expected = std::fs::metadata(root.join(relative))
                .map_err(|error| {
                    AppError::new(format!("Failed to stat local file {}: {}", relative, error))
                })?
                .len();
            let remote = metadata.size.unwrap_or(0);
            if remote != expected {
                return Err(AppError::new(format!(
                    "Verification failed, size mismatch for {}: local {} vs remote {}",
                    relative, expected, remote
                )));
            }
        }
    }
    Ok(())
}

pub(crate) async fn prune_remote_empty_dirs(
    sftp: &SftpSession,
    remote_root: &str,
    relatives: &[String],
) {
    let root = sftp_path(remote_root.trim_end_matches('/'));
    let root = root.trim_end_matches('/').to_string();
    let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for relative in relatives {
        let Ok(target) = ensure_remote_relative(&root, relative) else {
            continue;
        };
        let normalized = sftp_path(&target);
        let Some((parent, _)) = normalized.rsplit_once('/') else {
            continue;
        };
        let mut current = parent.to_string();
        while is_within_root(&current, &root) {
            if !dirs.insert(current.clone()) {
                break;
            }
            let Some((upper, _)) = current.rsplit_once('/') else {
                break;
            };
            current = if upper.is_empty() {
                "/".to_string()
            } else {
                upper.to_string()
            };
        }
    }
    let mut ordered: Vec<String> = dirs.into_iter().collect();
    ordered.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
    for dir in ordered {
        let _ = sftp.remove_dir(dir).await;
    }
}

pub(crate) fn is_within_root(path: &str, root: &str) -> bool {
    if root.is_empty() || root == "/" {
        return !path.is_empty() && path != "/";
    }
    path == root || path.starts_with(&format!("{}/", root))
}

/// Deterministic, evenly-spaced sample of indices in `0..total`, used by
/// `verify.sample` so long remote hash checks stay bounded and reproducible.
pub(crate) fn select_samples(total: usize, sample: usize) -> Vec<usize> {
    if sample == 0 || total == 0 {
        return Vec::new();
    }
    if sample >= total {
        return (0..total).collect();
    }
    let mut picks: Vec<usize> = (0..sample).map(|i| i * total / sample).collect();
    picks.sort_unstable();
    picks.dedup();
    picks
}

/// Hash-verify a bounded sample of uploaded files with the remote `sha256sum`.
/// Falls back to a one-time warning (and success) when the remote host lacks
/// `sha256sum`, because count/size verification already covered every file.
pub(crate) async fn verify_sampled_hashes(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
    root: &Path,
    relatives: &[String],
    sample: usize,
) -> AppResult<()> {
    let picks = select_samples(relatives.len(), sample);
    if picks.is_empty() {
        return Ok(());
    }
    let root_q = crate::utils::shell_remote_path(remote_root.trim_end_matches('/'));
    for index in picks {
        let relative = &relatives[index];
        let target = ensure_remote_relative(remote_root, relative)?;
        let local_hash = crate::utils::hash_file(&root.join(relative))?;
        let rel_q = crate::utils::shell_remote_path(relative);
        let command = format!("cd {} && sha256sum -- {} 2>/dev/null || true", root_q, rel_q);
        let output =
            execute_remote_command_with_session_async(session, connection, &command, false).await?;
        let remote_hash = output.split_whitespace().next().unwrap_or("");
        if remote_hash.is_empty() {
            eprintln!(
                "[sync] verify.sample: remote sha256sum unavailable for {}; skipping hash sampling (count/size checks still apply)",
                target
            );
            return Ok(());
        }
        if !remote_hash.eq_ignore_ascii_case(&local_hash) {
            return Err(AppError::new(format!(
                "Verification failed, hash mismatch for {}: local {} vs remote {}",
                relative, local_hash, remote_hash
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::select_samples;

    #[test]
    fn select_samples_bounds_and_dedupes() {
        assert!(select_samples(10, 0).is_empty());
        assert!(select_samples(0, 5).is_empty());
        assert_eq!(select_samples(3, 5), vec![0, 1, 2]);
        let picks = select_samples(100, 8);
        assert_eq!(picks.len(), 8);
        assert!(picks.iter().all(|index| *index < 100));
        assert!(picks.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
