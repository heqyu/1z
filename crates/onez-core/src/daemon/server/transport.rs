//! Loopback JSON-lines transport, client handshake and snapshot subscriptions.

use super::{requests, ServerState};
use crate::daemon::protocol::{Request, ServerMessage, PROTOCOL_VERSION};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

async fn write_message(
    writer: &mut (impl AsyncWriteExt + Unpin),
    message: &ServerMessage,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

async fn handle_connection(stream: TcpStream, state: ServerState) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|err| format!("读取握手失败：{err}"))?;
    if n == 0 {
        return Ok(());
    }
    let hello: crate::daemon::protocol::ClientMessage =
        serde_json::from_str(line.trim_end()).map_err(|err| format!("无效消息：{err}"))?;
    let crate::daemon::protocol::ClientMessage::Hello { token, subscribe } = hello else {
        return Err("首条消息必须是 hello".into());
    };
    if token != state.token {
        let _ = write_message(
            &mut writer,
            &ServerMessage::Error {
                error: "token 无效".into(),
            },
        )
        .await;
        return Ok(());
    }
    write_message(
        &mut writer,
        &ServerMessage::Welcome {
            protocol: PROTOCOL_VERSION,
        },
    )
    .await
    .map_err(|err| format!("写入握手响应失败：{err}"))?;

    if subscribe {
        let (snapshot, mut rx) = state.hub.subscribe();
        write_message(&mut writer, &ServerMessage::Snapshot { snapshot })
            .await
            .map_err(|err| format!("写入运行快照失败：{err}"))?;
        loop {
            tokio::select! {
                received = rx.recv() => {
                    match received {
                        Ok(event) => {
                            if write_message(&mut writer, &ServerMessage::Event { event }).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let (snapshot, new_rx) = state.hub.subscribe();
                            rx = new_rx;
                            if write_message(&mut writer, &ServerMessage::Snapshot { snapshot }).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                peer = reader.read_u8() => {
                    // Subscription connections send nothing after hello; EOF or data ends it.
                    match peer {
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }
    } else {
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|err| format!("读取请求失败：{err}"))?;
            if n == 0 {
                break;
            }
            let message: crate::daemon::protocol::ClientMessage =
                match serde_json::from_str(line.trim_end()) {
                    Ok(message) => message,
                    Err(err) => {
                        let _ = write_message(
                            &mut writer,
                            &ServerMessage::Error {
                                error: format!("无效消息：{err}"),
                            },
                        )
                        .await;
                        continue;
                    }
                };
            let crate::daemon::protocol::ClientMessage::Request { id, request } = message else {
                let _ = write_message(
                    &mut writer,
                    &ServerMessage::Error {
                        error: "命令连接不支持 hello".into(),
                    },
                )
                .await;
                continue;
            };
            let shutdown = matches!(request, Request::Shutdown);
            let result = requests::dispatch(&state, request);
            write_message(&mut writer, &ServerMessage::Response { id, result })
                .await
                .map_err(|err| format!("写入响应失败：{err}"))?;
            if shutdown {
                let _ = state.shutdown.send(true);
                break;
            }
        }
    }
    Ok(())
}

pub(super) async fn serve_listener(
    listener: std::net::TcpListener,
    state: ServerState,
    mut shutdown: watch::Receiver<bool>,
) {
    let listener = match TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(_) => return,
    };
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, state).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
            }
        }
    }
}
