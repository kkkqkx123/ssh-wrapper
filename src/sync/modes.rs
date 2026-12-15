use super::lock::{baseline_changed, profile_lock_path, refresh_remote_lease, RemoteLease};
use super::profile::{effective_staging, SyncProfile};
use super::remote::{
    ensure_remote_dirs, mirror_deletes, prune_remote_empty_dirs, read_remote_file_set,
    read_remote_manifest, verify_sampled_hashes, verify_uploaded_files, write_remote_manifest,
};
use super::summary::{ConcurrencyStatus, SyncSummary};
use crate::bundle::{self, BundleOptions};
use crate::config::Connection;
use crate::error::{AppError, AppResult};
use crate::manifest::{self, Manifest, PathFilter};
use crate::ssh::open_sftp_session;
use crate::transfer::upload_file_with_sftp_async;
use crate::utils::{
    ensure_local_path_allowed, ensure_remote_relative, now_ms, path_absolute, sftp_path,
    FileLockGuard,
};
use russh::client;
use std::fs;
use std::path::{Path, PathBuf};

const LEASE_REFRESH_EVERY_FILES: usize = 50;
const LEASE_REFRESH_INTERVAL_MS: u64 = 5 * 60 * 1000;

/// Remote capabilities a bundle deploy requires for the given strip setting.
pub(crate) fn required_caps(strip_components: usize) -> Vec<&'static str> {
    let mut needs = vec![crate::probe::CAP_TAR];
    if strip_components > 0 {
        needs.push(crate::probe::CAP_TAR_STRIP);
    }
    needs
}

pub(crate) fn local_root(profile: &SyncProfile) -> AppResult<PathBuf> {
    let root = profile
        .local_root
        .as_deref()
        .ok_or_else(|| AppError::new("sync profile is missing localRoot"))?;
    let absolute = path_absolute(Path::new(root))?;
    if !absolute.is_dir() {
        return Err(AppError::new(format!(
            "localRoot is not a directory: {}",
            absolute.display()
        )));
    }
    Ok(absolute)
}

/// Guard against a surprising first `delete=mirror` run: when the remote root
/// has no manifest baseline yet but already contains files, the change set is
/// computed from git only, so files present locally but absent from the git
/// change set would otherwise be silently deleted. Surface a loud warning (the
/// human `--allow-delete` gate still applies) so operators run `--all` or
/// `--dry-run` first.
pub(crate) fn mirror_first_run_warning(
    has_baseline: bool,
    remote_file_count: usize,
    all: bool,
) -> Option<String> {
    if !has_baseline && remote_file_count > 0 && !all {
        Some(format!(
            "[sync] warning: delete=mirror with no remote manifest baseline and {} existing remote \
             file(s). Only git-changed files are uploaded this run; run `sync incremental --all` \
             first, or `--dry-run` to review the deletion set before applying.",
            remote_file_count
        ))
    } else {
        None
    }
}

pub(crate) async fn bundle_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &super::SyncCli,
    profile: &SyncProfile,
    lease: Option<&RemoteLease>,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    ensure_local_path_allowed(connection, &root)?;
    bundle::ensure_bundle_root(profile.remote_root.trim())?;
    let remote_root = profile.remote_root.trim().to_string();
    let staging = profile
        .staging_dir
        .clone()
        .unwrap_or_else(|| super::remote::remote_parent(&remote_root));
    let probe = crate::probe::RemoteCapabilities::probe(session, connection).await;
    if let Some(error) = &probe.error {
        return Err(AppError::new(format!(
            "failed to probe remote capabilities: {}",
            error
        )));
    }
    let caps = &probe.caps;
    let missing = caps.missing_required(&required_caps(profile.bundle.strip_components as usize));
    if !missing.is_empty() {
        if cli.dry_run {
            eprintln!(
                "[sync] dry-run: remote host is missing required tools: {} \
                 (a real run would fail)",
                missing.join(", ")
            );
        } else {
            return Err(crate::probe::missing_tools_error(&missing));
        }
    }
    let requested = profile.bundle.format.clone();
    let local_zstd = bundle::local_tool_available("zstd");
    let local_gzip = bundle::local_tool_available("gzip");
    let format = bundle::choose_bundle_format(&requested, caps.tar_zstd, local_zstd, local_gzip);
    if format != requested {
        eprintln!(
            "[sync] bundle format {} degraded to {} (compressor unavailable on one side)",
            requested, format
        );
    }
    let opts = BundleOptions {
        format,
        name_template: profile.bundle.name_template.clone(),
        strategy: profile.bundle.strategy.clone(),
        strip_components: profile.bundle.strip_components as usize,
        build_info: profile.bundle.build_info,
        git_ref: profile.bundle.git_ref.clone(),
        keep_packages: profile.bundle.keep_packages,
        include: profile.include.clone(),
        exclude: profile.exclude.clone(),
        preserve: profile.preserve.clone(),
        verify_mode: profile.verify.mode.clone(),
    };
    eprintln!(
        "[sync] building {} package from {} (ref={})",
        opts.format,
        root.display(),
        cli.git_ref
            .as_deref()
            .or(opts.git_ref.as_deref())
            .unwrap_or("worktree")
    );
    let mut built = bundle::build_package(&root, &opts, cli.git_ref.as_deref())?;
    built.manifest.profile = Some(cli.profile.clone());
    if let Some(active) = lease {
        refresh_remote_lease(session, connection, active).await?;
    }
    let lease_parts = lease.map(|active| (active.path.as_str(), active.nonce.as_str()));
    let deploy_result = bundle::deploy(
        session,
        connection,
        &opts,
        &built,
        &remote_root,
        &staging,
        cli.dry_run,
        cli.keep_prev,
        lease_parts,
        caps,
    )
    .await;
    if let Some(dir) = built.local_path.parent() {
        if dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("ssh-wrapper-bundle-"))
        {
            let _ = fs::remove_dir_all(dir);
        }
    }
    let report = deploy_result?;
    Ok(SyncSummary {
        mode: cli.mode.clone(),
        profile: cli.profile.clone(),
        connection: connection.name.clone(),
        files_put: report.files,
        files_deleted: 0,
        bytes: report.bytes,
        dry_run: cli.dry_run,
        verified: report.verified,
        changed: true,
        verification: Some(profile.verify.mode.clone()),
        package: Some(report),
        diff: None,
        concurrency: None,
    })
}

pub(crate) async fn incremental_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &super::SyncCli,
    profile: &SyncProfile,
    lease: Option<&RemoteLease>,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    ensure_local_path_allowed(connection, &root)?;
    let remote_root = profile.remote_root.trim().to_string();
    let filter = PathFilter::new(profile.include.clone(), profile.exclude.clone(), false)?;
    let sftp = open_sftp_session(session, connection).await?;
    let (previous_manifest, previous_fingerprint) =
        read_remote_manifest(&sftp, &remote_root).await?;
    let previous = previous_manifest.unwrap_or_default();

    let source = profile.source.as_deref().unwrap_or("git").to_string();
    let source = if source == "git" && !root.join(".git").exists() {
        if !cli.json {
            eprintln!(
                "[sync] {} is not a git repository, using manifest baseline",
                root.display()
            );
        }
        "manifest".to_string()
    } else {
        source
    };

    let mut puts: Vec<String>;
    let mut deletes: Vec<String>;
    let mut head: Option<String> = previous.sha.clone();
    let preserve = manifest::GlobSet::new(&profile.preserve)?;
    if profile.delete == "mirror" {
        if !cli.allow_delete {
            return Err(AppError::new(
                "delete=mirror requires --allow-delete and a reviewed --dry-run first",
            ));
        }
        let probe = crate::probe::RemoteCapabilities::probe(session, connection).await;
        if let Some(error) = &probe.error {
            return Err(AppError::new(format!(
                "failed to probe remote capabilities: {}",
                error
            )));
        }
        let missing = probe.caps.missing_required(&[crate::probe::CAP_FIND]);
        if !missing.is_empty() {
            return Err(crate::probe::missing_tools_error(&missing));
        }
        let local = manifest::scan_local(&root, &filter, false)?;
        let remote_files = read_remote_file_set(session, connection, &remote_root).await?;
        if let Some(warning) =
            mirror_first_run_warning(previous_fingerprint.is_some(), remote_files.len(), cli.all)
        {
            if !cli.json {
                eprintln!("{}", warning);
            }
        }
        deletes = mirror_deletes(&remote_files, &local, &preserve);
        if source == "git" {
            let changes = manifest::git_changes(&root, cli.since.as_deref(), cli.all, &filter)?;
            head = changes.head.clone().or(head);
            puts = changes.put;
        } else {
            let diff = manifest::diff_manifest(&previous, &local);
            puts = diff.added;
            puts.extend(diff.modified);
        }
    } else if source == "git" {
        let changes = manifest::git_changes(&root, cli.since.as_deref(), cli.all, &filter)?;
        head = changes.head.clone().or(head);
        puts = changes.put;
        deletes = if profile.delete == "none" {
            Vec::new()
        } else {
            changes.deleted
        };
        deletes.retain(|path| !preserve.matches(path));
    } else {
        let current = manifest::scan_local(&root, &filter, false)?;
        let diff = manifest::diff_manifest(&previous, &current);
        puts = diff.added;
        puts.extend(diff.modified);
        deletes = if profile.delete == "none" {
            Vec::new()
        } else {
            diff.deleted
        };
        deletes.retain(|path| !preserve.matches(path));
    }

    let bytes: u64 = puts
        .iter()
        .filter_map(|relative| fs::metadata(root.join(relative)).ok())
        .map(|metadata| metadata.len())
        .sum();

    if cli.dry_run {
        for path in &puts {
            eprintln!("PUT {}", path);
        }
        for path in &deletes {
            eprintln!("DEL {}", path);
        }
    }

    if puts.is_empty() && deletes.is_empty() {
        let _ = sftp.close().await;
        eprintln!("[sync] nothing to sync; remote is up to date");
        return Ok(SyncSummary {
            mode: cli.mode.clone(),
            profile: cli.profile.clone(),
            connection: connection.name.clone(),
            files_put: 0,
            files_deleted: 0,
            bytes: 0,
            dry_run: cli.dry_run,
            verified: false,
            changed: false,
            verification: Some(profile.verify.mode.clone()),
            package: None,
            diff: None,
            concurrency: None,
        });
    }

    let mut verified = false;
    if !cli.dry_run {
        if let Some(active) = lease {
            refresh_remote_lease(session, connection, active).await?;
        }
        let mut last_refresh_ms = now_ms();
        let mut since_refresh_files: usize = 0;
        for relative in &puts {
            let absolute = manifest::local_path(&root, relative)?;
            let target = ensure_remote_relative(&remote_root, relative)
                .map_err(|error| AppError::new(format!("{}: {}", relative, error)))?;
            ensure_remote_dirs(&sftp, &target).await?;
            upload_file_with_sftp_async(&sftp, connection, &absolute, &sftp_path(&target)).await?;
            since_refresh_files += 1;
            if let Some(active) = lease {
                let now = now_ms();
                if since_refresh_files >= LEASE_REFRESH_EVERY_FILES
                    || now.saturating_sub(last_refresh_ms) >= LEASE_REFRESH_INTERVAL_MS
                {
                    refresh_remote_lease(session, connection, active).await?;
                    last_refresh_ms = now;
                    since_refresh_files = 0;
                }
            }
        }
        for relative in &deletes {
            let target = ensure_remote_relative(&remote_root, relative)?;
            if let Err(error) = sftp.remove_file(sftp_path(&target)).await {
                return Err(AppError::new(format!(
                    "Failed to delete remote file {}: {}",
                    target, error
                )));
            }
            eprintln!("DEL {}", relative);
        }
        prune_remote_empty_dirs(&sftp, &remote_root, &deletes).await;
        if profile.verify.mode != "none" {
            verify_uploaded_files(&sftp, &remote_root, &root, &puts, &profile.verify.mode).await?;
        }
        if profile.verify.sample > 0 {
            verify_sampled_hashes(
                session,
                connection,
                &remote_root,
                &root,
                &puts,
                profile.verify.sample,
            )
            .await?;
        }
        let current = manifest::scan_local(&root, &filter, false)?;
        let mut files = current;
        if source == "git" {
            let mut keep: std::collections::BTreeSet<String> =
                previous.files.keys().cloned().collect();
            keep.extend(puts.iter().cloned());
            files.retain(|key, _| keep.contains(key));
        }
        let manifest = Manifest {
            profile: Some(cli.profile.clone()),
            sha: head,
            git_ref: cli.since.clone(),
            mode: Some("incremental".to_string()),
            files,
            ..Manifest::default()
        };
        let (_, current_fingerprint) = read_remote_manifest(&sftp, &remote_root).await?;
        if baseline_changed(&previous_fingerprint, &current_fingerprint) {
            let _ = sftp.close().await;
            return Err(AppError::conflict(
                crate::error::CODE_SYNC_BASELINE_CHANGED,
                "the remote manifest changed while this sync was running; aborting instead of overwriting the newer baseline",
            )
            .with_detail("profile", cli.profile.clone())
            .with_detail("remoteRoot", remote_root.clone())
            .with_detail(
                "hint",
                "re-run once the other writer finishes; this run's uploads are already present remotely",
            ));
        }
        if let Some(active) = lease {
            refresh_remote_lease(session, connection, active).await?;
        }
        write_remote_manifest(&sftp, &remote_root, &manifest).await?;
        verified = profile.verify.mode != "none";
    }
    let _ = sftp.close().await;

    Ok(SyncSummary {
        mode: cli.mode.clone(),
        profile: cli.profile.clone(),
        connection: connection.name.clone(),
        files_put: puts.len(),
        files_deleted: deletes.len(),
        bytes,
        dry_run: cli.dry_run,
        verified,
        changed: true,
        verification: Some(profile.verify.mode.clone()),
        package: None,
        diff: None,
        concurrency: None,
    })
}

pub(crate) async fn artifact_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &super::SyncCli,
    profile: &SyncProfile,
    lease: Option<&RemoteLease>,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    ensure_local_path_allowed(connection, &root)?;
    let remote_root = profile.remote_root.trim().to_string();
    let filter = PathFilter::new(profile.include.clone(), profile.exclude.clone(), true)?;
    let files = manifest::scan_local(&root, &filter, false)?;
    if files.is_empty() {
        return Err(AppError::new(
            "artifact include list matched no local files",
        ));
    }
    let deny = manifest::GlobSet::new(&profile.deny)?;
    for relative in files.keys() {
        if deny.matches(relative) {
            return Err(AppError::new(format!(
                "artifact file rejected by deny list: {}",
                relative
            )));
        }
    }
    let bytes = files.values().map(|file| file.size).sum::<u64>();
    if cli.dry_run {
        for relative in files.keys() {
            eprintln!("PUT {}", relative);
        }
    }
    let mut verified = !cli.dry_run;
    if !cli.dry_run {
        if let Some(active) = lease {
            refresh_remote_lease(session, connection, active).await?;
        }
        let sftp = open_sftp_session(session, connection).await?;
        let relatives: Vec<String> = files.keys().cloned().collect();
        let mut last_refresh_ms = now_ms();
        let mut since_refresh_files: usize = 0;
        for relative in &relatives {
            let absolute = root.join(relative);
            let target = ensure_remote_relative(&remote_root, relative)?;
            ensure_remote_dirs(&sftp, &target).await?;
            upload_file_with_sftp_async(&sftp, connection, &absolute, &sftp_path(&target)).await?;
            since_refresh_files += 1;
            if let Some(active) = lease {
                let now = now_ms();
                if since_refresh_files >= LEASE_REFRESH_EVERY_FILES
                    || now.saturating_sub(last_refresh_ms) >= LEASE_REFRESH_INTERVAL_MS
                {
                    refresh_remote_lease(session, connection, active).await?;
                    last_refresh_ms = now;
                    since_refresh_files = 0;
                }
            }
        }
        if profile.verify.mode != "none" {
            verify_uploaded_files(&sftp, &remote_root, &root, &relatives, &profile.verify.mode)
                .await?;
        }
        if profile.verify.sample > 0 {
            verify_sampled_hashes(
                session,
                connection,
                &remote_root,
                &root,
                &relatives,
                profile.verify.sample,
            )
            .await?;
        }
        let _ = sftp.close().await;
        verified = profile.verify.mode != "none";
    }
    Ok(SyncSummary {
        mode: cli.mode.clone(),
        profile: cli.profile.clone(),
        connection: connection.name.clone(),
        files_put: files.len(),
        files_deleted: 0,
        bytes,
        dry_run: cli.dry_run,
        verified,
        changed: true,
        verification: Some(profile.verify.mode.clone()),
        package: None,
        diff: None,
        concurrency: None,
    })
}

pub(crate) async fn status_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &super::SyncCli,
    profile: &SyncProfile,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    ensure_local_path_allowed(connection, &root)?;
    let remote_root = profile.remote_root.trim().to_string();
    let filter = PathFilter::new(
        profile.include.clone(),
        profile.exclude.clone(),
        profile.effective_kind() == "artifact",
    )?;
    let current = manifest::scan_local(&root, &filter, false)?;
    let sftp = open_sftp_session(session, connection).await?;
    let (previous, _) = read_remote_manifest(&sftp, &remote_root).await?;
    let previous = previous.unwrap_or_default();
    let remote_lease = super::remote::read_lease_status(&sftp, &remote_root).await;
    let _ = sftp.close().await;
    let mut stale_scratch =
        match super::remote::list_stale_remote_scratch(session, connection, &remote_root).await {
            Ok(items) => items.len(),
            Err(error) => {
                if !cli.json {
                    eprintln!(
                        "[sync] warning: could not scan stale scratch under {}: {}",
                        remote_root, error
                    );
                }
                0
            }
        };
    let staging = effective_staging(profile, &remote_root);
    if staging.trim_end_matches('/') != remote_root.trim_end_matches('/') {
        match super::remote::list_stale_remote_scratch(session, connection, &staging).await {
            Ok(items) => stale_scratch += items.len(),
            Err(error) => {
                if !cli.json {
                    eprintln!(
                        "[sync] warning: could not scan stale scratch under {}: {}",
                        staging, error
                    );
                }
            }
        }
    }
    let lock_path = profile_lock_path(&cli.global.config_path, &cli.profile)?;
    let local_lock_held = FileLockGuard::is_locked_by_other(&lock_path).unwrap_or(false);
    let diff = manifest::diff_manifest(&previous, &current);
    if diff.is_empty() {
        eprintln!("[sync] local tree matches the remote manifest");
    }
    let bytes: u64 = diff
        .added
        .iter()
        .chain(diff.modified.iter())
        .filter_map(|relative| current.get(relative))
        .map(|file| file.size)
        .sum();
    Ok(SyncSummary {
        mode: cli.mode.clone(),
        profile: cli.profile.clone(),
        connection: connection.name.clone(),
        files_put: diff.added.len() + diff.modified.len(),
        files_deleted: diff.deleted.len(),
        bytes,
        dry_run: true,
        verified: true,
        changed: !diff.is_empty(),
        verification: None,
        package: None,
        diff: Some(diff),
        concurrency: Some(ConcurrencyStatus {
            local_lock_held,
            local_lock_path: Some(lock_path.display().to_string()),
            remote_lease,
            stale_scratch,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::required_caps;
    use crate::probe::{CAP_TAR, CAP_TAR_STRIP};

    #[test]
    fn required_caps_adds_strip_only_when_needed() {
        assert_eq!(required_caps(0), vec![CAP_TAR]);
        assert_eq!(required_caps(1), vec![CAP_TAR, CAP_TAR_STRIP]);
    }
}
