use crate::config::Connection;
use crate::error::{AppError, CODE_REMOTE_TOOL_MISSING};
use crate::ssh::{execute_remote_command_with_session_async, RusshClient};
use russh::client;

/// Remote tool capabilities probed once per operation. Each field answers
/// "does the remote host have this tool, and support the flag we need".
/// Fail-closed: a probe that cannot run treats the capability as absent, so the
/// caller reports a clear `remote-tool-missing` error instead of a cryptic
/// stderr from a command that ran halfway.
#[derive(Debug, Clone, Default)]
pub struct RemoteCapabilities {
    pub tar: bool,
    pub tar_zstd: bool,
    pub tar_strip_components: bool,
}

/// Capability names accepted by [`RemoteCapabilities::missing_required`].
pub const CAP_TAR: &str = "tar";
pub const CAP_TAR_ZSTD: &str = "tar --zstd";
pub const CAP_TAR_STRIP: &str = "tar --strip-components";

impl RemoteCapabilities {
    /// Probe the remote host in a single exec round-trip. Never fails: an
    /// unreachable or restricted probe degrades to "all absent".
    pub async fn probe(
        session: &client::Handle<RusshClient>,
        connection: &Connection,
    ) -> Self {
        // `command -v` is POSIX; the `tar --help` checks are best-effort and
        // degrade to "absent" on shells whose tar cannot describe its flags.
        let command = "{ \
            command -v tar >/dev/null 2>&1 && echo tar=1 || echo tar=0; \
            tar --help 2>&1 | grep -q -- '--strip-components' && echo tar_strip=1 || echo tar_strip=0; \
            tar --help 2>&1 | grep -q -- '--zstd' && echo tar_zstd=1 || echo tar_zstd=0; \
        } 2>/dev/null";
        let output =
            match execute_remote_command_with_session_async(session, connection, command, false)
                .await
            {
                Ok(output) => output,
                Err(_) => return Self::default(),
            };
        let mut caps = Self::default();
        for line in output.lines() {
            match line.trim() {
                "tar=1" => caps.tar = true,
                "tar_strip=1" => caps.tar_strip_components = true,
                "tar_zstd=1" => caps.tar_zstd = true,
                _ => {}
            }
        }
        caps
    }

    /// Names of the required capabilities that are absent. `needs` holds any of
    /// [`CAP_TAR`], [`CAP_TAR_STRIP`] and [`CAP_TAR_ZSTD`].
    pub fn missing_required(&self, needs: &[&str]) -> Vec<String> {
        let mut missing = Vec::new();
        for need in needs {
            let present = match *need {
                CAP_TAR => self.tar,
                CAP_TAR_STRIP => self.tar_strip_components,
                CAP_TAR_ZSTD => self.tar_zstd,
                _ => true,
            };
            if !present {
                missing.push((*need).to_string());
            }
        }
        missing
    }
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
    .with_detail(
        "hint",
        "install GNU tar (and zstd for tar.zst) on the remote host, or use bundle.format=tar.gz/tar",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_required_reports_absent_caps() {
        let caps = RemoteCapabilities {
            tar: true,
            tar_zstd: false,
            tar_strip_components: true,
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
    }
}
