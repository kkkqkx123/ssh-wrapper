use crate::config::{validate_command, Connection};
use crate::error::AppResult;
use crate::ssh::execute_remote_command_with_session_async;
use russh::client;

pub(crate) async fn run_commands(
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

pub(crate) fn should_run_hooks(mode: &str, dry_run: bool) -> bool {
    mode != "status" && !dry_run
}

/// Post-transfer hooks run only for real mutating runs. `--if-changed` further
/// suppresses them when the run reported no changes, so idempotent CI re-runs
/// do not trigger restarts on a no-op sync.
pub(crate) fn should_run_post_hooks(
    mode: &str,
    dry_run: bool,
    if_changed: bool,
    changed: bool,
) -> bool {
    should_run_hooks(mode, dry_run) && !(if_changed && !changed)
}
