use crate::config::Connection;
use crate::error::{AppError, AppResult};
use crate::ssh::open_sftp_session;
use crate::utils::{now_ms, path_absolute, sftp_path, FileLockGuard};
use rand_core::{OsRng, RngCore};
use russh::client;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub const REMOTE_LEASE_FILE: &str = ".ssh-wrapper-sync.lock";
const LEASE_READ_RETRIES: usize = 3;

pub(crate) fn should_take_local_lock(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

pub(crate) fn should_take_remote_lease(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

pub(crate) fn profile_lock_path(config_path: &Path, profile: &str) -> AppResult<PathBuf> {
    let absolute = path_absolute(config_path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| AppError::new("Failed to determine config directory"))?;
    Ok(parent.join("locks").join(format!(
        "sync-{}.lock",
        crate::utils::sanitize_component(profile)
    )))
}

pub(crate) fn acquire_profile_lock(config_path: &Path, profile: &str) -> AppResult<FileLockGuard> {
    let path = profile_lock_path(config_path, profile)?;
    match FileLockGuard::try_acquire(&path)? {
        Some(guard) => Ok(guard),
        None => Err(AppError::conflict(
            crate::error::CODE_SYNC_LOCK_HELD,
            format!(
                "another sync is already running for profile '{}' (or a stale process holds the lock)",
                profile
            ),
        )
        .with_detail("profile", profile)
        .with_detail("lockPath", path.display().to_string())
        .with_detail(
            "hint",
            "wait for it to finish, or run 'ssh-wrapper sync status <profile>' to inspect",
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeaseRecord {
    pub(crate) holder: String,
    pub(crate) host: String,
    pub(crate) pid: u32,
    pub(crate) ts_ms: u64,
    pub(crate) ttl_secs: u64,
    pub(crate) nonce: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteLease {
    pub(crate) path: String,
    pub(crate) nonce: String,
}

fn new_nonce() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{:02x}", byte)).collect()
}

pub(crate) fn lease_expired(ts_ms: u64, now_ms: u64, ttl_secs: u64) -> bool {
    now_ms.saturating_sub(ts_ms) > ttl_secs.saturating_mul(1000)
}

pub(crate) fn baseline_changed(previous: &Option<String>, current: &Option<String>) -> bool {
    previous != current
}

pub(crate) fn lease_path(remote_root: &str) -> String {
    format!(
        "{}/{}",
        remote_root.trim_end_matches('/'),
        REMOTE_LEASE_FILE
    )
}

pub(crate) async fn read_lease_record(sftp: &SftpSession, path: &str) -> AppResult<LeaseRecord> {
    let mut last_error = String::new();
    for _ in 0..LEASE_READ_RETRIES {
        let bytes = sftp.read(path.to_string()).await.map_err(|error| {
            AppError::new(format!("Failed to read remote lease {}: {}", path, error))
        })?;
        match serde_json::from_slice::<LeaseRecord>(&bytes) {
            Ok(record) => return Ok(record),
            Err(error) => {
                last_error = error.to_string();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    Err(AppError::new(format!(
        "Remote lease {} is corrupted: {}. Remove it with --break-lock.",
        path, last_error
    )))
}

fn lease_conflict(record: &LeaseRecord, path: &str) -> AppError {
    AppError::conflict(
        crate::error::CODE_SYNC_LEASE_HELD,
        format!(
            "remote lease is held by {}@{} (pid {})",
            record.holder, record.host, record.pid
        ),
    )
    .with_detail("leasePath", path.to_string())
    .with_detail("holder", record.holder.clone())
    .with_detail("host", record.host.clone())
    .with_detail("pid", record.pid)
    .with_detail("acquiredAtMs", record.ts_ms)
    .with_detail(
        "expiresAtMs",
        record
            .ts_ms
            .saturating_add(record.ttl_secs.saturating_mul(1000)),
    )
    .with_detail(
        "hint",
        "wait for the holder to finish; only use --break-lock if you are sure the process is dead",
    )
}

pub(crate) async fn acquire_remote_lease(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
    profile: &str,
    ttl_secs: u64,
    break_lock: bool,
) -> AppResult<Option<RemoteLease>> {
    let root = remote_root.trim_end_matches('/');
    let path = lease_path(root);
    let sftp = open_sftp_session(session, connection).await?;
    super::remote::ensure_remote_dirs(&sftp, &format!("{}/.lease-probe", root)).await?;
    let result =
        acquire_lease_with_sftp(&sftp, connection, profile, &path, ttl_secs, break_lock).await;
    let _ = sftp.close().await;
    result.map(Some)
}

async fn acquire_lease_with_sftp(
    sftp: &SftpSession,
    connection: &Connection,
    profile: &str,
    path: &str,
    ttl_secs: u64,
    break_lock: bool,
) -> AppResult<RemoteLease> {
    let record = LeaseRecord {
        holder: profile.to_string(),
        host: connection.host.clone(),
        pid: std::process::id(),
        ts_ms: now_ms(),
        ttl_secs,
        nonce: new_nonce(),
    };
    let bytes = serde_json::to_vec(&record)?;
    let target = sftp_path(path);
    if break_lock {
        match read_lease_record(sftp, &target).await {
            Ok(existing) => eprintln!(
                "[sync] --break-lock: dropping lease held by {}@{} (pid {})",
                existing.holder, existing.host, existing.pid
            ),
            Err(_) => eprintln!(
                "[sync] --break-lock: removing unreadable remote lease {}",
                path
            ),
        }
        let _ = sftp.remove_file(target.clone()).await;
    }
    let mut created = match sftp
        .open_with_flags(
            target.clone(),
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
        )
        .await
    {
        Ok(mut file) => {
            let outcome: AppResult<()> = async {
                file.write_all(&bytes).await?;
                file.shutdown().await?;
                Ok(())
            }
            .await;
            if let Err(write_error) = outcome {
                let owned_by_other = read_lease_record(sftp, &target)
                    .await
                    .ok()
                    .is_some_and(|observed| observed.nonce != record.nonce);
                if !owned_by_other {
                    let _ = sftp.remove_file(target.clone()).await;
                }
                return Err(write_error);
            }
            true
        }
        Err(_) => false,
    };
    if created {
        // Servers with lax CREATE|EXCL may let two writers in; confirm we own it.
        match read_lease_record(sftp, &target).await {
            Ok(observed) if observed.nonce == record.nonce => {}
            _ => created = false,
        }
    }
    if created {
        return Ok(RemoteLease {
            path: target,
            nonce: record.nonce,
        });
    }
    if sftp.metadata(target.clone()).await.is_err() {
        return Err(AppError::new(format!(
            "Failed to create remote lease {}: unknown SFTP error",
            path
        )));
    }
    let existing = read_lease_record(sftp, &target).await?;
    let expired = lease_expired(existing.ts_ms, now_ms(), existing.ttl_secs);
    if !break_lock && !expired {
        return Err(lease_conflict(&existing, path));
    }
    if !break_lock {
        eprintln!(
            "[sync] preempting expired remote lease held by {}@{} (pid {})",
            existing.holder, existing.host, existing.pid
        );
    }
    let mut claimed = record;
    claimed.nonce = new_nonce();
    crate::transfer::upload_bytes_atomic(sftp, &serde_json::to_vec(&claimed)?, &target).await?;
    let observed = read_lease_record(sftp, &target).await?;
    if observed.nonce != claimed.nonce {
        return Err(AppError::conflict(
            crate::error::CODE_SYNC_LEASE_HELD,
            "lost the remote lease to another process while preempting it",
        )
        .with_detail("leasePath", path.to_string())
        .with_detail("holder", observed.holder)
        .with_detail(
            "hint",
            "re-run; if it keeps failing, inspect 'sync status' and consider --break-lock",
        ));
    }
    Ok(RemoteLease {
        path: target,
        nonce: claimed.nonce,
    })
}

pub(crate) async fn refresh_remote_lease(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    lease: &RemoteLease,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    let result = refresh_lease_with_sftp(&sftp, lease).await;
    let _ = sftp.close().await;
    result
}

async fn refresh_lease_with_sftp(sftp: &SftpSession, lease: &RemoteLease) -> AppResult<()> {
    let mut record = read_lease_record(sftp, &lease.path).await?;
    if record.nonce != lease.nonce {
        return Err(AppError::conflict(
            crate::error::CODE_SYNC_LEASE_HELD,
            "the remote lease is no longer owned by this process",
        )
        .with_detail("leasePath", lease.path.clone())
        .with_detail("holder", record.holder)
        .with_detail(
            "hint",
            "another sync preempted this lease (likely an expired TTL); raise lockTtlSecs for long runs",
        ));
    }
    record.ts_ms = now_ms();
    crate::transfer::upload_bytes_atomic(sftp, &serde_json::to_vec(&record)?, &lease.path).await
}

pub(crate) async fn release_remote_lease(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    lease: &RemoteLease,
) -> AppResult<()> {
    let sftp = open_sftp_session(session, connection).await?;
    if let Ok(bytes) = sftp.read(lease.path.clone()).await {
        if let Ok(record) = serde_json::from_slice::<LeaseRecord>(&bytes) {
            if record.nonce == lease.nonce {
                let _ = sftp.remove_file(lease.path.clone()).await;
            }
        }
    }
    let _ = sftp.close().await;
    Ok(())
}
