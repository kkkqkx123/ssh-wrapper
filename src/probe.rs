use crate::config::Connection;
use crate::error::{AppError, CODE_REMOTE_TOOL_MISSING};
use crate::ssh::{execute_remote_command_with_session_async, RusshClient};
use russh::client;

/// Remote tool capabilities probed once per operation. Each field answers
/// "does the remote host have this tool, and support the flag we need".
/// Fail-closed: an absent capability is reported as missing, never assumed.
#[derive(Debug, Clone, Default)]
pub struct RemoteCapabilities {
    pub tar: bool,
    pub tar_zstd: bool,
    pub tar_strip_components: bool,
    pub zstd: bool,
    pub gzip: bool,
    pub find: bool,
    pub wc: bool,
    pub grep: bool,
    pub patch: bool,
}

/// Outcome of a capability probe. `error` is set when the probe command could
/// not run at all (connection/shell problem); callers must not confuse that
/// with "the tools are missing".
#[derive(Debug, Clone, Default)]
pub struct RemoteProbe {
    pub caps: RemoteCapabilities,
    pub error: Option<String>,
}

/// Capability names accepted by [`RemoteCapabilities::missing_required`].
pub const CAP_TAR: &str = "tar";
pub const CAP_TAR_ZSTD: &str = "tar --zstd";
pub const CAP_TAR_STRIP: &str = "tar --strip-components";
pub const CAP_ZSTD: &str = "zstd";
pub const CAP_GZIP: &str = "gzip";
pub const CAP_FIND: &str = "find";
pub const CAP_WC: &str = "wc";
pub const CAP_GREP: &str = "grep";
pub const CAP_PATCH: &str = "patch";

/// Single exec round-trip that prints `key=1`/`key=0` lines. `tar_zstd_flag`
/// only says `tar --help` knows the flag; the executable check is combined with
/// it in [`parse_probe_output`].
const PROBE_COMMAND: &str = "{ \
    command -v tar >/dev/null 2>&1 && echo tar=1 || echo tar=0; \
    command -v zstd >/dev/null 2>&1 && echo zstd=1 || echo zstd=0; \
    command -v gzip >/dev/null 2>&1 && echo gzip=1 || echo gzip=0; \
    command -v find >/dev/null 2>&1 && echo find=1 || echo find=0; \
    command -v wc >/dev/null 2>&1 && echo wc=1 || echo wc=0; \
    command -v grep >/dev/null 2>&1 && echo grep=1 || echo grep=0; \
    command -v patch >/dev/null 2>&1 && echo patch=1 || echo patch=0; \
    tar --help 2>&1 | grep -q -- '--strip-components' && echo tar_strip=1 || echo tar_strip=0; \
    tar --help 2>&1 | grep -q -- '--zstd' && echo tar_zstd_flag=1 || echo tar_zstd_flag=0; \
} 2>/dev/null";

impl RemoteCapabilities {
    /// Probe the remote host in a single exec round-trip. A probe that cannot
    /// run reports `error` instead of pretending every tool is absent.
    pub async fn probe(
        session: &client::Handle<RusshClient>,
        connection: &Connection,
    ) -> RemoteProbe {
        match execute_remote_command_with_session_async(session, connection, PROBE_COMMAND, false)
            .await
        {
            Ok(output) => RemoteProbe {
                caps: parse_probe_output(&output),
                error: None,
            },
            Err(error) => RemoteProbe {
                caps: RemoteCapabilities::default(),
                error: Some(error.to_string()),
            },
        }
    }

    /// Names of the required capabilities that are absent. `needs` holds any of
    /// the `CAP_*` constants.
    pub fn missing_required(&self, needs: &[&str]) -> Vec<String> {
        let mut missing = Vec::new();
        for need in needs.iter().copied() {
            if !self.has(need) {
                missing.push(need.to_string());
            }
        }
        missing
    }

    fn has(&self, need: &str) -> bool {
        match need {
            CAP_TAR => self.tar,
            CAP_TAR_STRIP => self.tar_strip_components,
            CAP_TAR_ZSTD => self.tar_zstd,
            CAP_ZSTD => self.zstd,
            CAP_GZIP => self.gzip,
            CAP_FIND => self.find,
            CAP_WC => self.wc,
            CAP_GREP => self.grep,
            CAP_PATCH => self.patch,
            _ => true,
        }
    }
}

/// Parse the `key=1` lines emitted by [`PROBE_COMMAND`]. `tar_zstd` requires
/// both the `--zstd` flag in `tar --help` and a `zstd` executable on PATH,
/// because GNU tar shells out to `zstd` for extraction.
fn parse_probe_output(output: &str) -> RemoteCapabilities {
    let mut caps = RemoteCapabilities::default();
    let mut tar_zstd_flag = false;
    for line in output.lines() {
        match line.trim() {
            "tar=1" => caps.tar = true,
            "zstd=1" => caps.zstd = true,
            "gzip=1" => caps.gzip = true,
            "find=1" => caps.find = true,
            "wc=1" => caps.wc = true,
            "grep=1" => caps.grep = true,
            "patch=1" => caps.patch = true,
            "tar_strip=1" => caps.tar_strip_components = true,
            "tar_zstd_flag=1" => tar_zstd_flag = true,
            _ => {}
        }
    }
    caps.tar_zstd = tar_zstd_flag && caps.zstd;
    caps
}

/// Builds the structured `remote-tool-missing` error shared by bundle and sync.
/// `missing` carries the absent tool names and `hint` tells the operator how to
/// fix it or which degraded path to choose.
pub fn missing_tools_error(missing: &[String]) -> AppError {
    AppError::coded(
        CODE_REMOTE_TOOL_MISSING,
        format!(
            "remote host is missing required tools: {}",
            missing.join(", ")
        ),
    )
    .with_detail("missing", serde_json::json!(missing))
    .with_detail("hint", missing_tools_hint(missing))
}

fn missing_tools_hint(missing: &[String]) -> String {
    let has = |name: &str| missing.iter().any(|item| item.as_str() == name);
    let mut hints: Vec<&str> = Vec::new();
    if has(CAP_TAR) || has(CAP_TAR_STRIP) {
        hints.push(
            "install GNU tar on the remote host \
             (busybox tar may lack --strip-components; set stripComponents=0)",
        );
    }
    if has(CAP_TAR_ZSTD) || has(CAP_ZSTD) {
        hints.push("install zstd on the remote host or set bundle.format=tar.gz");
    }
    if has(CAP_GZIP) {
        hints.push("install gzip on the remote host or set bundle.format=tar");
    }
    if has(CAP_FIND) || has(CAP_WC) {
        hints.push("install findutils/coreutils on the remote host (delete=mirror needs find)");
    }
    if has(CAP_GREP) {
        hints.push("install grep on the remote host");
    }
    if has(CAP_PATCH) {
        hints.push("install patch on the remote host");
    }
    if hints.is_empty() {
        hints.push("install the missing remote tools or switch to an SFTP-only mode");
    }
    hints.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_requires_zstd_executable_for_tar_zstd() {
        // `tar --help` knows --zstd but there is no zstd binary: must be absent.
        let caps = parse_probe_output("tar=1\ntar_strip=1\ntar_zstd_flag=1\nzstd=0\n");
        assert!(caps.tar);
        assert!(caps.tar_strip_components);
        assert!(!caps.zstd);
        assert!(!caps.tar_zstd);

        let caps = parse_probe_output("tar=1\ntar_zstd_flag=1\nzstd=1\n");
        assert!(caps.tar_zstd);
    }

    #[test]
    fn parse_missing_tools_are_absent() {
        let caps = parse_probe_output("tar=0\nfind=0\nwc=0\ngzip=0\n");
        assert_eq!(
            caps.missing_required(&[CAP_TAR, CAP_FIND, CAP_WC, CAP_GZIP]),
            vec![
                "tar".to_string(),
                "find".to_string(),
                "wc".to_string(),
                "gzip".to_string()
            ]
        );
    }

    #[test]
    fn missing_required_reports_absent_caps() {
        let caps = RemoteCapabilities {
            tar: true,
            tar_zstd: false,
            tar_strip_components: true,
            ..RemoteCapabilities::default()
        };
        assert!(caps.missing_required(&[CAP_TAR, CAP_TAR_STRIP]).is_empty());
        assert_eq!(
            caps.missing_required(&[CAP_TAR, CAP_TAR_ZSTD]),
            vec!["tar --zstd".to_string()]
        );
    }

    #[test]
    fn missing_tools_error_is_code_keyed() {
        let error = missing_tools_error(&["tar".to_string()]);
        assert_eq!(error.to_json()["error"], CODE_REMOTE_TOOL_MISSING);
        assert_eq!(error.to_json()["missing"][0], "tar");
        let hint = error.to_json()["hint"].as_str().unwrap_or_default().to_string();
        assert!(hint.to_lowercase().contains("tar"));
    }

    #[test]
    fn missing_tools_hint_mentions_degraded_format() {
        let hint = missing_tools_hint(&[CAP_TAR_ZSTD.to_string()]);
        assert!(hint.contains("tar.gz"));
        let hint = missing_tools_hint(&[CAP_GZIP.to_string()]);
        assert!(hint.contains("format=tar"));
    }
}
