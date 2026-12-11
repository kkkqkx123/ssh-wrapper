use crate::error::{AppError, AppResult};
use crate::manifest;
use crate::utils::{ensure_remote_relative, path_absolute};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const SYNC_CONFIG_VERSION: u8 = 1;
pub(crate) const DEFAULT_LOCK_TTL_SECS: u64 = 30 * 60;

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
            "Failed to read sync config {}: {}. Create it first (see the shipped example.sync.json).",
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

pub(crate) fn effective_staging(profile: &SyncProfile, remote_root: &str) -> String {
    profile
        .staging_dir
        .clone()
        .unwrap_or_else(|| super::remote::remote_parent(remote_root))
}

pub(crate) fn warn_shared_staging(file: &SyncConfigFile) {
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

pub(crate) fn reject_shared_staging_for_bundle(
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
