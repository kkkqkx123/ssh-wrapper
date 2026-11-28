use crate::config::{Connection, GlobalArgs};
use crate::error::{AppError, AppResult};
use crate::known_hosts::HostKeyContext;
#[cfg(unix)]
use crate::ssh::connect_russh;
#[cfg(unix)]
use russh::{ChannelMsg, Disconnect};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub struct ShellArgs {
    pub global: GlobalArgs,
    pub connection_name: String,
    pub directory: Option<String>,
}

pub fn parse_shell_args(argv: Vec<String>) -> AppResult<ShellArgs> {
    let global = crate::args::parse_global_args(argv)?;
    if global.help || global.version {
        return Ok(ShellArgs {
            global,
            connection_name: String::new(),
            directory: None,
        });
    }
    let mut args = global.args.clone();
    let connection_option = crate::args::take_option(&mut args, &["--connection", "-c"])?;
    let directory = crate::args::take_option(&mut args, &["--directory", "-d"])?;
    let connection_positional = crate::args::take_positional(&mut args, "connectionName")?;
    crate::args::ensure_no_mixed(&connection_option, &connection_positional, "connectionName")?;
    crate::args::ensure_no_unknown_options(&args)?;
    crate::args::ensure_no_extra_positionals(&args)?;
    let connection_name = connection_option.or(connection_positional).ok_or_else(|| {
        AppError::new(
            "The required parameter connectionName is missing. Use--help to view the instructions",
        )
    })?;
    Ok(ShellArgs {
        global,
        connection_name,
        directory,
    })
}

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

#[cfg(unix)]
struct RawModeGuard {
    fd: i32,
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter(fd: i32) -> AppResult<Self> {
        let mut original = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(AppError::new(format!(
                "Failed to read terminal attributes: {}",
                std::io::Error::last_os_error()
            )));
        }
        let original = unsafe { original.assume_init() };
        let mut raw = original;
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(AppError::new(format!(
                "Failed to enable raw terminal mode: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self { fd, original })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.original) };
    }
}

#[cfg(unix)]
fn terminal_size(fd: i32) -> (u32, u32) {
    let mut winsize = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut winsize) } == 0
        && winsize.ws_row > 0
        && winsize.ws_col > 0
    {
        (winsize.ws_row as u32, winsize.ws_col as u32)
    } else {
        (24, 80)
    }
}

pub fn run_shell_sync(
    parsed: &ShellArgs,
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
) -> AppResult<i32> {
    #[cfg(not(unix))]
    {
        let _ = (parsed, configs, connection, host_key);
        return Err(AppError::new(
            "Interactive shell is not supported on this platform yet",
        ));
    }

    #[cfg(unix)]
    {
        let stdin_fd = std::io::stdin().as_raw_fd();
        if unsafe { libc::isatty(stdin_fd) } == 0 {
            return Err(AppError::new(
                "stdin is not a terminal; interactive shell requires a TTY",
            ));
        }
        let (rows, cols) = terminal_size(stdin_fd);
        let directory = parsed.directory.clone();
        let runtime = tokio::runtime::Runtime::new().map_err(|error| {
            AppError::new(format!("Failed to create tokio runtime: {}", error))
        })?;
        let _raw = RawModeGuard::enter(stdin_fd)?;
        let exit_code = runtime.block_on(shell_session(
            configs,
            connection,
            host_key,
            rows,
            cols,
            directory,
        ))?;
        Ok(exit_code)
    }
}

#[cfg(unix)]
async fn shell_session(
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
    rows: u32,
    cols: u32,
    directory: Option<String>,
) -> AppResult<i32> {
    let session = connect_russh(configs, connection, host_key).await?;
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to open session channel on {}: {}",
                connection.name, error
            ))
        })?;
    channel
        .request_pty(true, "xterm", cols, rows, 0, 0, &[])
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to request PTY on {}: {}",
                connection.name, error
            ))
        })?;
    channel
        .request_shell(true)
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to request shell on {}: {}",
                connection.name, error
            ))
        })?;
    if let Some(directory) = directory.as_deref() {
        let command = format!("cd -- {} \r", crate::utils::shell_json_quote(directory)?);
        channel
            .data(command.as_bytes())
            .await
            .map_err(|error| {
                AppError::new(format!(
                    "Failed to send initial command on {}: {}",
                    connection.name, error
                ))
            })?;
    }

    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    let mut sigwinch =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let mut exit_code: u32 = 0;
    let mut buffer = vec![0_u8; 8192];
    loop {
        tokio::select! {
            _ = sigwinch.recv() => {
                let (new_rows, new_cols) = terminal_size(std::io::stdin().as_raw_fd());
                let _ = channel
                    .window_change(new_cols, new_rows, 0, 0)
                    .await;
            }
            read = stdin.read(&mut buffer) => {
                match read {
                    Ok(0) => {
                        let _ = channel.eof().await;
                        break;
                    }
                    Ok(size) => {
                        if channel.data(&buffer[..size]).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = channel.eof().await;
                        break;
                    }
                }
            }
            message = channel.wait() => {
                match message {
                    Some(ChannelMsg::Data { data }) => {
                        if stdout.write_all(&data).await.is_err() {
                            break;
                        }
                        let _ = stdout.flush().await;
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if stderr.write_all(&data).await.is_err() {
                            break;
                        }
                        let _ = stderr.flush().await;
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = exit_status;
                    }
                    Some(ChannelMsg::Eof) | None => break,
                    _ => {}
                }
            }
        }
    }
    let _ = channel.eof().await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    Ok(exit_code as i32)
}
