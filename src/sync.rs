use crate::bundle::{self, BundleOptions, BundleReport};
use crate::config::{
    default_config_path, find_connection, load_config_for_connection, prepare_connection_config,
    validate_command, Connection, GlobalArgs,
};
use crate::error::{AppError, AppResult};
use crate::known_hosts::HostKeyContext;
use crate::manifest::{self, Manifest, ManifestDiff, PathFilter, MANIFEST_FILE};
use crate::ssh::{connect_russh, execute_remote_command_with_session_async, open_sftp_session};
use crate::transfer::upload_file_with_sftp_async;
use crate::utils::{
    ensure_local_path_allowed, ensure_remote_relative, format_bytes, now_ms, path_absolute,
    sftp_path, FileLockGuard, LOCAL_TEMP_TTL_MS, REMOTE_SCRATCH_TTL_MS,
};
use rand_core::{OsRng, RngCore};
use russh::client;
use russh::Disconnect;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const SYNC_CONFIG_VERSION: u8 = 1;
const MODES: [&str; 4] = ["bundle", "incremental", "artifact", "status"];
const DEFAULT_LOCK_TTL_SECS: u64 = 30 * 60;
pub const REMOTE_LEASE_FILE: &str = ".ssh-wrapper-sync.lock";
const LEASE_REFRESH_EVERY_FILES: usize = 50;
const LEASE_REFRESH_INTERVAL_MS: u64 = 5 * 60 * 1000;
const LEASE_READ_RETRIES: usize = 3;
const HEARTBEAT_MIN_MS: u64 = 5_000;
const HEARTBEAT_MAX_MS: u64 = 10 * 60 * 1000;

fn heartbeat_interval_ms(ttl_secs: u64) -> u64 {
    (ttl_secs.saturating_mul(1000) / 3).clamp(HEARTBEAT_MIN_MS, HEARTBEAT_MAX_MS)
}

pub const HELP_SYNC: &str = "\
ssh-wrapper sync - Project-level code / artifact synchronization over SSH.

Usage:
  ssh-wrapper sync bundle      [options] <profile>
  ssh-wrapper sync incremental [options] <profile>
  ssh-wrapper sync artifact    [options] <profile>
  ssh-wrapper sync status      [options] <profile>

Modes:
  bundle        Build a tar archive locally and deploy it (overlay or swap).
  incremental   Transfer changed files only (git change set or manifest baseline).
  artifact      Transfer files matching an include whitelist (sysroot/deploy).
  status        Show the difference between the local tree and the remote manifest.

Options:
  --sync-config <path>   Sync profile file (default: <config dir>/sync.json)
  --config <path>        Connection config file (default: ~/.agent-ssh-cli/config.json)
  --since <ref>          incremental: include commits in <ref>..HEAD
  --all                  incremental: sync the entire tracked tree
  --ref <ref>            bundle: git ref to export (HEAD, branch, commit)
  --dry-run              Print planned operations without changing the remote host
  --if-changed           incremental: when there is nothing to sync, exit 0,
                         report changed=false and skip post commands (CI-friendly)
  --allow-delete         Required for delete=mirror
  --yes                  Do not prompt before deleting remote files
  --keep-prev            bundle swap: keep the previous tree for rollback
  --break-lock           Break an existing/stale remote lease before syncing
  --insecure-skip-host-key  Skip host key verification (INSECURE, debugging only)
  --json                 Print a machine-readable summary
  -h, --help             Show this help
  -v, --version          Show version

Profiles live in sync.json and reference a connection by name; credentials are
never stored in sync.json. See docs/plan/project-sync-plan.md for the schema.

Concurrency:
  Mutating modes take a per-profile local lock and a remote lease at remoteRoot.
  status and --dry-run are read-only and take neither (no local sweep either).
  A conflict exits 4; use 'sync status <profile>' to inspect
  localLockHeld / remoteLease / staleScratch.
  lockTtlSecs (profile option, default 1800) controls remote lease expiry;
  the lease is refreshed at stage boundaries, every 50 files / 5 min in
  long loops, and by a heartbeat every ttl/3 while the body runs, but a
  larger lockTtlSecs is still the backstop for very long steps. All writers
  need synced clocks (NTP). Incremental has
  no remote snapshot (readers may see a mixed tree); use bundle swap for
  atomic switches. Do not share staging_dir with the same package prefix
  across profiles (keep_packages would delete each other's packages).

Exit codes:
  0 success   1 generic error   4 concurrency conflict (lock/lease/baseline)
";

#[derive(Debug)]
pub struct SyncCli {
    pub global: GlobalArgs,
    pub sync_config: Option<PathBuf>,
    pub mode: String,
    pub profile: String,
    pub since: Option<String>,
    pub all: bool,
    pub git_ref: Option<String>,
    pub dry_run: bool,
    pub if_changed: bool,
    pub allow_delete: bool,
    pub json: bool,
    pub yes: bool,
    pub keep_prev: bool,
    pub break_lock: bool,
}

fn empty_global_args() -> GlobalArgs {
    GlobalArgs {
        config_path: default_config_path(),
        help: false,
        version: false,
        no_cache: false,
        insecure_skip_host_key: false,
        cache_ttl_ms: None,
        args: Vec::new(),
    }
}

pub fn parse_sync_args(argv: Vec<String>) -> AppResult<SyncCli> {
    let mut cli = SyncCli {
        global: empty_global_args(),
        sync_config: None,
        mode: String::new(),
        profile: String::new(),
        since: None,
        all: false,
        git_ref: None,
        dry_run: false,
        if_changed: false,
        allow_delete: false,
        json: false,
        yes: false,
        keep_prev: false,
        break_lock: false,
    };
    let argv: Vec<String> = argv
        .into_iter()
        .flat_map(|arg| match arg.find('=') {
            Some(eq) if arg.starts_with("--") && eq > 2 => {
                vec![arg[..eq].to_string(), arg[eq + 1..].to_string()]
            }
            _ => vec![arg],
        })
        .collect();
    let mut positionals: Vec<String> = Vec::new();
    let mut iter = argv.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => cli.global.help = true,
            "-v" | "--version" => cli.global.version = true,
            "--json" => cli.json = true,
            "--no-cache" => {
                return Err(AppError::new(
                    "--no-cache is not supported by sync; sync always opens a direct connection",
                ))
            }
            "--insecure-skip-host-key" => cli.global.insecure_skip_host_key = true,
            "--dry-run" => cli.dry_run = true,
            "--all" => cli.all = true,
            "--if-changed" => cli.if_changed = true,
            "--allow-delete" => cli.allow_delete = true,
            "--yes" => cli.yes = true,
            "--keep-prev" => cli.keep_prev = true,
            "--break-lock" => cli.break_lock = true,
            "--config" => {
                cli.global.config_path = PathBuf::from(take_value(&mut iter, "--config")?);
            }
            "--sync-config" => {
                cli.sync_config = Some(PathBuf::from(take_value(&mut iter, "--sync-config")?));
            }
            "--cache-ttl" => {
                return Err(AppError::new(
                    "--cache-ttl is not supported by sync; sync does not use the daemon",
                ))
            }
            "--since" => cli.since = Some(take_value(&mut iter, "--since")?),
            "--ref" => cli.git_ref = Some(take_value(&mut iter, "--ref")?),
            _ if arg.starts_with('-') => {
                return Err(AppError::new(format!("Unsupported sync option: {}", arg)));
            }
            _ => positionals.push(arg),
        }
    }
    if cli.global.help || cli.global.version {
        return Ok(cli);
    }
    let mut remaining = positionals.into_iter();
    let mode = remaining.next().ok_or_else(|| {
        AppError::new("sync requires a mode: bundle, incremental, artifact or status")
    })?;
    if !MODES.contains(&mode.as_str()) {
        return Err(AppError::new(format!(
            "Unknown sync mode: {}. Expected bundle, incremental, artifact or status",
            mode
        )));
    }
    let profile = remaining
        .next()
        .ok_or_else(|| AppError::new("sync requires a profile name"))?;
    if let Some(extra) = remaining.next() {
        return Err(AppError::new(format!(
            "Unexpected sync argument: {}",
            extra
        )));
    }
    cli.mode = mode;
    cli.profile = profile;
    Ok(cli)
}

fn take_value(iter: &mut std::vec::IntoIter<String>, name: &str) -> AppResult<String> {
    iter.next()
        .filter(|value| !value.starts_with("--"))
        .ok_or_else(|| {
            AppError::new(format!(
                "{} is missing a value (use {}=VALUE if the value starts with --)",
                name, name
            ))
        })
}

pub fn default_sync_config_path(config_path: &Path) -> AppResult<PathBuf> {
    let absolute = path_absolute(config_path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| AppError::new("Failed to determine config directory"))?;
    Ok(parent.join("sync.json"))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncConfigFile {
    #[serde(default = "default_version")]
    pub version: u8,
    pub profiles: HashMap<String, SyncProfile>,
}

fn default_version() -> u8 {
    SYNC_CONFIG_VERSION
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProfile {
    pub connection: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub local_root: Option<String>,
    pub remote_root: String,
    #[serde(default)]
    pub staging_dir: Option<String>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub preserve: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default = "default_delete")]
    pub delete: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub lock_ttl_secs: Option<u64>,
    #[serde(default)]
    pub bundle: BundleConfig,
    #[serde(default)]
    pub pre_commands: Vec<String>,
    #[serde(default)]
    pub post_commands: Vec<String>,
}

fn default_delete() -> String {
    "none".to_string()
}

fn validate_glob_patterns(patterns: &[String], field: &str) -> AppResult<()> {
    manifest::GlobSet::new(patterns)
        .map(|_| ())
        .map_err(|error| AppError::new(format!("sync profile {}: {}", field, error)))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VerifyConfig {
    pub mode: String,
    pub sample: usize,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            mode: "count+size".to_string(),
            sample: 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BundleConfig {
    pub format: String,
    pub name_template: String,
    pub strategy: String,
    pub strip_components: u32,
    pub build_info: bool,
    pub git_ref: Option<String>,
    pub keep_packages: usize,
}

impl Default for BundleConfig {
    fn default() -> Self {
        Self {
            format: "tar.zst".to_string(),
            name_template: "bundle-{sha}.tar.zst".to_string(),
            strategy: "overlay".to_string(),
            strip_components: 1,
            build_info: true,
            git_ref: None,
            keep_packages: 2,
        }
    }
}

impl SyncProfile {
    pub fn effective_kind(&self) -> &str {
        if self.kind.is_empty() {
            "code"
        } else {
            self.kind.as_str()
        }
    }

    pub fn effective_lock_ttl_secs(&self) -> u64 {
        self.lock_ttl_secs.unwrap_or(DEFAULT_LOCK_TTL_SECS)
    }

    pub fn validate(&self, mode: &str) -> AppResult<()> {
        if self.connection.trim().is_empty() {
            return Err(AppError::new("sync profile is missing connection"));
        }
        validate_glob_patterns(&self.include, "include")?;
        validate_glob_patterns(&self.exclude, "exclude")?;
        validate_glob_patterns(&self.preserve, "preserve")?;
        validate_glob_patterns(&self.deny, "deny")?;
        if self.remote_root.trim().is_empty() || self.remote_root.trim() == "/" {
            return Err(AppError::new(
                "sync profile remoteRoot must not be empty or '/'",
            ));
        }
        ensure_remote_relative(self.remote_root.trim(), "probe")?;
        if !matches!(self.effective_kind(), "code" | "artifact") {
            return Err(AppError::new(format!(
                "Unsupported profile kind: {}",
                self.kind
            )));
        }
        if !matches!(self.delete.as_str(), "none" | "tracked" | "mirror") {
            return Err(AppError::new(format!(
                "Unsupported delete mode: {} (expected none, tracked or mirror)",
                self.delete
            )));
        }
        if !matches!(self.bundle.format.as_str(), "tar" | "tar.gz" | "tar.zst") {
            return Err(AppError::new(format!(
                "Unsupported bundle format: {}",
                self.bundle.format
            )));
        }
        if !matches!(self.bundle.strategy.as_str(), "overlay" | "swap") {
            return Err(AppError::new(format!(
                "Unsupported bundle strategy: {}",
                self.bundle.strategy
            )));
        }
        if let Some(source) = self.source.as_deref() {
            if !matches!(source, "git" | "manifest") {
                return Err(AppError::new(format!(
                    "Unsupported sync source: {} (expected git or manifest)",
                    source
                )));
            }
        }
        if self.effective_kind() == "artifact" && !matches!(mode, "artifact" | "status") {
            return Err(AppError::new(
                "artifact profiles support only the artifact or status mode",
            ));
        }
        if mode == "artifact" && self.include.is_empty() {
            return Err(AppError::new(
                "artifact mode requires a non-empty include list",
            ));
        }
        if self.effective_kind() == "code" && mode != "status" && self.local_root.is_none() {
            return Err(AppError::new("sync profile is missing localRoot"));
        }
        if self.lock_ttl_secs == Some(0) {
            return Err(AppError::new("lockTtlSecs must be a positive integer"));
        }
        Ok(())
    }
}

pub fn load_sync_config(path: &Path) -> AppResult<SyncConfigFile> {
    let raw = fs::read_to_string(path).map_err(|error| {
        AppError::new(format!(
            "Failed to read sync config {}: {}. Create it (see docs/plan/project-sync-plan.md).",
            path.display(),
            error
        ))
    })?;
    let config: SyncConfigFile = serde_json::from_str(&raw).map_err(|error| {
        AppError::new(format!(
            "Failed to parse sync config {}: {}",
            path.display(),
            error
        ))
    })?;
    if config.version != SYNC_CONFIG_VERSION {
        return Err(AppError::new(format!(
            "Unsupported sync config version: {}",
            config.version
        )));
    }
    Ok(config)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSummary {
    pub mode: String,
    pub profile: String,
    pub connection: String,
    pub files_put: usize,
    pub files_deleted: usize,
    pub bytes: u64,
    pub dry_run: bool,
    pub verified: bool,
    pub changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<BundleReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<ManifestDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyStatus>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcurrencyStatus {
    pub local_lock_held: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_lock_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_lease: Option<LeaseStatus>,
    pub stale_scratch: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseStatus {
    pub holder: String,
    pub host: String,
    pub pid: u32,
    pub acquired_at_ms: u64,
    pub expires_at_ms: u64,
    pub expired: bool,
}

pub fn run(cli: SyncCli) -> AppResult<()> {
    if cli.global.help {
        println!("{}", HELP_SYNC.trim());
        return Ok(());
    }
    if cli.global.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    crate::args::warn_if_insecure(&cli.global);
    let json = cli.json;
    match run_inner(cli) {
        Ok(()) => Ok(()),
        Err(error) => {
            if json {
                eprintln!("{}", error.to_json());
                Err(error.suppressed())
            } else {
                Err(error)
            }
        }
    }
}

fn run_inner(cli: SyncCli) -> AppResult<()> {
    let config_path = cli.global.config_path.clone();
    let sync_path = match &cli.sync_config {
        Some(path) => path.clone(),
        None => default_sync_config_path(&config_path)?,
    };
    let file = load_sync_config(&sync_path)?;
    let profile = file
        .profiles
        .get(&cli.profile)
        .ok_or_else(|| {
            AppError::new(format!(
                "Sync profile not found: {} (defined in {})",
                cli.profile,
                sync_path.display()
            ))
        })?
        .clone();
    profile.validate(&cli.mode)?;
    warn_shared_staging(&file);
    reject_shared_staging_for_bundle(&file, &profile, &cli.profile, &cli.mode, cli.dry_run)?;
    let _local_lock = if should_take_local_lock(&cli.mode, cli.dry_run) {
        Some(acquire_profile_lock(&config_path, &cli.profile)?)
    } else {
        None
    };
    if should_take_local_lock(&cli.mode, cli.dry_run) {
        let swept = crate::utils::sweep_stale_local_temp_dirs(now_ms(), LOCAL_TEMP_TTL_MS);
        if swept > 0 && !cli.json {
            eprintln!("[sync] removed {} stale local bundle temp dir(s)", swept);
        }
    }
    prepare_connection_config(&config_path, &profile.connection)?;
    let configs = load_config_for_connection(&config_path, &profile.connection)?;
    let connection = find_connection(&configs, &profile.connection)?.clone();
    let host_key = HostKeyContext::for_connection(
        &config_path,
        &connection,
        cli.global.insecure_skip_host_key,
    )?;
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    let summary = runtime.block_on(execute_async(
        &cli,
        &profile,
        &configs,
        &connection,
        &host_key,
    ))?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print_summary(&summary);
    }
    Ok(())
}

fn should_take_local_lock(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

fn should_take_remote_lease(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

fn effective_staging(profile: &SyncProfile, remote_root: &str) -> String {
    profile
        .staging_dir
        .clone()
        .unwrap_or_else(|| remote_parent(remote_root))
}

fn warn_shared_staging(file: &SyncConfigFile) {
    use std::collections::HashMap;
    let mut owners: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (name, profile) in &file.profiles {
        let staging = effective_staging(profile, profile.remote_root.trim());
        let prefix = profile
            .bundle
            .name_template
            .split("{sha}")
            .next()
            .unwrap_or("")
            .to_string();
        owners
            .entry((staging, prefix))
            .or_default()
            .push(name.clone());
    }
    for ((staging, prefix), names) in owners {
        if names.len() > 1 && !prefix.is_empty() {
            eprintln!(
                "[sync] warning: profiles {:?} share staging '{}' with package prefix '{}'; keep_packages may delete each other's packages. Use distinct staging_dir or name_template prefixes.",
                names, staging, prefix
            );
        }
    }
}

fn reject_shared_staging_for_bundle(
    file: &SyncConfigFile,
    current: &SyncProfile,
    current_name: &str,
    mode: &str,
    dry_run: bool,
) -> AppResult<()> {
    if mode != "bundle" || dry_run || current.bundle.keep_packages == 0 {
        return Ok(());
    }
    let staging = effective_staging(current, current.remote_root.trim());
    let prefix = current
        .bundle
        .name_template
        .split("{sha}")
        .next()
        .unwrap_or("")
        .to_string();
    if prefix.is_empty() {
        return Ok(());
    }
    let mut owners = vec![current_name.to_string()];
    for (name, other) in &file.profiles {
        if name == current_name {
            continue;
        }
        let other_staging = effective_staging(other, other.remote_root.trim());
        let other_prefix = other
            .bundle
            .name_template
            .split("{sha}")
            .next()
            .unwrap_or("")
            .to_string();
        if other_staging == staging && other_prefix == prefix {
            owners.push(name.clone());
        }
    }
    if owners.len() > 1 {
        return Err(AppError::new(format!(
            "profiles {:?} share staging '{}' with package prefix '{}'; refusing bundle with keep_packages={} to avoid deleting each other's packages. Use distinct staging_dir or name_template prefixes.",
            owners, staging, prefix, current.bundle.keep_packages
        )));
    }
    Ok(())
}

fn profile_lock_path(config_path: &Path, profile: &str) -> AppResult<PathBuf> {
    let absolute = path_absolute(config_path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| AppError::new("Failed to determine config directory"))?;
    Ok(parent.join("locks").join(format!(
        "sync-{}.lock",
        crate::utils::sanitize_component(profile)
    )))
}

fn acquire_profile_lock(config_path: &Path, profile: &str) -> AppResult<FileLockGuard> {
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

async fn execute_async(
    cli: &SyncCli,
    profile: &SyncProfile,
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
) -> AppResult<SyncSummary> {
    let session = connect_russh(configs, connection, host_key).await?;
    let lease = if should_take_remote_lease(&cli.mode, cli.dry_run) {
        acquire_remote_lease(
            &session,
            connection,
            &profile.remote_root,
            &cli.profile,
            profile.effective_lock_ttl_secs(),
            cli.break_lock,
        )
        .await?
    } else {
        None
    };
    let result = if let Some(active) = lease.as_ref() {
        let interval = heartbeat_interval_ms(profile.effective_lock_ttl_secs());
        let body = run_sync_body(&session, connection, cli, profile, Some(active));
        let heartbeat = async {
            loop {
                tokio::time::sleep(Duration::from_millis(interval)).await;
                refresh_remote_lease(&session, connection, active).await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), AppError>(())
        };
        tokio::select! {
            body_result = body => body_result,
            heartbeat_result = heartbeat => {
                match heartbeat_result {
                    Ok(()) => Err(AppError::new("heartbeat stopped unexpectedly")),
                    Err(error) => Err(error),
                }
            }
        }
    } else {
        run_sync_body(&session, connection, cli, profile, None).await
    };
    if let Some(active) = lease.as_ref() {
        if let Err(error) = release_remote_lease(&session, connection, active).await {
            eprintln!("[sync] failed to release remote lease: {}", error);
        }
    }
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

async fn run_sync_body(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
    profile: &SyncProfile,
    lease: Option<&RemoteLease>,
) -> AppResult<SyncSummary> {
    if let Some(active) = lease {
        refresh_remote_lease(session, connection, active).await?;
        let mut reclaimed = 0;
        match cleanup_remote_scratch(session, connection, &profile.remote_root).await {
            Ok(count) => reclaimed += count,
            Err(error) => eprintln!("[sync] remote scratch cleanup skipped: {}", error),
        }
        let staging = effective_staging(profile, &profile.remote_root);
        if staging.trim_end_matches('/') != profile.remote_root.trim().trim_end_matches('/') {
            match cleanup_remote_scratch(session, connection, &staging).await {
                Ok(count) => reclaimed += count,
                Err(error) => eprintln!("[sync] staging scratch cleanup skipped: {}", error),
            }
        }
        if reclaimed > 0 && !cli.json {
            eprintln!("[sync] reclaimed {} stale remote scratch file(s)", reclaimed);
        }
    }
    if should_run_hooks(&cli.mode, cli.dry_run) {
        run_commands(session, connection, &profile.pre_commands).await?;
    }
    let summary = match cli.mode.as_str() {
        "bundle" => bundle_mode(session, connection, cli, profile, lease).await?,
        "incremental" => incremental_mode(session, connection, cli, profile, lease).await?,
        "artifact" => artifact_mode(session, connection, cli, profile, lease).await?,
        "status" => status_mode(session, connection, cli, profile).await?,
        other => {
            return Err(AppError::new(format!("Unsupported sync mode: {}", other)));
        }
    };
    if should_run_post_hooks(&cli.mode, cli.dry_run, cli.if_changed, summary.changed) {
        run_commands(session, connection, &profile.post_commands).await?;
    }
    Ok(summary)
}

fn should_run_hooks(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

/// Post-transfer hooks run only for real mutating runs. `--if-changed` further
/// suppresses them when the run reported no changes, so idempotent CI re-runs
/// do not trigger restarts on a no-op sync.
fn should_run_post_hooks(mode: &str, dry_run: bool, if_changed: bool, changed: bool) -> bool {
    should_run_hooks(mode, dry_run) && !(if_changed && !changed)
}

async fn run_commands(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    commands: &[String],
) -> AppResult<()> {
    for command in commands {
        validate_command(connection, command)?;
        let output =
            execute_remote_command_with_session_async(session, connection, command, false).await?;
        if !output.trim().is_empty() {
            eprintln!("[sync] {}", output.trim());
        }
    }
    Ok(())
}

fn local_root(profile: &SyncProfile) -> AppResult<PathBuf> {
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

async fn bundle_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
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
        .unwrap_or_else(|| remote_parent(&remote_root));
    let requested = profile.bundle.format.clone();
    let format = if requested == "tar.zst" {
        let supported = bundle::probe_remote_zstd(session, connection).await;
        if !supported {
            eprintln!("[sync] remote tar has no zstd support, falling back to tar.gz");
        }
        bundle::effective_format(&requested, supported)
    } else {
        requested
    };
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

async fn incremental_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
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
            verified: true,
            changed: false,
            verification: Some(profile.verify.mode.clone()),
            package: None,
            diff: None,
            concurrency: None,
        });
    }

    let mut verified = true;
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
        verified = profile.verify.mode == "none";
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

async fn artifact_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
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
        let _ = sftp.close().await;
        if profile.verify.sample > 0 {
            eprintln!(
                "[sync] verify.sample={} (per-file hash sampling is future work; count/size verification was applied to all uploaded files)",
                profile.verify.sample
            );
        }
        verified = profile.verify.mode == "none";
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

async fn status_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
    profile: &SyncProfile,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    let filter = PathFilter::new(
        profile.include.clone(),
        profile.exclude.clone(),
        profile.effective_kind() == "artifact",
    )?;
    let current = manifest::scan_local(&root, &filter, false)?;
    let sftp = open_sftp_session(session, connection).await?;
    let (previous, _) = read_remote_manifest(&sftp, &profile.remote_root).await?;
    let previous = previous.unwrap_or_default();
    let remote_lease = read_lease_status(&sftp, &profile.remote_root).await;
    let _ = sftp.close().await;
    let mut stale_scratch = list_stale_remote_scratch(session, connection, &profile.remote_root)
        .await
        .map(|items| items.len())
        .unwrap_or(0);
    let staging = effective_staging(profile, &profile.remote_root);
    if staging.trim_end_matches('/') != profile.remote_root.trim().trim_end_matches('/') {
        stale_scratch += list_stale_remote_scratch(session, connection, &staging)
            .await
            .map(|items| items.len())
            .unwrap_or(0);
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

async fn read_lease_status(sftp: &SftpSession, remote_root: &str) -> Option<LeaseStatus> {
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

fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((head, _)) if !head.is_empty() => head.to_string(),
        Some(_) => "/".to_string(),
        None => ".".to_string(),
    }
}

async fn read_remote_file_set(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
) -> AppResult<std::collections::BTreeSet<String>> {
    let root = remote_root.trim_end_matches('/');
    let listing = execute_remote_command_with_session_async(
        session,
        connection,
        &format!(
            "cd {} 2>/dev/null && find . -type f || true",
            crate::utils::shell_remote_path(root)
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
    })
}

fn mirror_deletes(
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

/// Guard against a surprising first `delete=mirror` run: when the remote root
/// has no manifest baseline yet but already contains files, the change set is
/// computed from git only, so files present locally but absent from the git
/// change set would otherwise be silently deleted. Surface a loud warning (the
/// human `--allow-delete` gate still applies) so operators run `--all` or
/// `--dry-run` first.
fn mirror_first_run_warning(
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

async fn read_remote_manifest(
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

async fn write_remote_manifest(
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseRecord {
    holder: String,
    host: String,
    pid: u32,
    ts_ms: u64,
    ttl_secs: u64,
    nonce: String,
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

fn lease_expired(ts_ms: u64, now_ms: u64, ttl_secs: u64) -> bool {
    now_ms.saturating_sub(ts_ms) > ttl_secs.saturating_mul(1000)
}

fn baseline_changed(previous: &Option<String>, current: &Option<String>) -> bool {
    previous != current
}

fn lease_path(remote_root: &str) -> String {
    format!(
        "{}/{}",
        remote_root.trim_end_matches('/'),
        REMOTE_LEASE_FILE
    )
}

async fn read_lease_record(sftp: &SftpSession, path: &str) -> AppResult<LeaseRecord> {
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

async fn acquire_remote_lease(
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
    ensure_remote_dirs(&sftp, &format!("{}/.lease-probe", root)).await?;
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

async fn refresh_remote_lease(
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

async fn release_remote_lease(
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

fn remote_scratch_patterns() -> &'static str {
    "-name '*.part' -o -name '*.part.meta' -o -name '.ssh-wrapper-sync.json*.tmp' -o -name 'BUILD_INFO.txt.*.tmp' -o -name '.ssh-wrapper-sync.lock.*.tmp'"
}

async fn list_stale_remote_scratch(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    remote_root: &str,
) -> AppResult<Vec<String>> {
    let root = remote_root.trim_end_matches('/');
    let ttl_minutes = (REMOTE_SCRATCH_TTL_MS / 60_000).max(1);
    let command = format!(
        "cd {root} 2>/dev/null && find . -type f -mmin +{ttl} \\( {patterns} \\) -print 2>/dev/null || true",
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

fn is_reclaimable_scratch(relative: &str) -> bool {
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

async fn cleanup_remote_scratch(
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

async fn ensure_remote_dirs(sftp: &SftpSession, target: &str) -> AppResult<()> {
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

async fn verify_uploaded_files(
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
            let expected = fs::metadata(root.join(relative))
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

async fn prune_remote_empty_dirs(sftp: &SftpSession, remote_root: &str, relatives: &[String]) {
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

fn is_within_root(path: &str, root: &str) -> bool {
    if root.is_empty() || root == "/" {
        return !path.is_empty() && path != "/";
    }
    path == root || path.starts_with(&format!("{}/", root))
}

fn print_summary(summary: &SyncSummary) {
    if let Some(diff) = &summary.diff {
        for path in &diff.added {
            println!("A {}", path);
        }
        for path in &diff.modified {
            println!("M {}", path);
        }
        for path in &diff.deleted {
            println!("D {}", path);
        }
    }
    println!(
        "profile={} mode={} connection={} put={} deleted={} bytes={} dry_run={} verified={} changed={}",
        summary.profile,
        summary.mode,
        summary.connection,
        summary.files_put,
        summary.files_deleted,
        format_bytes(summary.bytes),
        summary.dry_run,
        summary.verified,
        summary.changed
    );
    if let Some(verification) = &summary.verification {
        println!("verification={}", verification);
    }
    if let Some(package) = &summary.package {
        println!(
            "package={} sha={} strategy={} remote_root={}",
            package.package, package.sha, package.strategy, package.remote_root
        );
    }
    if let Some(concurrency) = &summary.concurrency {
        println!(
            "local_lock_held={} stale_scratch={}",
            concurrency.local_lock_held, concurrency.stale_scratch
        );
        if let Some(lease) = &concurrency.remote_lease {
            println!(
                "remote_lease holder={}@{} pid={} expired={} expires_at_ms={}",
                lease.holder, lease.host, lease.pid, lease.expired, lease.expires_at_ms
            );
        } else {
            println!("remote_lease=none");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_sync_config(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.json");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        (dir, path)
    }

    fn minimal_profile() -> SyncProfile {
        SyncProfile {
            connection: "devs".to_string(),
            kind: String::new(),
            local_root: Some("/tmp".to_string()),
            remote_root: "/data/repo".to_string(),
            staging_dir: None,
            include: Vec::new(),
            exclude: Vec::new(),
            preserve: Vec::new(),
            deny: Vec::new(),
            delete: "none".to_string(),
            source: None,
            verify: VerifyConfig::default(),
            lock_ttl_secs: None,
            bundle: BundleConfig::default(),
            pre_commands: Vec::new(),
            post_commands: Vec::new(),
        }
    }

    #[test]
    fn validate_rejects_unsupported_glob_syntax() {
        let mut profile = minimal_profile();
        profile.exclude = vec!["[".to_string()];
        assert!(profile.validate("incremental").is_err());
        profile.exclude = Vec::new();
        profile.deny = vec!["a{b".to_string()];
        assert!(profile.validate("artifact").is_err());
        profile.deny = Vec::new();
        profile.include = vec!["src/**".to_string()];
        assert!(profile.validate("artifact").is_ok());
    }

    #[test]
    fn hooks_run_only_for_real_transfer_modes() {
        assert!(should_run_hooks("bundle", false));
        assert!(should_run_hooks("incremental", false));
        assert!(should_run_hooks("artifact", false));
        assert!(!should_run_hooks("status", false));
        assert!(!should_run_hooks("bundle", true));
        assert!(!should_run_hooks("incremental", true));
        assert!(!should_run_hooks("artifact", true));
        assert!(!should_run_hooks("status", true));
    }

    #[test]
    fn parse_sync_accepts_eq_form_options() {
        let cli = parse_sync_args(vec![
            "incremental".into(),
            "--since=origin/main".into(),
            "--if-changed".into(),
            "mtl".into(),
        ])
        .unwrap();
        assert_eq!(cli.mode, "incremental");
        assert_eq!(cli.since.as_deref(), Some("origin/main"));
        assert!(cli.if_changed);
        let error = parse_sync_args(vec!["bundle".into(), "--ref".into()])
            .err()
            .unwrap();
        assert!(error.to_string().contains("--ref=VALUE"));
    }

    #[test]
    fn mirror_deletes_removes_remote_only_files() {
        let mut remote = std::collections::BTreeSet::new();
        remote.insert("src/main.rs".to_string());
        remote.insert("stale/leftover.o".to_string());
        remote.insert("target/cache.bin".to_string());
        remote.insert("data/keep.txt".to_string());
        let mut local = std::collections::BTreeMap::new();
        local.insert(
            "src/main.rs".to_string(),
            crate::manifest::ManifestFile {
                size: 1,
                mtime: 0,
                sha256: None,
            },
        );
        let preserve =
            crate::manifest::GlobSet::new(&["target".to_string(), "data".to_string()]).unwrap();
        let deletes = mirror_deletes(&remote, &local, &preserve);
        assert_eq!(deletes, vec!["stale/leftover.o".to_string()]);
    }

    #[test]
    fn parse_sync_accepts_mode_profile_and_flags() {
        let cli = parse_sync_args(vec![
            "bundle".into(),
            "--ref".into(),
            "HEAD".into(),
            "--dry-run".into(),
            "--json".into(),
            "dvw".into(),
        ])
        .unwrap();
        assert_eq!(cli.mode, "bundle");
        assert_eq!(cli.profile, "dvw");
        assert_eq!(cli.git_ref.as_deref(), Some("HEAD"));
        assert!(cli.dry_run);
        assert!(cli.json);
    }

    #[test]
    fn parse_sync_rejects_unknown_mode() {
        let error = parse_sync_args(vec!["push".into(), "x".into()]).unwrap_err();
        assert!(error.to_string().contains("Unknown sync mode"));
    }

    #[test]
    fn loads_profile_defaults() {
        let (_dir, path) = write_sync_config(
            r#"{"version":1,"profiles":{"linkrs":{"connection":"devs","remoteRoot":"/data/linkrs/repo","localRoot":"/tmp"}}}"#,
        );
        let file = load_sync_config(&path).unwrap();
        let profile = file.profiles.get("linkrs").unwrap();
        assert_eq!(profile.effective_kind(), "code");
        assert_eq!(profile.delete, "none");
        assert_eq!(profile.bundle.format, "tar.zst");
        assert_eq!(profile.bundle.strategy, "overlay");
        assert_eq!(profile.verify.mode, "count+size");
    }

    #[test]
    fn rejects_missing_local_root() {
        let profile = SyncProfile {
            connection: "devs".to_string(),
            kind: String::new(),

            local_root: None,
            remote_root: "/data/repo".to_string(),
            staging_dir: None,
            include: Vec::new(),
            exclude: Vec::new(),
            preserve: Vec::new(),
            deny: Vec::new(),
            delete: "none".to_string(),
            source: None,
            verify: VerifyConfig::default(),
            lock_ttl_secs: None,
            bundle: BundleConfig::default(),
            pre_commands: Vec::new(),
            post_commands: Vec::new(),
        };
        assert!(profile.validate("incremental").is_err());
        assert!(profile.validate("status").is_ok());
    }

    #[test]
    fn artifact_requires_include_list() {
        let profile = SyncProfile {
            connection: "board".to_string(),
            kind: "artifact".to_string(),

            local_root: Some("/tmp".to_string()),
            remote_root: "/opt/app".to_string(),
            staging_dir: None,
            include: Vec::new(),
            exclude: Vec::new(),
            preserve: Vec::new(),
            deny: Vec::new(),
            delete: "none".to_string(),
            source: None,
            verify: VerifyConfig::default(),
            lock_ttl_secs: None,
            bundle: BundleConfig::default(),
            pre_commands: Vec::new(),
            post_commands: Vec::new(),
        };
        assert!(profile.validate("artifact").is_err());
        assert!(profile.validate("bundle").is_err());
    }

    #[test]
    fn is_within_root_bounds_directory_pruning() {
        assert!(is_within_root("/data/repo", "/data/repo"));
        assert!(is_within_root("/data/repo/a/b", "/data/repo"));
        assert!(!is_within_root("/data/repo-other", "/data/repo"));
        assert!(!is_within_root("/data", "/data/repo"));
        assert!(!is_within_root("", "/data/repo"));
        assert!(is_within_root("code/dvw/src/a", "code/dvw/src"));
        assert!(!is_within_root("code/dvw", "code/dvw/src"));
        assert!(!is_within_root("/", "/data/repo"));
        assert!(!is_within_root("/", "/"));
    }

    #[test]
    fn remote_scratch_filter_covers_all_owned_paths() {
        assert!(is_remote_scratch(".ssh-wrapper-sync.json"));
        assert!(is_remote_scratch("BUILD_INFO.txt"));
        assert!(is_remote_scratch(REMOTE_LEASE_FILE));
        assert!(is_remote_scratch("src/lib.part"));
        assert!(is_remote_scratch("src/lib.part.meta"));
        assert!(is_remote_scratch(".ssh-wrapper-sync.json.42.123.tmp"));
        assert!(is_remote_scratch(".ssh-wrapper-new.abc/src/lib.rs"));
        assert!(is_remote_scratch(".ssh-wrapper-prev.abc/x"));
        assert!(is_remote_scratch(".git/objects/x"));
        assert!(!is_remote_scratch("src/main.rs"));
        assert!(!is_remote_scratch("data/report.parts"));
        assert!(!is_remote_scratch("a/.ssh-wrapper-newish/x"));
    }

    #[test]
    fn reclaimable_scratch_never_includes_lease_or_manifest() {
        assert!(is_reclaimable_scratch("src/lib.part"));
        assert!(is_reclaimable_scratch("src/lib.part.meta"));
        assert!(is_reclaimable_scratch(".ssh-wrapper-sync.json.42.1.tmp"));
        assert!(is_reclaimable_scratch("BUILD_INFO.txt.42.1.2.tmp"));
        assert!(is_reclaimable_scratch(".ssh-wrapper-sync.lock.42.1.2.tmp"));
        assert!(!is_reclaimable_scratch(REMOTE_LEASE_FILE));
        assert!(!is_reclaimable_scratch(MANIFEST_FILE));
        assert!(!is_reclaimable_scratch(crate::bundle::BUILD_INFO_FILE));
        assert!(!is_reclaimable_scratch("notes.tmp"));
    }

    #[test]
    fn lease_ttl_boundaries() {
        assert!(!lease_expired(1_000, 1_000, 60));
        assert!(!lease_expired(1_000, 61_000, 60));
        assert!(lease_expired(1_000, 61_001, 60));
        assert!(!lease_expired(5_000, 1_000, 60));
        assert!(lease_expired(0, u64::MAX, 1));
    }

    #[test]
    fn baseline_fingerprint_detects_any_side_change() {
        let a = Some("hash-a".to_string());
        let b = Some("hash-b".to_string());
        assert!(!baseline_changed(&a, &a));
        assert!(baseline_changed(&a, &b));
        assert!(baseline_changed(&a, &None));
        assert!(baseline_changed(&None, &a));
        assert!(!baseline_changed(&None, &None));
    }

    #[test]
    fn profile_lock_path_is_sanitized_and_under_configured_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let path = profile_lock_path(&config, "team/a b").unwrap();
        assert_eq!(path, dir.path().join("locks").join("sync-team-a-b.lock"));
        assert_ne!(
            profile_lock_path(&config, "a").unwrap(),
            profile_lock_path(&config, "b").unwrap()
        );
    }

    #[test]
    fn lock_and_lease_modes_are_scoped_to_mutating_runs() {
        assert!(should_take_local_lock("bundle", false));
        assert!(should_take_local_lock("incremental", false));
        assert!(should_take_local_lock("artifact", false));
        assert!(!should_take_local_lock("status", false));
        assert!(!should_take_local_lock("bundle", true));
        assert!(should_take_remote_lease("bundle", false));
        assert!(!should_take_remote_lease("bundle", true));
        assert!(!should_take_remote_lease("status", false));
    }

    #[test]
    fn heartbeat_interval_is_clamped() {
        assert_eq!(heartbeat_interval_ms(1800), 600_000);
        assert_eq!(heartbeat_interval_ms(20), 6_666);
        assert_eq!(heartbeat_interval_ms(0), HEARTBEAT_MIN_MS);
        assert_eq!(heartbeat_interval_ms(100_000), HEARTBEAT_MAX_MS);
    }

    #[test]
    fn shared_staging_rejects_mutating_bundle_only() {
        let mut a = minimal_profile();
        a.remote_root = "/data/a".to_string();
        a.staging_dir = Some("/tmp/shared".to_string());
        a.bundle.name_template = "pkg-{sha}.tar.gz".to_string();
        a.bundle.keep_packages = 2;
        let mut b = minimal_profile();
        b.remote_root = "/data/b".to_string();
        b.staging_dir = Some("/tmp/shared".to_string());
        b.bundle.name_template = "pkg-{sha}.tar.gz".to_string();
        b.bundle.keep_packages = 2;
        let mut profiles = HashMap::new();
        profiles.insert("a".to_string(), a.clone());
        profiles.insert("b".to_string(), b);
        let file = SyncConfigFile { version: 1, profiles };
        assert!(reject_shared_staging_for_bundle(&file, &a, "a", "bundle", false).is_err());
        assert!(reject_shared_staging_for_bundle(&file, &a, "a", "status", false).is_ok());
        assert!(reject_shared_staging_for_bundle(&file, &a, "a", "bundle", true).is_ok());
        let mut c = a.clone();
        c.bundle.keep_packages = 0;
        assert!(reject_shared_staging_for_bundle(&file, &c, "a", "bundle", false).is_ok());
    }

    #[test]
    fn post_hooks_skipped_on_noop_when_if_changed() {
        assert!(should_run_post_hooks("incremental", false, false, true));
        assert!(!should_run_post_hooks("incremental", false, true, false));
        assert!(should_run_post_hooks("incremental", false, true, true));
        assert!(!should_run_post_hooks("status", false, false, true));
        assert!(!should_run_post_hooks("incremental", true, false, true));
    }

    #[test]
    fn mirror_first_run_guard_warns_without_baseline() {
        assert!(mirror_first_run_warning(false, 5, false).is_some());
        assert!(mirror_first_run_warning(false, 0, false).is_none());
        assert!(mirror_first_run_warning(true, 5, false).is_none());
        assert!(mirror_first_run_warning(false, 5, true).is_none());
    }
}
