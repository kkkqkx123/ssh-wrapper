use crate::config::Connection;
use crate::error::{AppError, AppResult};
use crate::manifest::{self, Manifest, PathFilter, MANIFEST_FILE};
use crate::probe::RemoteCapabilities;
use crate::ssh::execute_remote_command_with_session_async;
use crate::utils::{
    ensure_remote_relative, format_bytes, sftp_path, shell_remote_path, REMOTE_SCRATCH_TTL_MS,
};
use russh_sftp::client::SftpSession;
use russh::client;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const BUILD_INFO_FILE: &str = "BUILD_INFO.txt";
const DEFAULT_FORMAT: &str = "tar.zst";

#[derive(Debug, Clone)]
pub struct BundleOptions {
    pub format: String,
    pub name_template: String,
    pub strategy: String,
    pub strip_components: usize,
    pub build_info: bool,
    pub git_ref: Option<String>,
    pub keep_packages: usize,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub preserve: Vec<String>,
    pub verify_mode: String,
}

impl Default for BundleOptions {
    fn default() -> Self {
        Self {
            format: DEFAULT_FORMAT.to_string(),
            name_template: "bundle-{sha}.tar.zst".to_string(),
            strategy: "overlay".to_string(),
            strip_components: 1,
            build_info: true,
            git_ref: None,
            keep_packages: 2,
            include: Vec::new(),
            exclude: Vec::new(),
            preserve: Vec::new(),
            verify_mode: "count+size".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltPackage {
    pub local_path: PathBuf,
    pub name: String,
    pub format: String,
    pub manifest: Manifest,
    pub sha: String,
    pub build_info: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleReport {
    pub package: String,
    pub format: String,
    pub sha: String,
    pub files: usize,
    pub bytes: u64,
    pub verified: bool,
    pub strategy: String,
    pub remote_root: String,
}

/// Pick the bundle format from both ends' compression support. The chain is
/// `tar.zst -> tar.gz -> tar`; it degrades instead of failing when a compressor
/// is missing locally or on the remote host.
pub fn choose_bundle_format(
    requested: &str,
    remote_zstd: bool,
    local_zstd: bool,
    local_gzip: bool,
) -> String {
    let chosen = match requested {
        "tar.zst" if remote_zstd && local_zstd => "tar.zst",
        "tar.zst" | "tar.gz" if local_gzip => "tar.gz",
        "tar.zst" | "tar.gz" => "tar",
        other => other,
    };
    chosen.to_string()
}

/// Whether an archiver/compressor exists on the local host.
pub fn local_tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

pub fn adjust_name(name: &str, format: &str) -> String {
    let base = name
        .trim_end_matches(".tar.zst")
        .trim_end_matches(".tar.gz")
        .trim_end_matches(".tar");
    match format {
        "tar" => format!("{}.tar", base),
        "tar.gz" => format!("{}.tar.gz", base),
        _ => format!("{}.tar.zst", base),
    }
}

pub fn package_name(template: &str, sha: &str, format: &str) -> String {
    adjust_name(&template.replace("{sha}", sha), format)
}

pub fn build_package(
    local_root: &Path,
    opts: &BundleOptions,
    reference_override: Option<&str>,
) -> AppResult<BuiltPackage> {
    if !local_root.is_dir() {
        return Err(AppError::new(format!(
            "localRoot is not a directory: {}",
            local_root.display()
        )));
    }
    let format = opts.format.as_str();
    if !matches!(format, "tar" | "tar.gz" | "tar.zst") {
        return Err(AppError::new(format!(
            "Unsupported bundle format: {} (expected tar, tar.gz or tar.zst)",
            format
        )));
    }
    let reference = reference_override
        .or(opts.git_ref.as_deref())
        .unwrap_or("worktree")
        .to_string();
    let filter = PathFilter::new(opts.include.clone(), opts.exclude.clone(), false)?;
    let temp_dir = std::env::temp_dir().join(format!(
        "ssh-wrapper-bundle-{}-{}",
        std::process::id(),
        unix_seconds()
    ));
    fs::create_dir_all(&temp_dir)?;
    let raw_tar = temp_dir.join("bundle.tar");

    let manifest_files = if reference == "worktree" {
        build_worktree_tar(local_root, opts, &raw_tar)?;
        manifest::scan_local(local_root, &filter, false)?
    } else {
        build_ref_tar(local_root, &reference, &raw_tar, opts.strip_components)?;
        let mut files = manifest::git_ls_tree(local_root, &reference)?;
        files.retain(|path, _| filter.keep(path));
        files
    };
    let sha = resolve_sha(local_root, &reference, &raw_tar)?;

    let name = package_name(&opts.name_template, &sha, format);
    let final_path = temp_dir.join(&name);
    compress(&raw_tar, &final_path, format)?;
    let _ = fs::remove_file(&raw_tar);

    let mut manifest = Manifest {
        profile: None,
        sha: Some(sha.clone()),
        git_ref: Some(reference.clone()),
        mode: Some("bundle".to_string()),
        ..Manifest::default()
    };
    manifest.files = manifest_files;

    let build_info = if opts.build_info {
        Some(build_info_text(local_root, &sha, &reference, &manifest))
    } else {
        None
    };

    if !final_path.exists() {
        return Err(AppError::new(format!(
            "Package was not created: {}",
            final_path.display()
        )));
    }
    Ok(BuiltPackage {
        local_path: final_path,
        name,
        format: format.to_string(),
        manifest,
        sha,
        build_info,
    })
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn resolve_sha(root: &Path, reference: &str, raw_tar: &Path) -> AppResult<String> {
    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--short"])
        .arg(if reference == "worktree" {
            "HEAD"
        } else {
            reference
        })
        .output()
    {
        if output.status.success() {
            let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !sha.is_empty() {
                return Ok(sha);
            }
        }
    }
    let digest = crate::utils::hash_file(raw_tar)?;
    Ok(digest.chars().take(12).collect())
}

fn build_worktree_tar(root: &Path, opts: &BundleOptions, raw_tar: &Path) -> AppResult<()> {
    let mut command = Command::new("tar");
    command.arg("-cf").arg(raw_tar).arg("-C").arg(root);
    let mut patterns = opts.exclude.clone();
    patterns.push(".git".to_string());
    patterns.push(MANIFEST_FILE.to_string());
    for pattern in patterns {
        if pattern.trim().is_empty() {
            continue;
        }
        command.arg(format!("--exclude={}", pattern));
        if !pattern.contains('/') {
            command.arg(format!("--exclude=*/{}", pattern));
        }
    }
    command.arg(".");
    run_command(&mut command, "tar")
}

fn build_ref_tar(
    root: &Path,
    reference: &str,
    raw_tar: &Path,
    strip_components: usize,
) -> AppResult<()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(["archive", "--format=tar"]);
    if strip_components > 0 {
        command.arg("--prefix=ssh-wrapper-bundle/");
    }
    command.arg("-o").arg(raw_tar).arg(reference);
    run_command(&mut command, "git archive")
}

fn compress(raw_tar: &Path, final_path: &Path, format: &str) -> AppResult<()> {
    match format {
        "tar" => fs::rename(raw_tar, final_path).map_err(AppError::from),
        "tar.gz" => {
            let mut command = Command::new("gzip");
            command.arg("-kf").arg(raw_tar);
            run_command(&mut command, "gzip")?;
            let gz = PathBuf::from(format!("{}.gz", raw_tar.display()));
            fs::rename(&gz, final_path).map_err(AppError::from)
        }
        _ => {
            let mut command = Command::new("zstd");
            command
                .arg("-q")
                .arg("-f")
                .arg("-o")
                .arg(final_path)
                .arg(raw_tar);
            run_command(&mut command, "zstd")?;
            let _ = fs::remove_file(raw_tar);
            Ok(())
        }
    }
}

fn run_command(command: &mut Command, label: &str) -> AppResult<()> {
    let output = command.output().map_err(|error| {
        AppError::new(format!(
            "Failed to run {}: {}. Install it or disable this bundle format.",
            label, error
        ))
    })?;
    if !output.status.success() {
        return Err(AppError::new(format!(
            "{} failed: {}",
            label,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn build_info_text(root: &Path, sha: &str, reference: &str, manifest: &Manifest) -> String {
    let branch = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--short"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let toolchain = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "rustc unavailable".to_string());
    let rustc = toolchain
        .strip_prefix("rustc ")
        .unwrap_or(&toolchain)
        .trim();
    [
        format!("sha={}", sha),
        format!("ref={}", reference),
        format!("branch={}", branch),
        format!("dirty={}", if status.is_empty() { "false" } else { "true" }),
        format!("date={}Z", unix_seconds()),
        format!("files={}", manifest.file_count()),
        format!("bytes={}", manifest.total_bytes()),
        format!("local_rustc={}", rustc),
        String::from("status:"),
        status,
    ]
    .join("\n")
}

async fn read_manifest_fingerprint(
    sftp: &SftpSession,
    manifest_remote: &str,
) -> AppResult<Option<String>> {
    if sftp
        .metadata(sftp_path(manifest_remote))
        .await
        .is_err()
    {
        return Ok(None);
    }
    let bytes = sftp.read(sftp_path(manifest_remote)).await.map_err(|error| {
        AppError::new(format!(
            "Failed to read remote manifest {}: {}",
            manifest_remote, error
        ))
    })?;
    Ok(Some(crate::utils::hash_bytes(&bytes)))
}

async fn refresh_lease_via_sftp(sftp: &SftpSession, lease_path: &str, lease_nonce: &str) -> AppResult<()> {
    let bytes = sftp.read(lease_path.to_string()).await.map_err(|error| {
        AppError::new(format!("Failed to read remote lease {}: {}", lease_path, error))
    })?;
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        AppError::new(format!(
            "Remote lease {} is corrupted: {}. Remove it with --break-lock.",
            lease_path, error
        ))
    })?;
    if value.get("nonce").and_then(|item| item.as_str()) != Some(lease_nonce) {
        return Err(AppError::conflict(
            crate::error::CODE_SYNC_LEASE_HELD,
            "the remote lease is no longer owned by this process",
        )
        .with_detail("leasePath", lease_path.to_string())
        .with_detail(
            "hint",
            "another sync preempted this lease (likely an expired TTL); raise lockTtlSecs for long runs",
        ));
    }
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "tsMs".to_string(),
            serde_json::Value::from(crate::utils::now_ms()),
        );
    }
    let refreshed = serde_json::to_vec(&value)?;
    crate::transfer::upload_bytes_atomic(sftp, &refreshed, lease_path).await
}

#[allow(clippy::too_many_arguments)]
pub async fn deploy(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    opts: &BundleOptions,
    built: &BuiltPackage,
    remote_root: &str,
    staging_dir: &str,
    dry_run: bool,
    keep_prev: bool,
    lease: Option<(&str, &str)>,
    caps: &RemoteCapabilities,
) -> AppResult<BundleReport> {
    let package_remote = format!("{}/{}", staging_dir.trim_end_matches('/'), built.name);
    if dry_run {
        eprintln!(
            "Would upload {} ({}) to {} and extract into {} [{}]",
            built.name,
            format_bytes(built.manifest.total_bytes()),
            package_remote,
            remote_root,
            opts.strategy
        );
        return Ok(BundleReport {
            package: built.name.clone(),
            format: built.format.clone(),
            sha: built.sha.clone(),
            files: built.manifest.file_count(),
            bytes: built.manifest.total_bytes(),
            verified: false,
            strategy: opts.strategy.clone(),
            remote_root: remote_root.to_string(),
        });
    }

    let sftp = crate::ssh::open_sftp_session(session, connection).await?;
    let manifest_remote_early = format!("{}/{}", remote_root.trim_end_matches('/'), MANIFEST_FILE);
    let baseline_before = read_manifest_fingerprint(&sftp, &manifest_remote_early).await?;
    exec_checked(
        session,
        connection,
        &format!("mkdir -p {}", shell_remote_path(staging_dir)),
    )
    .await?;
    cleanup_staging_scratch(session, connection, staging_dir, keep_prev).await;
    crate::transfer::upload_file_with_sftp_async(
        &sftp,
        connection,
        &built.local_path,
        &sftp_path(&package_remote),
    )
    .await?;

    let listing = exec_checked(
        session,
        connection,
        &format!("tar -tf {}", shell_remote_path(&package_remote)),
    )
    .await?;
    let entries = validate_tar_entries(&listing)?;
    if entries.len() != built.manifest.file_count() {
        return Err(AppError::new(format!(
            "Package entry count {} does not match manifest file count {}",
            entries.len(),
            built.manifest.file_count()
        )));
    }
    if let Some((lease_path, lease_nonce)) = lease {
        refresh_lease_via_sftp(&sftp, lease_path, lease_nonce).await?;
    }
    // Swap replaces the whole root, so a post-swap manifest comparison would always
    // differ (new tree has no manifest yet). Check for concurrent writers before the
    // swap instead, while abort is still cheap.
    if opts.strategy == "swap" {
        let baseline_now = read_manifest_fingerprint(&sftp, &manifest_remote_early).await?;
        if baseline_before != baseline_now {
            let _ = sftp.close().await;
            return Err(AppError::conflict(
                crate::error::CODE_SYNC_BASELINE_CHANGED,
                "the remote manifest changed while this bundle was deploying; aborting instead of overwriting the newer baseline",
            )
            .with_detail("remoteRoot", remote_root.to_string())
            .with_detail(
                "hint",
                "re-run once the other writer finishes; nothing was swapped yet",
            ));
        }
    }

    let root = remote_root.trim_end_matches('/');
    let new_dir = format!(
        "{}/.ssh-wrapper-new.{}",
        staging_dir.trim_end_matches('/'),
        built.sha
    );
    let prev_dir = format!(
        "{}/.ssh-wrapper-prev.{}",
        staging_dir.trim_end_matches('/'),
        built.sha
    );
    let overlay_tmp = format!(
        "{}/.ssh-wrapper-overlay.{}",
        staging_dir.trim_end_matches('/'),
        built.sha
    );
    let script = if opts.strategy == "swap" {
        build_swap_script(opts, root, &package_remote, &new_dir, &prev_dir)
    } else {
        build_overlay_script(opts, root, &package_remote, &overlay_tmp)
    };
    if let Err(error) = exec_checked(session, connection, &script).await {
        // A failed extraction must not leave scratch trees behind; the live root
        // is only touched by the final merge (overlay) or rename (swap).
        let scratch = if opts.strategy == "swap" {
            &new_dir
        } else {
            &overlay_tmp
        };
        let _ = exec_checked(
            session,
            connection,
            &format!("rm -rf {}", shell_remote_path(scratch)),
        )
        .await;
        let error = if opts.strategy == "swap" {
            error
        } else {
            error.with_detail(
                "hint",
                "overlay merge may have partially updated the remote root; re-run the bundle, \
                 or use strategy=swap for an atomic switch",
            )
        };
        return Err(error);
    }
    if let Some((lease_path, lease_nonce)) = lease {
        refresh_lease_via_sftp(&sftp, lease_path, lease_nonce).await?;
    }

    let expected = built.manifest.file_count();
    let verify = verify_remote(session, connection, &sftp, root, &built.manifest, opts, caps).await;
    let verified = match verify {
        Ok(verified) => verified,
        Err(error) => {
            if opts.strategy == "swap" {
                let failed = format!("{}.failed", root);
                let rollback = format!(
                    "rm -rf {failed}; if [ -e {prev} ]; then mv {root} {failed}; mv {prev} {root}; else mv {root} {failed}; fi",
                    failed = shell_remote_path(&failed),
                    root = shell_remote_path(root),
                    prev = shell_remote_path(&prev_dir),
                );
                let _ = exec_checked(session, connection, &rollback).await;
            }
            return Err(error);
        }
    };

    if let Some((lease_path, lease_nonce)) = lease {
        refresh_lease_via_sftp(&sftp, lease_path, lease_nonce).await?;
    }
    if opts.strategy != "swap" {
        let baseline_now = read_manifest_fingerprint(&sftp, &manifest_remote_early).await?;
        if baseline_before != baseline_now {
            let _ = sftp.close().await;
            return Err(AppError::conflict(
                crate::error::CODE_SYNC_BASELINE_CHANGED,
                "the remote manifest changed while this bundle was deploying; aborting instead of overwriting the newer baseline",
            )
            .with_detail("remoteRoot", root.to_string())
            .with_detail(
                "hint",
                "re-run once the other writer finishes; the deployed tree is already present remotely",
            ));
        }
    }
    if let Some(info) = &built.build_info {
        let info_remote = format!("{}/{}", root, BUILD_INFO_FILE);
        crate::transfer::upload_bytes_atomic(&sftp, info.as_bytes(), &sftp_path(&info_remote))
            .await?;
    }
    let manifest_remote = format!("{}/{}", root, MANIFEST_FILE);
    let manifest_bytes = built.manifest.to_bytes()?;
    crate::transfer::upload_bytes_atomic(&sftp, &manifest_bytes, &sftp_path(&manifest_remote))
        .await?;
    let _ = sftp.close().await;

    if opts.keep_packages > 0 {
        let prefix = opts
            .name_template
            .split("{sha}")
            .next()
            .unwrap_or(&built.name)
            .to_string();
        if !prefix.is_empty() {
            let keep = opts.keep_packages + 1;
            // Quote the prefix as a literal so config-supplied characters cannot
            // reach the shell; the trailing '*' still globs the package names.
            let cleanup = format!(
                "set +e; ls -1t {}/{}* 2>/dev/null | tail -n +{} | xargs rm -f 2>/dev/null",
                shell_remote_path(staging_dir),
                shell_remote_path(&prefix),
                keep
            );
            let _ = exec_checked(session, connection, &cleanup).await;
        }
    }

    if !keep_prev {
        let _ = exec_checked(
            session,
            connection,
            &format!("rm -rf {}", shell_remote_path(&prev_dir)),
        )
        .await;
    }

    eprintln!(
        "Bundle synced: {} files, {} (verified={})",
        expected,
        format_bytes(built.manifest.total_bytes()),
        verified
    );
    Ok(BundleReport {
        package: built.name.clone(),
        format: built.format.clone(),
        sha: built.sha.clone(),
        files: expected,
        bytes: built.manifest.total_bytes(),
        verified,
        strategy: opts.strategy.clone(),
        remote_root: root.to_string(),
    })
}

/// Best-effort reclamation of staging leftovers from a crashed deploy.
/// Cleans crashed swap dirs and interrupted package uploads (`.part` files).
/// Only touches entries older than `REMOTE_SCRATCH_TTL_MS`.
async fn cleanup_staging_scratch(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    staging_dir: &str,
    keep_prev: bool,
) {
    let ttl_minutes = (REMOTE_SCRATCH_TTL_MS / 60_000).max(1);
    let mut dir_expr = String::from("-name '.ssh-wrapper-new.*' -o -name '.ssh-wrapper-overlay.*'");
    if !keep_prev {
        dir_expr.push_str(" -o -name '.ssh-wrapper-prev.*'");
    }
    let dir_command = format!(
        "set +e; find {staging} -maxdepth 1 -type d \\( {names} \\) -mmin +{ttl} -exec rm -rf {{}} + 2>/dev/null; true",
        staging = shell_remote_path(staging_dir),
        names = dir_expr,
        ttl = ttl_minutes
    );
    let _ = execute_remote_command_with_session_async(session, connection, &dir_command, false).await;
    let file_command = format!(
        "set +e; find {staging} -maxdepth 1 -type f \\( -name '*.part' -o -name '*.part.meta' \\) -mmin +{ttl} -delete 2>/dev/null; true",
        staging = shell_remote_path(staging_dir),
        ttl = ttl_minutes
    );
    let _ = execute_remote_command_with_session_async(session, connection, &file_command, false).await;
}

fn build_overlay_script(
    opts: &BundleOptions,
    root: &str,
    package_remote: &str,
    overlay_tmp: &str,
) -> String {
    // Extract into a scratch tree first, then merge into the live root. A failed
    // extraction therefore leaves the live root untouched instead of half
    // overwritten; the merge keeps overlay semantics (old files retained, same
    // names replaced).
    format!(
        "set -e; rm -rf {tmp}; mkdir -p {tmp}; tar -xf {pkg} -C {tmp} --strip-components={strip}; \
         mkdir -p {root}; cp -a {tmp}/. {root}/; rm -rf {tmp}",
        tmp = shell_remote_path(overlay_tmp),
        root = shell_remote_path(root),
        pkg = shell_remote_path(package_remote),
        strip = opts.strip_components
    )
}

fn build_swap_script(
    opts: &BundleOptions,
    root: &str,
    package_remote: &str,
    new_dir: &str,
    prev_dir: &str,
) -> String {
    let mut script = format!(
        "set -e; rm -rf {new}; mkdir -p {new}; tar -xf {pkg} -C {new} --strip-components={strip}",
        new = shell_remote_path(new_dir),
        pkg = shell_remote_path(package_remote),
        strip = opts.strip_components
    );
    for preserve in &opts.preserve {
        if !crate::utils::is_safe_relative_path(preserve) {
            continue;
        }
        let old = format!("{}/{}", root.trim_end_matches('/'), preserve);
        let new = format!("{}/{}", new_dir.trim_end_matches('/'), preserve);
        let parent = new.rsplit_once('/').map(|(head, _)| head).unwrap_or("");
        script.push_str(&format!(
            "; if [ -e {old} ]; then rm -rf {new} 2>/dev/null || true; mkdir -p {parent}; cp -a {old} {new}; fi",
            old = shell_remote_path(&old),
            new = shell_remote_path(&new),
            parent = shell_remote_path(parent)
        ));
    }
    // Lease must survive the swap: it lives inside remoteRoot and would otherwise
    // move to prev with the old tree. Keep the holder's lease in the new root so
    // post-swap refreshes still find it. Name must match sync::REMOTE_LEASE_FILE.
    let lease_name = ".ssh-wrapper-sync.lock";
    let prev_lease = format!("{}/{}", prev_dir.trim_end_matches('/'), lease_name);
    let root_lease = format!("{}/{}", root.trim_end_matches('/'), lease_name);
    script.push_str(&format!(
        "; if [ -e {root} ]; then rm -rf {prev}; mv {root} {prev}; fi; mv {new} {root}; if [ -e {prev_lease} ]; then cp -a {prev_lease} {root_lease}; fi",
        root = shell_remote_path(root),
        prev = shell_remote_path(prev_dir),
        new = shell_remote_path(new_dir),
        prev_lease = shell_remote_path(&prev_lease),
        root_lease = shell_remote_path(&root_lease)
    ));
    script
}

#[allow(clippy::too_many_arguments)]
async fn verify_remote(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    sftp: &SftpSession,
    root: &str,
    manifest: &Manifest,
    opts: &BundleOptions,
    caps: &RemoteCapabilities,
) -> AppResult<bool> {
    let mode = opts.verify_mode.as_str();
    if mode == "none" {
        // No remote verification was requested, so the result is reported as
        // unverified rather than implicitly trusted.
        return Ok(false);
    }
    let expected = manifest.file_count();
    // Count-only verification gets a single round-trip when the host has both
    // `find` and `wc`; otherwise it falls back to per-file SFTP metadata.
    if mode == "count" && caps.find && caps.wc {
        let command = format!(
            "if [ -d {root} ]; then find {root} -type f 2>/dev/null | wc -l; else echo 0; fi",
            root = shell_remote_path(root)
        );
        let count = exec_checked(session, connection, &command)
            .await?
            .trim()
            .parse::<usize>()
            .unwrap_or(0);
        let exact = opts.strategy == "swap" && opts.preserve.is_empty();
        if exact && count != expected {
            return Err(AppError::new(format!(
                "Remote file count {} does not match expected {} in {}",
                count, expected, root
            )));
        }
        if !exact && count < expected {
            return Err(AppError::new(format!(
                "Remote file count {} is smaller than expected {} in {}",
                count, expected, root
            )));
        }
        return Ok(true);
    }
    // Correctness-first path: existence (and optional size) checks run over
    // SFTP metadata, so they never depend on remote `find`/`stat`/`awk` (which
    // are GNU-only on some hosts and were previously skipped silently).
    for (relative, file) in &manifest.files {
        let target = ensure_remote_relative(root, relative)?;
        let metadata = sftp.metadata(sftp_path(&target)).await.map_err(|error| {
            AppError::new(format!(
                "Verification failed, remote file missing {}: {}",
                target, error
            ))
        })?;
        if mode.contains("size") {
            let remote = metadata.size.unwrap_or(0);
            if remote != file.size {
                return Err(AppError::new(format!(
                    "Verification failed, size mismatch for {}: expected {} vs remote {}",
                    relative, file.size, remote
                )));
            }
        }
    }
    Ok(true)
}

async fn exec_checked(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    command: &str,
) -> AppResult<String> {
    execute_remote_command_with_session_async(session, connection, command, false).await
}

pub fn validate_tar_entries(listing: &str) -> AppResult<Vec<String>> {
    let mut files = Vec::new();
    for line in listing.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry == "." || entry == "./" {
            continue;
        }
        let relative = entry.trim_start_matches("./");
        if relative.is_empty() {
            continue;
        }
        if entry.starts_with('/')
            || relative.split('/').any(|segment| segment == "..")
            || relative.starts_with('-')
        {
            return Err(AppError::new(format!(
                "Unsafe archive entry rejected: {}",
                entry
            )));
        }
        if !entry.ends_with('/') {
            files.push(relative.to_string());
        }
    }
    Ok(files)
}

pub fn ensure_bundle_root(remote_root: &str) -> AppResult<()> {
    if remote_root.trim().is_empty() || remote_root.trim() == "/" {
        return Err(AppError::new(
            "remoteRoot must not be empty or '/' for bundle sync",
        ));
    }
    ensure_remote_relative(remote_root, "probe")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn adjust_name_replaces_archive_extension() {
        assert_eq!(adjust_name("app-1.tar.zst", "tar.gz"), "app-1.tar.gz");
        assert_eq!(adjust_name("app-1.tar.gz", "tar.zst"), "app-1.tar.zst");
        assert_eq!(adjust_name("app-1", "tar"), "app-1.tar");
        assert_eq!(
            package_name("app-{sha}.tar.zst", "abc", "tar.gz"),
            "app-abc.tar.gz"
        );
    }

    #[test]
    fn validate_tar_entries_rejects_traversal() {
        assert!(validate_tar_entries("./src/main.rs\n./dir/\n").is_ok());
        assert_eq!(
            validate_tar_entries("./src/main.rs\n./dir/\n").unwrap(),
            vec!["src/main.rs"]
        );
        assert!(validate_tar_entries("./../evil\n").is_err());
        assert!(validate_tar_entries("/etc/passwd\n").is_err());
    }

    #[test]
    fn builds_worktree_package_with_excludes() {
        if Command::new("tar").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("src/main.rs"), b"fn main() {}").unwrap();
        fs::write(dir.path().join("target/app"), b"bin").unwrap();
        fs::write(dir.path().join("Cargo.lock"), b"lock").unwrap();
        let mut opts = BundleOptions {
            format: "tar".to_string(),
            name_template: "pkg-{sha}.tar".to_string(),
            build_info: false,
            exclude: vec!["target".to_string()],
            ..BundleOptions::default()
        };
        opts.keep_packages = 0;
        let built = build_package(dir.path(), &opts, None).unwrap();
        assert!(built.local_path.exists());
        assert!(built.manifest.files.contains_key("src/main.rs"));
        assert!(!built.manifest.files.contains_key("target/app"));
        assert!(built.manifest.files.contains_key("Cargo.lock"));
    }

    #[test]
    fn choose_bundle_format_degrades_without_compressors() {
        assert_eq!(choose_bundle_format("tar.zst", true, true, true), "tar.zst");
        assert_eq!(choose_bundle_format("tar.zst", false, true, true), "tar.gz");
        assert_eq!(choose_bundle_format("tar.zst", true, false, true), "tar.gz");
        assert_eq!(choose_bundle_format("tar.zst", false, false, false), "tar");
        assert_eq!(choose_bundle_format("tar.gz", true, true, false), "tar");
        assert_eq!(choose_bundle_format("tar", true, true, true), "tar");
    }

    #[test]
    fn overlay_script_extracts_to_scratch_then_merges() {
        let opts = BundleOptions::default();
        let script = build_overlay_script(&opts, "/srv/app", "/tmp/pkg.tar", "/tmp/.overlay-x");
        assert!(script.contains("tar -xf"));
        assert!(script.contains("--strip-components=1"));
        assert!(script.contains("cp -a"));
        assert!(script.contains("rm -rf '/tmp/.overlay-x'"));
        assert!(script.contains("'/srv/app'"));
    }
}
