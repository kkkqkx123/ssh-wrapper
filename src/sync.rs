mod hooks;
mod lock;
mod modes;
mod profile;
mod remote;
mod summary;

use crate::config::{
    default_config_path, find_connection, load_config_for_connection, prepare_connection_config,
    Connection, GlobalArgs,
};
use crate::error::{AppError, AppResult};
use crate::known_hosts::HostKeyContext;
use crate::ssh::connect_russh;
use crate::utils::now_ms;
use hooks::{run_commands, should_run_hooks, should_run_post_hooks};
use lock::{
    acquire_profile_lock, acquire_remote_lease, refresh_remote_lease, release_remote_lease,
    should_take_local_lock, should_take_remote_lease, RemoteLease,
};
use modes::{artifact_mode, bundle_mode, incremental_mode, status_mode};
use profile::{effective_staging, reject_shared_staging_for_bundle, warn_shared_staging};
use remote::cleanup_remote_scratch;
use russh::client;
use russh::Disconnect;
use std::path::PathBuf;
use std::time::Duration;
use summary::print_summary;

// SyncSummary is re-exported below together with the rest of the summary API.

// Public API preserved from the pre-split `sync.rs`. Several names are pure
// re-exports kept for callers (and the test module), so the unused-import
// lint is silenced for this block.
#[allow(unused_imports)]
pub use lock::REMOTE_LEASE_FILE;
#[allow(unused_imports)]
pub use profile::{
    default_sync_config_path, load_sync_config, BundleConfig, SyncConfigFile, SyncProfile,
    VerifyConfig,
};
#[allow(unused_imports)]
pub use remote::is_remote_scratch;
#[allow(unused_imports)]
pub use summary::{ConcurrencyStatus, LeaseStatus, SyncSummary};

const MODES: [&str; 4] = ["bundle", "incremental", "artifact", "status"];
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
  --keep-prev            bundle swap: keep the previous tree for rollback
  --break-lock           Break an existing/stale remote lease before syncing
  --insecure-skip-host-key  Skip host key verification (INSECURE, debugging only)
  --json                 Print a machine-readable summary
  -h, --help             Show this help
  -v, --version          Show version

Profiles live in sync.json and reference a connection by name; credentials are
never stored in sync.json. See the shipped example.sync.json for the schema.

Remote requirements:
  bundle needs tar on the remote host (+ GNU --strip-components when
  stripComponents>0, + zstd/--zstd for tar.zst). Missing compressors degrade
  the format tar.zst -> tar.gz -> tar; a missing required tool fails with the
  structured remote-tool-missing error. incremental delete=mirror needs find.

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
        keep_prev: false,
        break_lock: false,
    };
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
        let swept = crate::utils::sweep_stale_local_temp_dirs(now_ms(), crate::utils::LOCAL_TEMP_TTL_MS);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::MANIFEST_FILE;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;

    use super::lock::{baseline_changed, lease_expired, profile_lock_path};
    use super::modes::mirror_first_run_warning;
    use super::remote::{is_reclaimable_scratch, is_within_root, mirror_deletes};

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
    fn parse_sync_rejects_option_without_value() {
        let error = parse_sync_args(vec!["bundle".into(), "--ref".into()]).unwrap_err();
        assert!(error.to_string().contains("--ref is missing a value"));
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
