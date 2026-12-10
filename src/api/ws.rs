//! The `/api/ws` WebSocket.

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use super::{Services, song_payload};
use crate::offline::Offline;
use crate::output::browser::{DeviceCommand, DeviceHub, DeviceReport, Hello, Loaded, SessionGuard};
use crate::output::{OutputView, valid_device_id};
use crate::player::PlayerState;
use crate::playlists::PlaylistSummary;
use crate::song::Song;

pub(super) async fn ws(State(app): State<Services>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| ws_session(socket, app))
}

/// `{"type": "youtube", "broken": {"error", "since"} | null}`.
fn youtube_message(broken: &Option<crate::health::Broken>) -> Message {
    let value = json!({ "type": "youtube", "broken": broken });
    Message::Text(value.to_string().into())
}

/// `{"type": "playlists", "playlists": [...]}`.
fn playlists_message(playlists: &[PlaylistSummary]) -> Message {
    let value = json!({ "type": "playlists", "playlists": playlists });
    Message::Text(value.to_string().into())
}

/// `{"type": "output", ...OutputView}`.
fn output_message(view: &OutputView) -> Message {
    let mut value = serde_json::to_value(view).expect("output view serializes");
    if let Value::Object(map) = &mut value {
        map.insert("type".into(), "output".into());
    }
    Message::Text(value.to_string().into())
}

/// `{"type": "favorites", "songs": [...]}`.
fn favorites_message(songs: &[Song], offline: &Offline) -> Message {
    let value = json!({ "type": "favorites", "songs": song_payload(offline, songs) });
    Message::Text(value.to_string().into())
}

/// `{"type": "state", ...StateView}`, computed at send time.
fn state_message(state: &PlayerState, offline: &Offline, initial: bool) -> Message {
    let mut value = song_payload(offline, state.view(Instant::now()));
    value["type"] = "state".into();
    if initial {
        value["localVideoIds"] = json!(offline.local_video_ids());
        value["build"] = json!(crate::build_info::info());
    }
    Message::Text(value.to_string().into())
}

/// What a browser tab sends over the WebSocket.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientMessage {
    #[serde(rename = "hello", rename_all = "camelCase")]
    Hello {
        device_id: String,
        #[serde(default)]
        name: String,
        loaded: Option<LoadedWire>,
    },
    #[serde(rename = "device.position", rename_all = "camelCase")]
    Position { generation: u64, position_ms: u64 },
    #[serde(rename = "device.failed")]
    Failed { generation: u64, reason: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedWire {
    generation: Option<u64>,
    position_ms: u64,
    playing: bool,
}

/// A tab that said hello: its id, the session guard, and its commands.
struct Connected {
    id: String,
    _guard: SessionGuard,
    commands: tokio::sync::mpsc::UnboundedReceiver<DeviceCommand>,
}

/// The next command for the tab; never ready while there is no tab.
async fn next_command(device: &mut Option<Connected>) -> Option<DeviceCommand> {
    match device {
        Some(c) => c.commands.recv().await,
        None => std::future::pending().await,
    }
}

/// Acts on a text message from the client; anything unknown is ignored.
fn client_message(text: &str, devices: &DeviceHub, device: &mut Option<Connected>) {
    let Ok(msg) = serde_json::from_str::<ClientMessage>(text) else {
        return;
    };
    match msg {
        ClientMessage::Hello {
            device_id,
            name,
            loaded,
        } => {
            if !valid_device_id(&device_id) {
                return;
            }
            let (guard, commands) = devices.connect(Hello {
                device_id: device_id.clone(),
                name,
                loaded: loaded.map(|l| Loaded {
                    generation: l.generation,
                    position_ms: l.position_ms,
                    playing: l.playing,
                }),
            });
            // A second hello replaces the first session (the old guard drops here).
            *device = Some(Connected {
                id: device_id,
                _guard: guard,
                commands,
            });
        }
        ClientMessage::Position {
            generation,
            position_ms,
        } => {
            if let Some(c) = device {
                devices.report(
                    &c.id,
                    DeviceReport::Position {
                        generation,
                        position_ms,
                    },
                );
            }
        }
        ClientMessage::Failed { generation, reason } => {
            if let Some(c) = device {
                devices.report(&c.id, DeviceReport::Failed { generation, reason });
            }
        }
    }
}

async fn ws_session(mut socket: WebSocket, app: Services) {
    let Services {
        player,
        favorites,
        playlists,
        outputs,
        devices,
        offline,
        health,
        shutdown,
        ..
    } = app;
    let _running = crate::shutdown::running("WebSocket");
    // Closed when the server stops, so the tab reconnects to the next one.
    let mut stopping = shutdown.subscribe();
    let mut device: Option<Connected> = None;
    let mut youtube = health.subscribe_broken();
    let mut states = player.subscribe();
    let mut favs = favorites.subscribe();
    let mut lists = playlists.subscribe();
    let mut output_changes = outputs.subscribe();
    let mut local_changes = offline.subscribe_local();
    let mut notices = player.notices();
    let first = state_message(&states.borrow_and_update().clone(), &offline, true);
    if socket.send(first).await.is_err() {
        return;
    }
    let first_favorites = favorites_message(&favs.borrow_and_update(), &offline);
    if socket.send(first_favorites).await.is_err() {
        return;
    }
    let first_playlists = playlists_message(&lists.borrow_and_update());
    if socket.send(first_playlists).await.is_err() {
        return;
    }
    let first_output = output_message(&output_changes.borrow_and_update());
    if socket.send(first_output).await.is_err() {
        return;
    }
    // Only while broken: a tab starts out assuming YouTube works.
    let broken = youtube.borrow_and_update().clone();
    if broken.is_some() && socket.send(youtube_message(&broken)).await.is_err() {
        return;
    }
    loop {
        let msg = tokio::select! {
            () = async { let _ = stopping.wait_for(|stop| *stop).await; } => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
            changed = states.changed() => {
                if changed.is_err() {
                    break;
                }
                let state = states.borrow_and_update().clone();
                state_message(&state, &offline, false)
            }
            changed = favs.changed() => {
                if changed.is_err() {
                    break;
                }
                favorites_message(&favs.borrow_and_update(), &offline)
            }
            changed = lists.changed() => {
                if changed.is_err() {
                    break;
                }
                playlists_message(&lists.borrow_and_update())
            }
            changed = output_changes.changed() => {
                if changed.is_err() {
                    break;
                }
                output_message(&output_changes.borrow_and_update())
            }
            changed = youtube.changed() => {
                if changed.is_err() {
                    break;
                }
                youtube_message(&youtube.borrow_and_update().clone())
            }
            changed = local_changes.changed() => {
                if changed.is_err() {
                    break;
                }
                let value = json!({ "type": "offline", "localVideoIds": offline.local_video_ids() });
                Message::Text(value.to_string().into())
            }
            notice = notices.recv() => match notice {
                Ok(n) => Message::Text(serde_json::to_string(&n).expect("notice serializes").into()),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            command = next_command(&mut device) => match command {
                Some(c) => Message::Text(serde_json::to_string(&c).expect("command serializes").into()),
                None => {
                    device = None;
                    continue;
                }
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(Message::Text(text))) => {
                    client_message(&text, &devices, &mut device);
                    continue;
                }
                Some(Ok(_)) => continue, // ignore pings and binary
            },
        };
        if socket.send(msg).await.is_err() {
            break;
        }
    }
}
