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
    ensure_local_path_allowed, ensure_remote_relative, format_bytes, path_absolute, sftp_path,
};
use russh::client;
use russh::Disconnect;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const SYNC_CONFIG_VERSION: u8 = 1;
const MODES: [&str; 4] = ["bundle", "incremental", "artifact", "status"];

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
  --if-changed           incremental: exit 0 and report changed=false when
                         there is nothing to sync (CI-friendly)
  --allow-delete         Required for delete=mirror
  --yes                  Do not prompt before deleting remote files
  --keep-prev            bundle swap: keep the previous tree for rollback
  --insecure-skip-host-key  Skip host key verification (INSECURE, debugging only)
  --json                 Print a machine-readable summary
  -h, --help             Show this help
  -v, --version          Show version

Profiles live in sync.json and reference a connection by name; credentials are
never stored in sync.json. See docs/plan/project-sync-plan.md for the schema.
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
            "--no-cache" => cli.global.no_cache = true,
            "--insecure-skip-host-key" => cli.global.insecure_skip_host_key = true,
            "--dry-run" => cli.dry_run = true,
            "--all" => cli.all = true,
            "--if-changed" => cli.if_changed = true,
            "--allow-delete" => cli.allow_delete = true,
            "--yes" => cli.yes = true,
            "--keep-prev" => cli.keep_prev = true,
            "--config" => {
                cli.global.config_path = PathBuf::from(take_value(&mut iter, "--config")?);
            }
            "--sync-config" => {
                cli.sync_config = Some(PathBuf::from(take_value(&mut iter, "--sync-config")?));
            }
            "--cache-ttl" => {
                let value = take_value(&mut iter, "--cache-ttl")?;
                let ttl = crate::utils::normalize_positive_u64(
                    &value,
                    "cache-ttl must be a positive integer milliseconds value",
                )?;
                cli.global.cache_ttl_ms = Some(ttl);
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
    if should_run_hooks(&cli.mode, cli.dry_run) {
        run_commands(&session, connection, &profile.pre_commands).await?;
    }
    let summary = match cli.mode.as_str() {
        "bundle" => bundle_mode(&session, connection, cli, profile).await?,
        "incremental" => incremental_mode(&session, connection, cli, profile).await?,
        "artifact" => artifact_mode(&session, connection, cli, profile).await?,
        "status" => status_mode(&session, connection, cli, profile).await?,
        other => {
            return Err(AppError::new(format!("Unsupported sync mode: {}", other)));
        }
    };
    if should_run_hooks(&cli.mode, cli.dry_run) {
        run_commands(&session, connection, &profile.post_commands).await?;
    }
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    Ok(summary)
}

fn should_run_hooks(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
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
    let deploy_result = bundle::deploy(
        session,
        connection,
        &opts,
        &built,
        &remote_root,
        &staging,
        cli.dry_run,
        cli.keep_prev,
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
    })
}

async fn incremental_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
    profile: &SyncProfile,
) -> AppResult<SyncSummary> {
    let root = local_root(profile)?;
    ensure_local_path_allowed(connection, &root)?;
    let remote_root = profile.remote_root.trim().to_string();
    let filter = PathFilter::new(profile.include.clone(), profile.exclude.clone(), false)?;
    let sftp = open_sftp_session(session, connection).await?;
    let previous = read_remote_manifest(&sftp, &remote_root)
        .await?
        .unwrap_or_default();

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
        });
    }

    let mut verified = true;
    if !cli.dry_run {
        for relative in &puts {
            let absolute = manifest::local_path(&root, relative)?;
            let target = ensure_remote_relative(&remote_root, relative)
                .map_err(|error| AppError::new(format!("{}: {}", relative, error)))?;
            ensure_remote_dirs(&sftp, &target).await?;
            upload_file_with_sftp_async(&sftp, connection, &absolute, &sftp_path(&target)).await?;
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
    })
}

async fn artifact_mode(
    session: &client::Handle<crate::ssh::RusshClient>,
    connection: &Connection,
    cli: &SyncCli,
    profile: &SyncProfile,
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
        let sftp = open_sftp_session(session, connection).await?;
        let relatives: Vec<String> = files.keys().cloned().collect();
        for relative in &relatives {
            let absolute = root.join(relative);
            let target = ensure_remote_relative(&remote_root, relative)?;
            ensure_remote_dirs(&sftp, &target).await?;
            upload_file_with_sftp_async(&sftp, connection, &absolute, &sftp_path(&target)).await?;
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
    let previous = read_remote_manifest(&sftp, &profile.remote_root)
        .await?
        .unwrap_or_default();
    let _ = sftp.close().await;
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
        .filter(|line| {
            let line = *line;
            !line.is_empty()
                && line != MANIFEST_FILE
                && line != crate::bundle::BUILD_INFO_FILE
                && !line.ends_with(".tmp")
                && !line.split('/').any(|segment| segment == ".git")
        })
        .map(|line| line.to_string())
        .collect())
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

async fn read_remote_manifest(
    sftp: &SftpSession,
    remote_root: &str,
) -> AppResult<Option<Manifest>> {
    let path = format!("{}/{}", remote_root.trim_end_matches('/'), MANIFEST_FILE);
    if sftp.metadata(sftp_path(&path)).await.is_err() {
        return Ok(None);
    }
    let bytes = sftp.read(sftp_path(&path)).await.map_err(|error| {
        AppError::new(format!("Failed to read remote manifest {}: {}", path, error))
    })?;
    Manifest::load(&bytes).map(Some).map_err(|error| {
        AppError::new(format!(
            "Remote manifest {} is corrupted: {}. Remove the file and re-run 'sync incremental --all' to rebuild the baseline.",
            path, error
        ))
    })
}

async fn write_remote_manifest(
    sftp: &SftpSession,
    remote_root: &str,
    manifest: &Manifest,
) -> AppResult<()> {
    let path = format!("{}/{}", remote_root.trim_end_matches('/'), MANIFEST_FILE);
    let temp_path = format!("{}.tmp", path);
    let bytes = manifest.to_bytes()?;
    {
        let mut file = sftp
            .open_with_flags(
                sftp_path(&temp_path),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .map_err(|error| {
                AppError::new(format!(
                    "Failed to write remote manifest {}: {}",
                    temp_path, error
                ))
            })?;
        file.write_all(&bytes).await?;
        file.shutdown().await?;
    }
    let temp = sftp_path(&temp_path);
    let target = sftp_path(&path);
    if let Err(error) = sftp.rename(temp.clone(), target.clone()).await {
        // Servers without POSIX overwrite-rename: drop the old manifest and retry.
        let _ = sftp.remove_file(target.clone()).await;
        sftp.rename(temp, target).await.map_err(|retry_error| {
            AppError::new(format!(
                "Failed to finalize remote manifest {} -> {}: {} (rename: {})",
                temp_path, path, retry_error, error
            ))
        })?;
    }
    Ok(())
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
}
