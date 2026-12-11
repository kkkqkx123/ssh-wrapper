use crate::config::{find_connection, parse_socks_proxy, Connection, SocksProxy};
use crate::error::{AppError, AppResult};
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg};
use russh::{client, ChannelMsg, Disconnect, Preferred};
use russh_sftp::client::SftpSession;
use std::borrow::Cow;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub trait SshStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

impl<T> SshStream for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

pub struct RusshClient {
    pub host_key: crate::known_hosts::HostKeyContext,
}

impl client::Handler for RusshClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let fingerprint = crate::known_hosts::fingerprint_of(server_public_key);
        match crate::known_hosts::verify_host_key(&self.host_key, &fingerprint) {
            Ok(()) => Ok(true),
            Err(error) => Err(russh::Error::IO(std::io::Error::other(error.to_string()))),
        }
    }
}

// --- SOCKS5 ---

async fn read_exact_async(stream: &mut tokio::net::TcpStream, length: usize) -> AppResult<Vec<u8>> {
    let mut buffer = vec![0_u8; length];
    stream.read_exact(&mut buffer).await?;
    Ok(buffer)
}

async fn authenticate_socks_proxy(
    stream: &mut tokio::net::TcpStream,
    proxy: &SocksProxy,
) -> AppResult<()> {
    let method = if proxy.username.is_some() { 0x02 } else { 0x00 };
    stream.write_all(&[0x05, 0x01, method]).await?;
    let response = read_exact_async(stream, 2).await?;
    if response[0] != 0x05 {
        return Err(AppError::new("Invalid SOCKS5 proxy greeting response"));
    }
    if response[1] == 0xff {
        return Err(AppError::new(
            "SOCKS5 proxy rejected the offered authentication method",
        ));
    }
    if response[1] == 0x00 {
        return Ok(());
    }
    if response[1] != 0x02 || proxy.username.is_none() {
        return Err(AppError::new(
            "SOCKS5 proxy requires username/password authentication but none is configured",
        ));
    }
    let username = proxy.username.as_deref().unwrap_or_default().as_bytes();
    let password = proxy.password.as_deref().unwrap_or_default().as_bytes();
    if username.len() > 255 || password.len() > 255 {
        return Err(AppError::new(
            "SOCKS5 proxy username/password must be at most 255 bytes",
        ));
    }
    let mut request = Vec::with_capacity(3 + username.len() + password.len());
    request.push(0x01);
    request.push(username.len() as u8);
    request.extend_from_slice(username);
    request.push(password.len() as u8);
    request.extend_from_slice(password);
    stream.write_all(&request).await?;
    let auth_response = read_exact_async(stream, 2).await?;
    if auth_response[1] != 0x00 {
        return Err(AppError::new("SOCKS5 proxy authentication failed"));
    }
    Ok(())
}

fn encode_target_address(host: &str) -> AppResult<Vec<u8>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(match ip {
            IpAddr::V4(addr) => {
                let mut bytes = vec![0x01];
                bytes.extend_from_slice(&addr.octets());
                bytes
            }
            IpAddr::V6(addr) => {
                let mut bytes = vec![0x04];
                bytes.extend_from_slice(&addr.octets());
                bytes
            }
        });
    }
    let host_bytes = host.as_bytes();
    if host_bytes.len() > 255 {
        return Err(AppError::new(
            "SOCKS5 target hostname must be at most 255 bytes",
        ));
    }
    let mut bytes = vec![0x03, host_bytes.len() as u8];
    bytes.extend_from_slice(host_bytes);
    Ok(bytes)
}

async fn read_socks_connect_response(stream: &mut tokio::net::TcpStream) -> AppResult<()> {
    let header = read_exact_async(stream, 4).await?;
    if header[0] != 0x05 {
        return Err(AppError::new("Invalid SOCKS5 connect response"));
    }
    if header[1] != 0x00 {
        return Err(AppError::new(format!(
            "SOCKS5 proxy connect failed with status {}",
            header[1]
        )));
    }
    if header[2] != 0x00 {
        return Err(AppError::new(
            "SOCKS5 connect response has a non-zero reserved byte",
        ));
    }
    match header[3] {
        0x01 => {
            read_exact_async(stream, 4).await?;
        }
        0x04 => {
            read_exact_async(stream, 16).await?;
        }
        0x03 => {
            let len = read_exact_async(stream, 1).await?[0] as usize;
            read_exact_async(stream, len).await?;
        }
        _ => {
            return Err(AppError::new(
                "SOCKS5 connect response has an unknown address type",
            ))
        }
    }
    read_exact_async(stream, 2).await?;
    Ok(())
}

pub async fn connect_socks_proxy(connection: &Connection) -> AppResult<tokio::net::TcpStream> {
    let proxy = parse_socks_proxy(
        connection
            .socks_proxy
            .as_deref()
            .ok_or_else(|| AppError::new("socksProxy is not configured for this connection"))?,
    )?;
    let mut stream = tokio::net::TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
    authenticate_socks_proxy(&mut stream, &proxy).await?;
    let mut request = vec![0x05, 0x01, 0x00];
    request.extend_from_slice(&encode_target_address(&connection.host)?);
    request.extend_from_slice(&connection.port.to_be_bytes());
    stream.write_all(&request).await?;
    read_socks_connect_response(&mut stream).await?;
    Ok(stream)
}

// --- SSH connection ---

pub async fn connect_russh(
    configs: &[Connection],
    connection: &Connection,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<client::Handle<RusshClient>> {
    let stream = open_connection_stream(configs, connection, host_key).await?;
    connect_russh_over_stream(connection, stream, host_key).await
}

async fn connect_russh_direct(
    connection: &Connection,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<client::Handle<RusshClient>> {
    let stream: Box<dyn SshStream> = if connection.socks_proxy.is_some() {
        Box::new(connect_socks_proxy(connection).await?)
    } else {
        Box::new(tokio::net::TcpStream::connect((connection.host.as_str(), connection.port)).await?)
    };
    connect_russh_over_stream(connection, stream, host_key).await
}

async fn connect_russh_over_stream(
    connection: &Connection,
    stream: Box<dyn SshStream>,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<client::Handle<RusshClient>> {
    let config = client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(
            connection.keepalive_interval_secs.unwrap_or(15),
        )),
        preferred: Preferred {
            kex: Cow::Owned(vec![
                russh::kex::CURVE25519,
                russh::kex::CURVE25519_PRE_RFC_8731,
                russh::kex::DH_GEX_SHA256,
                russh::kex::DH_G14_SHA256,
                russh::kex::DH_G14_SHA1,
                russh::kex::DH_GEX_SHA1,
                russh::kex::DH_G1_SHA1,
                russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
            ]),
            mac: Cow::Owned(vec![
                russh::mac::HMAC_SHA512_ETM,
                russh::mac::HMAC_SHA256_ETM,
                russh::mac::HMAC_SHA512,
                russh::mac::HMAC_SHA256,
                russh::mac::HMAC_SHA1_ETM,
                russh::mac::HMAC_SHA1,
            ]),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut session = client::connect_stream(
        Arc::new(config),
        stream,
        RusshClient {
            host_key: host_key.clone(),
        },
    )
    .await
    .map_err(|error| {
        AppError::new(format!(
            "Failed to establish SSH connection {}: {}",
            connection.name, error
        ))
    })?;
    authenticate_russh(connection, &mut session).await?;
    Ok(session)
}

async fn open_connection_stream(
    configs: &[Connection],
    connection: &Connection,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<Box<dyn SshStream>> {
    if let Some(jump_name) = connection.jump_host.as_deref() {
        let jump = find_connection(configs, jump_name)?;
        let jump_host_key = host_key.clone_for(jump);
        let jump_session = connect_russh_direct(jump, &jump_host_key).await?;
        let channel = jump_session
            .channel_open_direct_tcpip(
                connection.host.clone(),
                u32::from(connection.port),
                "127.0.0.1",
                0,
            )
            .await
            .map_err(|error| {
                AppError::new(format!(
                    "Failed to open direct-tcpip channel to {} via jump host {}: {}",
                    connection.name, jump.name, error
                ))
            })?;
        return Ok(Box::new(channel.into_stream()));
    }
    if connection.socks_proxy.is_some() {
        return Ok(Box::new(connect_socks_proxy(connection).await?));
    }
    Ok(Box::new(
        tokio::net::TcpStream::connect((connection.host.as_str(), connection.port)).await?,
    ))
}

async fn authenticate_russh(
    connection: &Connection,
    session: &mut client::Handle<RusshClient>,
) -> AppResult<()> {
    if let Some(password) = connection.password.as_deref() {
        let auth = session
            .authenticate_password(connection.username.clone(), password.to_string())
            .await
            .map_err(|error| {
                AppError::new(format!(
                    "SSH password authentication error for {}: {}",
                    connection.name, error
                ))
            })?;
        if !auth.success() {
            return Err(AppError::new(format!(
                "SSH password authentication failed for {}",
                connection.name
            )));
        }
        return Ok(());
    }
    let private_key = connection.private_key.as_deref().ok_or_else(|| {
        AppError::new(format!(
            "Connection {} has no private key configured",
            connection.name
        ))
    })?;
    let key_pair =
        load_secret_key(private_key, connection.passphrase.as_deref()).map_err(|error| {
            AppError::new(format!(
                "Failed to load private key for {} from {}: {}",
                connection.name, private_key, error
            ))
        })?;
    let hash_alg = session
        .best_supported_rsa_hash()
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to negotiate RSA hash for {}: {}",
                connection.name, error
            ))
        })?
        .flatten();
    let auth = session
        .authenticate_publickey(
            connection.username.clone(),
            PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
        )
        .await
        .map_err(|error| {
            AppError::new(format!(
                "SSH publickey authentication error for {}: {}",
                connection.name, error
            ))
        })?;
    if !auth.success() {
        return Err(AppError::new(format!(
            "SSH publickey authentication failed for {}",
            connection.name
        )));
    }
    Ok(())
}

// --- command execution ---

/// Structured result of a remote command execution. Unlike the legacy
/// `String` return, stdout/stderr/exit_code stay separated so callers can
/// branch on the code instead of parsing prose.
#[derive(Debug, Clone)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration_ms: u64,
    pub output_path: Option<String>,
}

/// Structured exec primitive: separates stdout/stderr/exit_code and bounds
/// retained output. `max_output_bytes == 0` keeps everything; when the bound
/// is hit the retained prefix is truncated and `truncated` is set. This is the
/// building block the tool layer uses; the legacy string-returning functions
/// below wrap it to preserve their exact prior behavior.
pub async fn exec_capture(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_command: &str,
    pty: bool,
    max_output_bytes: usize,
) -> AppResult<ExecOutcome> {
    let started = std::time::Instant::now();
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|error| {
            AppError::exec_channel_open_failed(format!(
                "Failed to open session channel on {}: {}",
                connection.name, error
            ))
        })?;
    if pty {
        channel
            .request_pty(true, "xterm", 80, 24, 0, 0, &[])
            .await
            .map_err(|error| {
                AppError::new(format!(
                    "Failed to request PTY on {}: {}",
                    connection.name, error
                ))
            })?;
    }
    channel.exec(true, remote_command).await.map_err(|error| {
        AppError::new(format!(
            "Failed to exec command on {}: {}",
            connection.name, error
        ))
    })?;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status = None;
    let mut truncated = false;
    let mut spill_path: Option<std::path::PathBuf> = None;
    let mut spill_file: Option<std::fs::File> = None;

    let ensure_spill = |spill_path: &mut Option<std::path::PathBuf>, spill_file: &mut Option<std::fs::File>, buffered_stdout: &[u8], buffered_stderr: &[u8]| -> Option<()> {
        if spill_file.is_some() {
            return Some(());
        }
        let tag = crate::utils::unique_tmp_tag();
        let path = std::env::temp_dir().join(format!("ssh-wrapper-exec-{tag}.log"));
        let mut file = crate::utils::create_private_append(&path).ok()?;
        use std::io::Write as _;
        let _ = file.write_all(buffered_stdout);
        let _ = file.write_all(b"\n--- stderr ---\n");
        let _ = file.write_all(buffered_stderr);
        *spill_path = Some(path);
        *spill_file = Some(file);
        Some(())
    };

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                if max_output_bytes == 0 || stdout.len() + data.len() <= max_output_bytes {
                    stdout.extend_from_slice(&data);
                } else {
                    let remaining = max_output_bytes.saturating_sub(stdout.len());
                    stdout.extend_from_slice(&data[..remaining.min(data.len())]);
                    truncated = true;
                    ensure_spill(&mut spill_path, &mut spill_file, &stdout, &stderr);
                    if let Some(file) = spill_file.as_mut() {
                        use std::io::Write as _;
                        let _ = file.write_all(&data);
                    }
                }
                if spill_file.is_some() && !truncated {
                    truncated = true;
                }
            }
            ChannelMsg::ExtendedData { data, .. } => {
                if max_output_bytes == 0 || stderr.len() + data.len() <= max_output_bytes {
                    stderr.extend_from_slice(&data);
                } else {
                    let remaining = max_output_bytes.saturating_sub(stderr.len());
                    stderr.extend_from_slice(&data[..remaining.min(data.len())]);
                    truncated = true;
                    ensure_spill(&mut spill_path, &mut spill_file, &stdout, &stderr);
                    if let Some(file) = spill_file.as_mut() {
                        use std::io::Write as _;
                        let _ = file.write_all(&data);
                    }
                }
            }
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            _ => {}
        }
    }
    Ok(ExecOutcome {
        exit_code: exit_status.unwrap_or(0) as i32,
        stdout: String::from_utf8_lossy(&stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&stderr).trim_end().to_string(),
        truncated,
        duration_ms: started.elapsed().as_millis() as u64,
        output_path: spill_path.map(|item| item.to_string_lossy().to_string()),
    })
}

pub async fn execute_remote_command_with_session_async(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
    remote_command: &str,
    pty: bool,
) -> AppResult<String> {
    let outcome = exec_capture(session, connection, remote_command, pty, 0).await?;
    if outcome.exit_code != 0 {
        let mut parts = Vec::new();
        if !outcome.stdout.is_empty() {
            parts.push(outcome.stdout);
        }
        if !outcome.stderr.is_empty() {
            parts.push(format!("[stderr]\n{}", outcome.stderr));
        }
        parts.push(format!("[exit code] {}", outcome.exit_code));
        return Err(AppError::new(parts.join("\n")));
    }
    Ok(outcome.stdout)
}

pub async fn execute_remote_command_async(
    configs: &[Connection],
    connection: &Connection,
    remote_command: &str,
    pty: bool,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<String> {
    let session = connect_russh(configs, connection, host_key).await?;
    let result =
        execute_remote_command_with_session_async(&session, connection, remote_command, pty).await;
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "English")
        .await;
    result
}

pub fn execute_remote_command(
    configs: &[Connection],
    connection: &Connection,
    remote_command: &str,
    timeout_ms: u64,
    pty: bool,
    host_key: &crate::known_hosts::HostKeyContext,
) -> AppResult<String> {
    crate::utils::run_with_timeout(
        timeout_ms,
        execute_remote_command_async(configs, connection, remote_command, pty, host_key),
    )
}

// --- SFTP ---

pub async fn open_sftp_session(
    session: &client::Handle<RusshClient>,
    connection: &Connection,
) -> AppResult<SftpSession> {
    let channel = session.channel_open_session().await.map_err(|error| {
        AppError::new(format!(
            "Failed to open SFTP channel on {}: {}",
            connection.name, error
        ))
    })?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to request SFTP subsystem on {}: {}",
                connection.name, error
            ))
        })?;
    SftpSession::new(channel.into_stream())
        .await
        .map_err(|error| {
            AppError::new(format!(
                "Failed to initialize SFTP session on {}: {}",
                connection.name, error
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socks_proxy_supports_host_port_without_scheme() {
        let proxy = parse_socks_proxy("127.0.0.1:1080").unwrap();
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 1080);
    }
}
