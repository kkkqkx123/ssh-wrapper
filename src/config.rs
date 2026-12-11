use crate::error::{AppError, AppResult};
use crate::utils::{path_absolute, write_private_file};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand_core::{OsRng, RngCore};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self};
use std::path::{Path, PathBuf};
use url::Url;

pub const PASSWORD_REF_PREFIX: &str = "ssh-wrapper:";

const SECRET_KEY_FILE: &str = "secret.key";
const SECRETS_FILE: &str = "secrets.json";
const MIGRATION_LOCK_FILE: &str = ".password-migration.lock";
const SECRETS_VERSION: u8 = 1;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawConnection {
    pub name: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub password_ref: Option<String>,
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
    pub socks_proxy: Option<String>,
    pub jump_host: Option<String>,
    pub pty: Option<bool>,
    pub keepalive_interval_secs: Option<u64>,
    pub allowed_local_paths: Option<Vec<String>>,
    pub command_whitelist: Option<Vec<String>>,
    pub command_blacklist: Option<Vec<String>>,
    pub tool_allowlist: Option<Vec<String>>,
    pub tool_denylist: Option<Vec<String>>,
    pub tool_remote_roots: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct PatternRule {
    pub regex: Regex,
}

#[derive(Debug, Clone)]
pub struct Connection {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub password_ref: Option<String>,
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
    pub socks_proxy: Option<String>,
    pub jump_host: Option<String>,
    pub pty: Option<bool>,
    pub keepalive_interval_secs: Option<u64>,
    pub allowed_local_paths: Vec<String>,
    pub command_whitelist: Vec<PatternRule>,
    pub command_blacklist: Vec<PatternRule>,
    pub tool_allowlist: Vec<String>,
    pub tool_denylist: Vec<String>,
    pub tool_remote_roots: Vec<String>,
}

#[derive(Debug)]
pub struct GlobalArgs {
    pub config_path: PathBuf,
    pub help: bool,
    pub version: bool,
    pub no_cache: bool,
    pub insecure_skip_host_key: bool,
    pub cache_ttl_ms: Option<u64>,
    pub args: Vec<String>,
}

#[derive(Debug)]
pub struct ExecuteArgs {
    pub global: GlobalArgs,
    pub connection_name: String,
    pub command: String,
    pub command_file: Option<String>,
    pub directory: Option<String>,
    pub timeout_ms: u64,
    pub pty: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadResumeMeta {
    pub file_size: u64,
    pub modified_ms: u64,
    pub chunk_bytes: usize,
}

#[derive(Debug)]
pub struct TransferArgs {
    pub global: GlobalArgs,
    pub connection_name: String,
    pub local_path: String,
    pub remote_path: String,
}

#[derive(Debug)]
pub struct SocksProxy {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct SecretsFile {
    version: u8,
    items: HashMap<String, SecretItem>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SecretItem {
    nonce: String,
    ciphertext: String,
}

struct MigrationLock {
    _guard: crate::utils::FileLockGuard,
}

impl MigrationLock {
    fn acquire(config_path: &Path) -> AppResult<Self> {
        let path = config_dir(config_path)?.join(MIGRATION_LOCK_FILE);
        let guard = crate::utils::FileLockGuard::acquire_blocking(&path)?;
        Ok(Self { _guard: guard })
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(value) = std::env::var("AGENT_SSH_CONFIG") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    crate::utils::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agent-ssh-cli")
        .join("config.json")
}

const EXAMPLE_CONFIG_TEMPLATE: &str = include_str!("../example.config.json");

pub fn init_config(target: &Path, force: bool) -> AppResult<()> {
    if target.exists() && !force {
        return Err(AppError::new(format!(
            "Config file already exists: {}. Use --force to overwrite it",
            target.display()
        )));
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(target, EXAMPLE_CONFIG_TEMPLATE).map_err(|error| {
        AppError::new(format!(
            "Failed to write config to {}: {}",
            target.display(),
            error
        ))
    })?;
    println!("Config initialized at {}", target.display());
    Ok(())
}

fn is_non_empty(value: &Option<String>) -> bool {
    value.as_ref().is_some_and(|item| !item.trim().is_empty())
}

fn ensure_string_array(
    values: Option<Vec<String>>,
    field_name: &str,
    index: usize,
) -> AppResult<Vec<String>> {
    values
        .unwrap_or_default()
        .into_iter()
        .map(|value| {
            if value.trim().is_empty() {
                return Err(AppError::new(format!(
                    "Connection entry {} has an empty value in {}",
                    index + 1,
                    field_name
                )));
            }
            Ok(value)
        })
        .collect()
}

fn ensure_regex_array(
    values: Option<Vec<String>>,
    field_name: &str,
    index: usize,
) -> AppResult<Vec<PatternRule>> {
    values
        .unwrap_or_default()
        .into_iter()
        .map(|pattern| {
            if pattern.trim().is_empty() {
                return Err(AppError::new(format!(
                    "Connection entry {} has an empty value in {}",
                    index + 1,
                    field_name
                )));
            }
            let regex = Regex::new(&pattern).map_err(|error| {
                AppError::new(format!(
                    "Connection entry {} has an invalid regex in {}: {} - {}",
                    index + 1,
                    field_name,
                    pattern,
                    error
                ))
            })?;
            Ok(PatternRule { regex })
        })
        .collect()
}

pub fn normalize_entry(entry: RawConnection, index: usize) -> AppResult<Connection> {
    let name = entry
        .name
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::new(format!("Connection entry {} is missing name", index + 1)))?;
    let host = entry
        .host
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::new(format!("Connection entry {} is missing host", index + 1)))?;
    let username = entry
        .username
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            AppError::new(format!(
                "Connection entry {} is missing username",
                index + 1
            ))
        })?;
    let port = entry.port.unwrap_or(22);
    if port == 0 {
        return Err(AppError::new(format!(
            "Connection entry {} has an invalid port",
            index + 1
        )));
    }
    let has_password = is_non_empty(&entry.password);
    let has_password_ref = is_non_empty(&entry.password_ref);
    let has_private_key = is_non_empty(&entry.private_key);
    let auth_count = [has_password || has_password_ref, has_private_key]
        .iter()
        .filter(|item| **item)
        .count();
    if auth_count == 0 {
        return Err(AppError::new(format!(
            "Connection entry {} must specify one authentication method (password, passwordRef, or privateKey)",
            index + 1
        )));
    }
    if auth_count > 1 {
        return Err(AppError::new(format!(
            "Connection entry {} can only specify one authentication method",
            index + 1
        )));
    }
    if entry
        .password_ref
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(AppError::new(format!(
            "Connection entry {} has an empty passwordRef",
            index + 1
        )));
    }
    if entry
        .passphrase
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(AppError::new(format!(
            "Connection entry {} has an empty passphrase",
            index + 1
        )));
    }
    if entry
        .socks_proxy
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(AppError::new(format!(
            "Connection entry {} has an empty socksProxy",
            index + 1
        )));
    }
    if entry
        .jump_host
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(AppError::new(format!(
            "Connection entry {} has an empty jumpHost",
            index + 1
        )));
    }
    if matches!(
        entry.jump_host.as_deref().map(str::trim),
        Some(value) if value == name
    ) {
        return Err(AppError::new(format!(
            "Connection entry {} jumpHost cannot reference itself",
            index + 1
        )));
    }
    let allowed_local_paths =
        ensure_string_array(entry.allowed_local_paths, "allowedLocalPaths", index)?;
    let tool_allowlist =
        ensure_string_array(entry.tool_allowlist, "toolAllowlist", index)?;
    let tool_denylist =
        ensure_string_array(entry.tool_denylist, "toolDenylist", index)?;
    let tool_remote_roots =
        ensure_string_array(entry.tool_remote_roots, "toolRemoteRoots", index)?;
    Ok(Connection {
        name,
        host,
        port,
        username,
        password: entry.password.filter(|_| has_password),
        password_ref: entry.password_ref.filter(|_| has_password_ref),
        private_key: entry.private_key.filter(|_| has_private_key),
        passphrase: entry.passphrase,
        socks_proxy: entry.socks_proxy,
        jump_host: entry.jump_host,
        pty: entry.pty,
        keepalive_interval_secs: entry.keepalive_interval_secs,
        allowed_local_paths,
        command_whitelist: ensure_regex_array(entry.command_whitelist, "commandWhitelist", index)?,
        command_blacklist: ensure_regex_array(entry.command_blacklist, "commandBlacklist", index)?,
        tool_allowlist,
        tool_denylist,
        tool_remote_roots,
    })
}

pub fn load_config(config_path: &Path) -> AppResult<Vec<Connection>> {
    let raw = fs::read_to_string(config_path)?;
    let parsed: Vec<RawConnection> = serde_json::from_str(&raw).map_err(|error| {
        AppError::new(format!(
            "Failed to parse config as a connection array: {}",
            error
        ))
    })?;
    if parsed.is_empty() {
        return Err(AppError::new("Config contains no connections"));
    }
    let configs: Vec<Connection> = parsed
        .into_iter()
        .enumerate()
        .map(|(index, item)| normalize_entry(item, index))
        .collect::<AppResult<Vec<_>>>()?;
    let mut seen = HashSet::new();
    for config in &configs {
        if !seen.insert(config.name.clone()) {
            return Err(AppError::new(format!(
                "Duplicate connection name: {}",
                config.name
            )));
        }
    }
    Ok(configs)
}

pub fn load_config_for_connection(
    config_path: &Path,
    connection_name: &str,
) -> AppResult<Vec<Connection>> {
    let mut configs = load_config(config_path)?;
    let _ = find_connection(&configs, connection_name)?;
    resolve_password_ref_for_connection(config_path, &mut configs, connection_name)?;
    resolve_jump_password_refs(config_path, &mut configs, connection_name)?;
    validate_jump_hosts(&configs)?;
    Ok(configs)
}

pub fn find_connection<'a>(
    configs: &'a [Connection],
    connection_name: &str,
) -> AppResult<&'a Connection> {
    configs
        .iter()
        .find(|item| item.name == connection_name)
        .ok_or_else(|| AppError::new(format!("Connection not found: {}", connection_name)))
}

pub fn validate_jump_hosts(configs: &[Connection]) -> AppResult<()> {
    for connection in configs {
        let Some(jump_name) = connection.jump_host.as_deref() else {
            continue;
        };
        let jump = find_connection(configs, jump_name)?;
        if jump.jump_host.is_some() {
            return Err(AppError::new(format!(
                "Connection {} jumpHost {} is invalid: only one jump level is supported",
                connection.name, jump_name
            )));
        }
    }
    Ok(())
}

pub fn validate_command(connection: &Connection, command: &str) -> AppResult<()> {
    if !connection.command_whitelist.is_empty()
        && !connection
            .command_whitelist
            .iter()
            .any(|item| item.regex.is_match(command))
    {
        return Err(AppError::new("Command rejected by commandWhitelist"));
    }
    if connection
        .command_blacklist
        .iter()
        .any(|item| item.regex.is_match(command))
    {
        return Err(AppError::new("Command rejected by commandBlacklist"));
    }
    Ok(())
}

pub fn parse_socks_proxy(proxy: &str) -> AppResult<SocksProxy> {
    let value = if proxy.contains("://") {
        proxy.to_string()
    } else {
        format!("socks5://{}", proxy)
    };
    let parsed = Url::parse(&value)
        .map_err(|error| AppError::new(format!("Failed to parse socksProxy: {}", error)))?;
    if parsed.scheme() != "socks5" {
        return Err(AppError::new("socksProxy must use the socks5 scheme"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::new("socksProxy is missing host"))?
        .to_string();
    let port = parsed
        .port()
        .ok_or_else(|| AppError::new("socksProxy is missing port"))?;
    let username = (!parsed.username().is_empty()).then(|| parsed.username().to_string());
    let password = parsed.password().map(ToString::to_string);
    if username.is_some() != password.is_some() {
        return Err(AppError::new(
            "socksProxy username and password must be provided together",
        ));
    }
    Ok(SocksProxy {
        host,
        port,
        username,
        password,
    })
}

pub fn prepare_connection_config(config_path: &Path, connection_name: &str) -> AppResult<()> {
    let _ = migrate_plain_password_for_connection(config_path, connection_name)?;
    Ok(())
}

pub fn password_ref_for(connection_name: &str) -> String {
    format!("{}{}", PASSWORD_REF_PREFIX, connection_name)
}

// --- secrets ---

fn config_dir(config_path: &Path) -> AppResult<PathBuf> {
    let absolute = path_absolute(config_path)?;
    absolute
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| AppError::new("Failed to determine config directory"))
}

fn secret_key_path(config_path: &Path) -> AppResult<PathBuf> {
    Ok(config_dir(config_path)?.join(SECRET_KEY_FILE))
}

fn secrets_path(config_path: &Path) -> AppResult<PathBuf> {
    Ok(config_dir(config_path)?.join(SECRETS_FILE))
}

fn load_or_create_secret_key(config_path: &Path) -> AppResult<[u8; 32]> {
    let path = secret_key_path(config_path)?;
    if path.exists() {
        let encoded = fs::read_to_string(&path)?;
        let bytes = BASE64_STANDARD
            .decode(encoded.trim())
            .map_err(|error| AppError::new(format!("Failed to decode secret key: {}", error)))?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| AppError::new("Invalid secret key length"))?;
        return Ok(key);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut key = [0_u8; 32];
    OsRng.fill_bytes(&mut key);
    write_private_file(&path, BASE64_STANDARD.encode(key).as_bytes())?;
    Ok(key)
}

fn load_local_secret_key(config_path: &Path) -> AppResult<[u8; 32]> {
    let path = secret_key_path(config_path)?;
    let encoded = fs::read_to_string(&path).map_err(|error| {
        AppError::new(format!(
            "Failed to read secret key {}: {}",
            path.display(),
            error
        ))
    })?;
    let bytes = BASE64_STANDARD
        .decode(encoded.trim())
        .map_err(|error| AppError::new(format!("Failed to decode secret key: {}", error)))?;
    bytes
        .try_into()
        .map_err(|_| AppError::new("Invalid secret key length"))
}

fn load_secrets(config_path: &Path) -> AppResult<SecretsFile> {
    let path = secrets_path(config_path)?;
    if !path.exists() {
        return Ok(SecretsFile {
            version: SECRETS_VERSION,
            items: HashMap::new(),
        });
    }
    let raw = fs::read_to_string(&path)?;
    let secrets: SecretsFile = serde_json::from_str(&raw)
        .map_err(|error| AppError::new(format!("Failed to parse secrets file: {}", error)))?;
    if secrets.version != SECRETS_VERSION {
        return Err(AppError::new("Unsupported secrets file version"));
    }
    Ok(secrets)
}

fn save_secrets(config_path: &Path, secrets: &SecretsFile) -> AppResult<()> {
    let path = secrets_path(config_path)?;
    let raw = serde_json::to_vec_pretty(secrets)?;
    write_private_file(&path, &raw)
}

fn encrypt_password(config_path: &Path, password_ref: &str, password: &str) -> AppResult<()> {
    let key = load_or_create_secret_key(config_path)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let mut nonce_bytes = [0_u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), password.as_bytes())
        .map_err(|_| AppError::new("Failed to encrypt password"))?;
    let mut secrets = load_secrets(config_path)?;
    secrets.items.insert(
        password_ref.to_string(),
        SecretItem {
            nonce: BASE64_STANDARD.encode(nonce_bytes),
            ciphertext: BASE64_STANDARD.encode(ciphertext),
        },
    );
    save_secrets(config_path, &secrets)
}

pub fn decrypt_password(config_path: &Path, password_ref: &str) -> AppResult<String> {
    let key = load_local_secret_key(config_path)?;
    let secrets = load_secrets(config_path)?;
    let item = secrets.items.get(password_ref).ok_or_else(|| {
        AppError::new(format!(
            "Password ref not found in secrets: {}",
            password_ref
        ))
    })?;
    let nonce = BASE64_STANDARD
        .decode(&item.nonce)
        .map_err(|error| AppError::new(format!("Failed to decode nonce: {}", error)))?;
    if nonce.len() != 12 {
        return Err(AppError::new("Invalid nonce length"));
    }
    let ciphertext = BASE64_STANDARD
        .decode(&item.ciphertext)
        .map_err(|error| AppError::new(format!("Failed to decode ciphertext: {}", error)))?;
    let plaintext = ChaCha20Poly1305::new(Key::from_slice(&key))
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|_| AppError::new(format!("Failed to decrypt password for {}", password_ref)))?;
    String::from_utf8(plaintext).map_err(|error| {
        AppError::new(format!(
            "Failed to convert decrypted password to UTF-8: {}",
            error
        ))
    })
}

pub fn resolve_password_ref_for_connection(
    config_path: &Path,
    configs: &mut [Connection],
    connection_name: &str,
) -> AppResult<()> {
    let config = configs
        .iter_mut()
        .find(|item| item.name == connection_name)
        .ok_or_else(|| AppError::new(format!("Connection not found: {}", connection_name)))?;
    if config.password.is_none() {
        if let Some(password_ref) = config.password_ref.as_deref() {
            config.password = Some(decrypt_password(config_path, password_ref)?);
        }
    }
    Ok(())
}

pub fn resolve_jump_password_refs(
    config_path: &Path,
    configs: &mut [Connection],
    connection_name: &str,
) -> AppResult<()> {
    let jump_name = find_connection(configs, connection_name)?.jump_host.clone();
    if let Some(jump_name) = jump_name {
        resolve_password_ref_for_connection(config_path, configs, &jump_name)?;
    }
    Ok(())
}

fn migrate_plain_password_for_connection(
    config_path: &Path,
    connection_name: &str,
) -> AppResult<bool> {
    let _lock = MigrationLock::acquire(config_path)?;
    let raw = fs::read_to_string(config_path)?;
    let mut values: Vec<serde_json::Value> = serde_json::from_str(&raw).map_err(|error| {
        AppError::new(format!(
            "Failed to parse config as a connection array: {}",
            error
        ))
    })?;
    let mut migrated = false;
    for (index, value) in values.iter_mut().enumerate() {
        let object = value
            .as_object_mut()
            .ok_or_else(|| AppError::new(format!("Config entry {} is not an object", index + 1)))?;
        let name = object
            .get("name")
            .and_then(|item| item.as_str())
            .unwrap_or_default();
        if name != connection_name {
            continue;
        }
        let Some(password) = object.get("password").and_then(|item| item.as_str()) else {
            return Ok(false);
        };
        if password.trim().is_empty() {
            return Ok(false);
        }
        let password = password.to_string();
        let password_ref = object
            .get("passwordRef")
            .and_then(|item| item.as_str())
            .filter(|item| !item.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| password_ref_for(connection_name));
        encrypt_password(config_path, &password_ref, &password)?;
        object.insert(
            "password".to_string(),
            serde_json::Value::String(String::new()),
        );
        object.insert(
            "passwordRef".to_string(),
            serde_json::Value::String(password_ref),
        );
        migrated = true;
        break;
    }
    if migrated {
        write_config_values(config_path, &values)?;
    }
    Ok(migrated)
}

fn write_config_values(config_path: &Path, values: &[serde_json::Value]) -> AppResult<()> {
    let raw = serde_json::to_vec_pretty(values)?;
    let tmp = crate::utils::local_scratch_path(config_path, "write");
    fs::write(&tmp, raw)?;
    fs::rename(tmp, config_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_config(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, content).unwrap();
        (dir, path)
    }

    #[test]
    fn load_config_validates_duplicate_names() {
        let (_dir, path) = write_config(
            r#"[
              {"name":"a","host":"127.0.0.1","username":"root","password":"p"},
              {"name":"a","host":"127.0.0.2","username":"root","password":"p"}
            ]"#,
        );
        let err = load_config(&path).unwrap_err();
        assert!(err.to_string().contains("Duplicate connection name"));
    }

    #[test]
    fn command_blacklist_blocks_matching_command() {
        let connection = normalize_entry(
            serde_json::from_str(
                r#"{"name":"a","host":"127.0.0.1","username":"root","password":"p","commandBlacklist":["(^|[;&|()\\s])rm(\\s|$)"]}"#,
            )
            .unwrap(),
            0,
        )
        .unwrap();
        assert!(validate_command(&connection, "rm -rf /tmp/a").is_err());
        assert!(validate_command(&connection, "pwd").is_ok());
    }

    #[test]
    fn load_config_rejects_agent_auth() {
        let (_dir, path) = write_config(
            r#"[
              {"name":"a","host":"127.0.0.1","username":"root","agent":"/tmp/agent.sock"}
            ]"#,
        );
        let err = load_config(&path).unwrap_err();
        assert!(err
            .to_string()
            .contains("must specify one authentication method"));
    }

    #[test]
    fn passive_password_migration_hides_plain_password() {
        let (_dir, path) = write_config(
            r#"[{"name":"server","host":"127.0.0.1","username":"root","password":"secret"}]"#,
        );
        assert!(migrate_plain_password_for_connection(&path, "server").unwrap());
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("secret"));
        assert!(raw.contains(r#""password": """#));
        assert!(raw.contains(r#""passwordRef": "ssh-wrapper:server""#));
        let configs = load_config_for_connection(&path, "server").unwrap();
        let connection = find_connection(&configs, "server").unwrap();
        assert_eq!(connection.password.as_deref(), Some("secret"));
    }

    #[test]
    fn load_config_for_connection_ignores_unrelated_missing_password_ref() {
        let (_dir, path) = write_config(
            r#"[
              {"name":"key-server","host":"127.0.0.1","username":"root","privateKey":"/tmp/id_rsa"},
              {"name":"bad-password-server","host":"127.0.0.2","username":"root","password":"","passwordRef":"ssh-wrapper:missing"}
            ]"#,
        );
        let configs = load_config_for_connection(&path, "key-server").unwrap();
        let connection = find_connection(&configs, "key-server").unwrap();
        assert_eq!(connection.private_key.as_deref(), Some("/tmp/id_rsa"));
    }

    #[test]
    fn load_config_for_connection_resolves_only_target_password_ref() {
        let (_dir, path) = write_config(
            r#"[
              {"name":"target","host":"127.0.0.1","username":"root","password":"secret"},
              {"name":"bad-password-server","host":"127.0.0.2","username":"root","password":"","passwordRef":"ssh-wrapper:missing"}
            ]"#,
        );
        assert!(migrate_plain_password_for_connection(&path, "target").unwrap());
        let configs = load_config_for_connection(&path, "target").unwrap();
        let connection = find_connection(&configs, "target").unwrap();
        assert_eq!(connection.password.as_deref(), Some("secret"));
    }

    #[test]
    fn passive_password_migration_skips_empty_password() {
        let (_dir, path) = write_config(
            r#"[{"name":"server","host":"127.0.0.1","username":"root","password":"","passwordRef":"ssh-wrapper:server"}]"#,
        );
        assert!(!migrate_plain_password_for_connection(&path, "server").unwrap());
    }

    #[test]
    fn socks_proxy_supports_host_port_without_scheme() {
        let proxy = parse_socks_proxy("127.0.0.1:1080").unwrap();
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 1080);
    }

    #[test]
    fn allowed_local_paths_are_preserved() {
        let connection = normalize_entry(
            serde_json::from_str(
                r#"{"name":"a","host":"127.0.0.1","username":"root","password":"p","allowedLocalPaths":["./tmp","./dist"]}"#,
            )
            .unwrap(),
            0,
        )
        .unwrap();
        assert_eq!(connection.allowed_local_paths, vec!["./tmp", "./dist"]);
    }

    #[test]
    fn init_config_writes_embedded_template() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested/config.json");
        init_config(&target, false).unwrap();
        let body = fs::read_to_string(&target).unwrap();
        assert!(body.contains("host"));
        assert!(body.contains("username"));
    }

    #[test]
    fn init_config_requires_force_to_overwrite() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config.json");
        fs::write(&target, "original").unwrap();
        let error = init_config(&target, false).unwrap_err();
        assert!(error.to_string().contains("--force"));
        init_config(&target, true).unwrap();
        assert_ne!(fs::read_to_string(&target).unwrap(), "original");
    }
}
