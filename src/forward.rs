use crate::config::{Connection, GlobalArgs};
use crate::error::{AppError, AppResult};
use crate::known_hosts::HostKeyContext;
use crate::ssh::connect_russh;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub struct ForwardSpec {
    pub local_port: u16,
    pub target_host: String,
    pub target_port: u16,
}

#[derive(Debug)]
pub struct ForwardArgs {
    pub global: GlobalArgs,
    pub connection_name: String,
    pub forwards: Vec<ForwardSpec>,
}

pub fn parse_forward_spec(spec: &str) -> AppResult<ForwardSpec> {
    let parts: Vec<&str> = spec.split(':').collect();
    let parse_port = |value: &str, label: &str| -> AppResult<u16> {
        value
            .trim()
            .parse::<u16>()
            .map_err(|_| {
                AppError::new(format!(
                    "Invalid -L forward spec '{}': {} must be a valid port",
                    spec, label
                ))
            })
            .and_then(|port| {
                if port == 0 {
                    Err(AppError::new(format!(
                        "Invalid -L forward spec '{}': {} must be greater than 0",
                        spec, label
                    )))
                } else {
                    Ok(port)
                }
            })
    };
    match parts.len() {
        2 => {
            let local_port = parse_port(parts[0], "localPort")?;
            let target_port = parse_port(parts[1], "targetPort")?;
            Ok(ForwardSpec {
                local_port,
                target_host: "localhost".to_string(),
                target_port,
            })
        }
        3 => {
            let local_port = parse_port(parts[0], "localPort")?;
            if parts[1].trim().is_empty() {
                return Err(AppError::new(format!(
                    "Invalid -L forward spec '{}': targetHost cannot be empty",
                    spec
                )));
            }
            let target_port = parse_port(parts[2], "targetPort")?;
            Ok(ForwardSpec {
                local_port,
                target_host: parts[1].trim().to_string(),
                target_port,
            })
        }
        _ => Err(AppError::new(format!(
            "Invalid -L forward spec: {}. Expected <localPort>:[<targetHost>:]<targetPort>",
            spec
        ))),
    }
}

pub fn parse_forward_args(argv: Vec<String>) -> AppResult<ForwardArgs> {
    let mut global = crate::args::parse_global_args(argv)?;
    let mut args = global.args.clone();
    let (help, version) = crate::args::take_help_version(&mut args);
    global.help |= help;
    global.version |= version;
    if global.help || global.version {
        return Ok(ForwardArgs {
            global,
            connection_name: String::new(),
            forwards: Vec::new(),
        });
    }
    let connection_option = crate::args::take_option(&mut args, &["--connection", "-c"])?;
    let mut forwards = Vec::new();
    for spec in crate::args::take_all_options(&mut args, &["--local", "-L"])? {
        forwards.push(parse_forward_spec(&spec)?);
    }
    let positionals = crate::args::take_positionals(&mut args)?;
    let connection_positional = positionals.first().cloned();
    if positionals.len() > 1 {
        return Err(AppError::new(format!(
            "Unexpected extra positional arguments: {}",
            positionals[1..].join(" ")
        )));
    }
    let connection_name = connection_option.or(connection_positional).ok_or_else(|| {
        AppError::new(
            "connectionName is required (pass it as a positional argument or with --connection); \
             see --help for details",
        )
    })?;
    if forwards.is_empty() {
        return Err(AppError::new(
            "At least one -L <localPort>:[<targetHost>:]<targetPort> forward is required. \
             Use --help to view the instructions",
        ));
    }
    Ok(ForwardArgs {
        global,
        connection_name,
        forwards,
    })
}

pub fn run_forward(
    parsed: &ForwardArgs,
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
) -> AppResult<()> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|error| AppError::new(format!("Failed to create tokio runtime: {}", error)))?;
    runtime.block_on(forward_session(parsed, configs, connection, host_key))
}

async fn forward_session(
    parsed: &ForwardArgs,
    configs: &[Connection],
    connection: &Connection,
    host_key: &HostKeyContext,
) -> AppResult<()> {
    let session = Arc::new(connect_russh(configs, connection, host_key).await?);
    let mut listener_tasks = Vec::new();
    for spec in &parsed.forwards {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", spec.local_port)).await {
            Ok(listener) => listener,
            Err(error) => {
                return Err(AppError::new(format!(
                    "Failed to listen on 127.0.0.1:{}: {}",
                    spec.local_port, error
                )));
            }
        };
        eprintln!(
            "Forwarding 127.0.0.1:{} -> {}:{} on {}",
            spec.local_port, spec.target_host, spec.target_port, connection.name
        );
        let session = Arc::clone(&session);
        let target_host = spec.target_host.clone();
        let target_port = spec.target_port;
        listener_tasks.push(tokio::spawn(async move {
            loop {
                let Ok((mut client_stream, peer)) = listener.accept().await else {
                    break;
                };
                let session = Arc::clone(&session);
                let target_host = target_host.clone();
                tokio::spawn(async move {
                    match session
                        .channel_open_direct_tcpip(
                            target_host.clone(),
                            u32::from(target_port),
                            "127.0.0.1",
                            0,
                        )
                        .await
                    {
                        Ok(channel) => {
                            let mut remote_stream = channel.into_stream();
                            if let Err(error) = tokio::io::copy_bidirectional(
                                &mut client_stream,
                                &mut remote_stream,
                            )
                            .await
                            {
                                eprintln!("Forwarded connection from {} failed: {}", peer, error);
                            }
                            let _ = client_stream.shutdown().await;
                        }
                        Err(error) => {
                            eprintln!(
                                "Failed to open channel to {}:{} for {}: {}",
                                target_host, target_port, peer, error
                            );
                        }
                    }
                });
            }
        }));
    }
    eprintln!(
        "Press Ctrl-C to stop forwarding ({} channel(s))",
        parsed.forwards.len()
    );
    let shutdown = tokio::signal::ctrl_c().await;
    if let Err(error) = shutdown {
        return Err(AppError::new(format!(
            "Failed to listen for Ctrl-C: {}",
            error
        )));
    }
    eprintln!("Shutting down forwards");
    for task in listener_tasks {
        task.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_forward_accepts_repeated_local_flags() {
        let parsed = parse_forward_args(vec![
            "-L".into(),
            "15432:localhost:5432".into(),
            "-L".into(),
            "8080:web:80".into(),
            "bastion".into(),
        ])
        .unwrap();
        assert_eq!(parsed.connection_name, "bastion");
        assert_eq!(parsed.forwards.len(), 2);
        assert_eq!(parsed.forwards[0].local_port, 15432);
        assert_eq!(parsed.forwards[1].target_host, "web");
    }

    #[test]
    fn parse_forward_requires_at_least_one_mapping() {
        let error = parse_forward_args(vec!["bastion".into()]).unwrap_err();
        assert!(error.to_string().contains("At least one -L"));
    }
}
