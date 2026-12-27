//! HTTP/WebSocket ingress, room registry and abuse limits.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use game_common::{
    clamp_link_simulation, ClientMessage, ServerMessage, MAX_WS_MESSAGE_BYTES,
};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::config::Config;
use crate::metrics::Metrics;
use crate::room::{room_channel, run_room, Room, RoomCommand, RoomHandle};
use crate::transport::WsClientTransport;

const MAX_MESSAGES_PER_SEC: u32 = 200;
const MAX_SHOTS_PER_SEC: u32 = 20;
const OUTBOUND_QUEUE_CAPACITY: usize = 512;
const ROOM_ID_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

pub struct AppState {
    pub config: Arc<Config>,
    pub metrics: Arc<Metrics>,
    rooms: Mutex<HashMap<String, Arc<RoomHandle>>>,
    conns_per_ip: Mutex<HashMap<IpAddr, usize>>,
    next_conn_id: AtomicU64,
}

impl AppState {
    pub fn new(config: Arc<Config>, metrics: Arc<Metrics>) -> Arc<Self> {
        Arc::new(Self {
            config,
            metrics,
            rooms: Mutex::new(HashMap::new()),
            conns_per_ip: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
        })
    }

    fn try_acquire_ip(&self, ip: IpAddr) -> bool {
        let mut conns = self.conns_per_ip.lock().expect("ip map poisoned");
        let count = conns.entry(ip).or_insert(0);
        if *count >= self.config.max_conns_per_ip {
            return false;
        }
        *count += 1;
        true
    }

    fn release_ip(&self, ip: IpAddr) {
        let mut conns = self.conns_per_ip.lock().expect("ip map poisoned");
        if let Some(count) = conns.get_mut(&ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                conns.remove(&ip);
            }
        }
    }

    fn get_or_create_room(self: &Arc<Self>, requested: Option<&str>) -> Result<Arc<RoomHandle>, String> {
        let mut rooms = self.rooms.lock().expect("room map poisoned");
        let room_id = match requested {
            Some(id) => {
                if let Some(handle) = rooms.get(id) {
                    return Ok(handle.clone());
                }
                if rooms.len() >= self.config.max_rooms {
                    return Err("server at room capacity".to_owned());
                }
                id.to_owned()
            }
            None => {
                if rooms.len() >= self.config.max_rooms {
                    return Err("server at room capacity".to_owned());
                }
                loop {
                    let candidate = generate_room_id();
                    if !rooms.contains_key(&candidate) {
                        break candidate;
                    }
                }
            }
        };

        let (tx, rx) = room_channel();
        let handle = Arc::new(RoomHandle {
            id: room_id.clone(),
            tx,
            client_count: AtomicUsize::new(0),
        });
        rooms.insert(room_id.clone(), handle.clone());
        self.metrics.active_rooms.inc();
        drop(rooms);

        let room = Room::new(room_id.clone(), self.config.clone(), self.metrics.clone());
        tracing::info!(room = %room_id, "created room");
        tokio::spawn(run_room(room, rx, handle.clone(), self.clone()));
        Ok(handle)
    }

    pub fn remove_room(&self, id: &str) {
        let mut rooms = self.rooms.lock().expect("room map poisoned");
        if rooms.remove(id).is_some() {
            self.metrics.active_rooms.dec();
            tracing::info!(room = %id, "destroyed empty room");
        }
    }

    #[cfg(test)]
    fn active_room_count(&self) -> usize {
        self.rooms.lock().unwrap().len()
    }
}

fn generate_room_id() -> String {
    let mut id = String::with_capacity(12);
    for _ in 0..12 {
        let index = fastrand::usize(..ROOM_ID_CHARS.len());
        id.push(ROOM_ID_CHARS[index] as char);
    }
    id
}

pub fn validate_room_id(id: &str) -> bool {
    (4..=24).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn origin_is_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(origin) = headers
        .get("origin")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let normalized = origin.trim_end_matches('/');
    allowed
        .iter()
        .any(|allowed_origin| allowed_origin == "*" || allowed_origin == normalized)
}

fn resolve_client_ip(headers: &HeaderMap, peer: SocketAddr, trust_cf_header: bool) -> IpAddr {
    if trust_cf_header {
        if let Some(ip) = headers
            .get("cf-connecting-ip")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .and_then(|value| value.parse::<IpAddr>().ok())
        {
            return ip;
        }
    }
    peer.ip()
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/ws", get(ws_handler))
        .with_state(state)
}

pub fn build_metrics_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn metrics_handler(State(state): State<Arc<AppState>>) -> Response {
    match state.metrics.render() {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            body,
        )
            .into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !origin_is_allowed(&headers, &state.config.allowed_origins) {
        state.metrics.record_ws_rejection("origin");
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }

    let requested_room = match query.get("room") {
        Some(room_id) => {
            if !validate_room_id(room_id) {
                state.metrics.record_ws_rejection("bad_frame");
                return (StatusCode::BAD_REQUEST, "invalid room id").into_response();
            }
            Some(room_id.clone())
        }
        None => None,
    };

    let client_ip = resolve_client_ip(&headers, peer, state.config.trust_cf_ip_header);

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state, client_ip, requested_room))
}

struct IpGuard {
    state: Arc<AppState>,
    ip: IpAddr,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        self.state.release_ip(self.ip);
    }
}

async fn send_close(sender: &mut futures_util::stream::SplitSink<WebSocket, Message>, reason: &str) {
    let _ = sender
        .send(Message::Close(Some(CloseFrame {
            code: 4001,
            reason: reason.to_owned().into(),
        })))
        .await;
}

async fn handle_socket(
    socket: WebSocket,
    state: Arc<AppState>,
    client_ip: IpAddr,
    requested_room: Option<String>,
) {
    let (mut sender, mut receiver) = socket.split();

    if !state.try_acquire_ip(client_ip) {
        state.metrics.record_ws_rejection("cap_ip");
        send_close(&mut sender, "too many connections from this IP").await;
        return;
    }
    let _ip_guard = IpGuard {
        state: state.clone(),
        ip: client_ip,
    };

    let room = match state.get_or_create_room(requested_room.as_deref()) {
        Ok(room) => room,
        Err(reason) => {
            state.metrics.record_ws_rejection("cap_rooms");
            send_close(&mut sender, &reason).await;
            return;
        }
    };

    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(OUTBOUND_QUEUE_CAPACITY);
    let transport = Arc::new(WsClientTransport::new(
        out_tx.clone(),
        state.metrics.clone(),
    ));
    let client_id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);

    let player_id = match room.join(client_id, transport.clone()).await {
        Ok(player_id) => player_id,
        Err(reason) => {
            state.metrics.record_ws_rejection("cap_rooms");
            send_close(&mut sender, &reason).await;
            return;
        }
    };

    tracing::info!(
        room = %room.id,
        client_id,
        player_id,
        %client_ip,
        "websocket client connected"
    );

    let idle_timeout = Duration::from_secs(state.config.idle_room_timeout_secs);
    let mut last_input = Instant::now();
    let mut idle_interval = tokio::time::interval(Duration::from_secs(1));
    idle_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut window_start = Instant::now();
    let mut message_count = 0u32;
    let mut shot_count = 0u32;
    let mut close_reason: Option<String> = None;

    loop {
        tokio::select! {
            outbound = out_rx.recv() => {
                match outbound {
                    Some(payload) => {
                        if sender.send(Message::Binary(payload)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            incoming = receiver.next() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let message = match incoming {
                    Ok(message) => message,
                    Err(err) => {
                        tracing::debug!(room = %room.id, client_id, "websocket error: {err}");
                        state.metrics.record_ws_rejection("bad_frame");
                        break;
                    }
                };

                match message {
                    Message::Binary(bytes) => {
                        if bytes.len() > MAX_WS_MESSAGE_BYTES {
                            state.metrics.record_ws_rejection("bad_frame");
                            close_reason = Some("frame too large".to_owned());
                            break;
                        }

                        let now = Instant::now();
                        if now.duration_since(window_start) >= Duration::from_secs(1) {
                            window_start = now;
                            message_count = 0;
                            shot_count = 0;
                        }
                        message_count += 1;
                        if message_count > MAX_MESSAGES_PER_SEC {
                            state.metrics.record_ws_rejection("rate_limit");
                            close_reason = Some("message rate limit exceeded".to_owned());
                            break;
                        }

                        let parsed: ClientMessage = match bincode::deserialize(&bytes) {
                            Ok(message) => message,
                            Err(_) => {
                                state.metrics.record_ws_rejection("bad_frame");
                                close_reason = Some("bad frame".to_owned());
                                break;
                            }
                        };

                        match &parsed {
                            ClientMessage::Input(packet) => {
                                if !packet.movement.is_finite() || !packet.aim_angle.is_finite() {
                                    state.metrics.record_ws_rejection("bad_frame");
                                    close_reason = Some("invalid input".to_owned());
                                    break;
                                }
                                if packet.fire {
                                    shot_count += 1;
                                    if shot_count > MAX_SHOTS_PER_SEC {
                                        state.metrics.record_ws_rejection("rate_limit");
                                        close_reason = Some("shot rate limit exceeded".to_owned());
                                        break;
                                    }
                                }
                                last_input = Instant::now();
                                transport.feed_inbound(bytes, parsed.reliability());
                            }
                            ClientMessage::SetLinkSimulation {
                                rtt_ms,
                                loss_pct,
                                lag_comp_enabled,
                            } => {
                                let (rtt_ms, loss_pct) =
                                    clamp_link_simulation(*rtt_ms, *loss_pct);
                                transport.configure_link(rtt_ms, loss_pct, *lag_comp_enabled);
                            }
                            ClientMessage::Ping { nonce } => {
                                let pong = ServerMessage::Pong {
                                    nonce: *nonce,
                                    server_time_ms: unix_time_ms(),
                                };
                                if let Ok(encoded) = bincode::serialize(&pong) {
                                    let _ = out_tx.try_send(Bytes::from(encoded));
                                }
                            }
                        }
                    }
                    Message::Text(_) => {
                        state.metrics.record_ws_rejection("bad_frame");
                        close_reason = Some("binary frames only".to_owned());
                        break;
                    }
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {}
                }
            }
            _ = idle_interval.tick() => {
                if last_input.elapsed() >= idle_timeout {
                    close_reason = Some("idle timeout".to_owned());
                    break;
                }
            }
        }
    }

    if let Some(reason) = close_reason {
        tracing::info!(room = %room.id, client_id, reason = %reason, "closing websocket");
        send_close(&mut sender, &reason).await;
    }

    let _ = room
        .leave_tx()
        .send(RoomCommand::Leave { client_id })
        .await;
    tracing::info!(room = %room.id, client_id, "websocket client disconnected");
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use game_common::PROTOCOL_VERSION;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as ClientWsMessage;

    const TEST_ORIGIN: &str = "http://test.local";

    fn test_config() -> Config {
        Config {
            allowed_origins: vec![TEST_ORIGIN.to_owned()],
            ..Config::default()
        }
    }

    async fn spawn_server(config: Config) -> (SocketAddr, Arc<AppState>, tokio::task::JoinHandle<()>) {
        let metrics = Arc::new(Metrics::new().unwrap());
        let state = AppState::new(Arc::new(config), metrics);
        let router = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        (addr, state, handle)
    }

    fn ws_request(addr: SocketAddr, path: &str, origin: Option<&str>) -> tokio_tungstenite::tungstenite::handshake::client::Request {
        let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
        }
        request
    }

    async fn http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[test]
    fn room_id_validation_matches_spec() {
        assert!(validate_room_id("abcd"));
        assert!(validate_room_id("room_01-A"));
        assert!(validate_room_id(&"a".repeat(24)));
        assert!(!validate_room_id("abc"));
        assert!(!validate_room_id(&"a".repeat(25)));
        assert!(!validate_room_id("bad room"));
        assert!(!validate_room_id("bad/room"));
    }

    #[test]
    fn origin_and_ip_resolution_helpers() {
        let allowed = vec!["https://game.expergis.com".to_owned()];
        let mut headers = HeaderMap::new();
        assert!(!origin_is_allowed(&headers, &allowed));
        headers.insert("origin", "https://game.expergis.com/".parse().unwrap());
        assert!(origin_is_allowed(&headers, &allowed));
        headers.insert("origin", "https://evil.example".parse().unwrap());
        assert!(!origin_is_allowed(&headers, &allowed));

        let peer: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(
            resolve_client_ip(&headers, peer, true),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
        headers.insert("cf-connecting-ip", "203.0.113.9".parse().unwrap());
        assert_eq!(
            resolve_client_ip(&headers, peer, true),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            resolve_client_ip(&headers, peer, false),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn healthz_and_metrics_endpoints_respond() {
        let (addr, state, server) = spawn_server(test_config()).await;
        let health = http_get(addr, "/healthz").await;
        assert!(health.starts_with("HTTP/1.1 200"));
        assert!(health.ends_with("ok"));

        let metrics_router = build_metrics_router(state);
        let metrics_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_addr = metrics_listener.local_addr().unwrap();
        let metrics_task = tokio::spawn(async move {
            let _ = axum::serve(metrics_listener, metrics_router).await;
        });
        // No ConnectInfo required for the metrics route.
        let body = http_get(metrics_addr, "/metrics").await;
        assert!(body.starts_with("HTTP/1.1 200"));
        assert!(body.contains("game_active_rooms"));

        metrics_task.abort();
        server.abort();
    }

    #[tokio::test]
    async fn websocket_accepts_allowed_origin_and_streams_welcome_snapshot() {
        let (addr, state, server) = spawn_server(test_config()).await;
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
            .await
            .unwrap();

        let mut saw_welcome = false;
        let mut saw_snapshot = false;
        for _ in 0..10 {
            let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let ClientWsMessage::Binary(bytes) = msg else {
                continue;
            };
            let message: ServerMessage = bincode::deserialize(&bytes).unwrap();
            match message {
                ServerMessage::Welcome {
                    player_id,
                    room_id,
                    tick_rate_hz,
                    max_rewind_ms,
                    protocol_version,
                } => {
                    assert_eq!(player_id, 1);
                    assert!(validate_room_id(&room_id));
                    assert_eq!(tick_rate_hz, 128);
                    assert_eq!(max_rewind_ms, 250);
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    saw_welcome = true;
                }
                ServerMessage::Snapshot(snapshot) => {
                    assert!(!snapshot.entities.is_empty());
                    assert_eq!(snapshot.assigned_id, 1);
                    saw_snapshot = true;
                }
                _ => {}
            }
            if saw_welcome && saw_snapshot {
                break;
            }
        }
        assert!(saw_welcome && saw_snapshot);

        // Ping/pong reliable roundtrip.
        let ping = bincode::serialize(&ClientMessage::Ping { nonce: 99 }).unwrap();
        ws.send(ClientWsMessage::Binary(ping.into())).await.unwrap();
        let mut saw_pong = false;
        for _ in 0..20 {
            let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientWsMessage::Binary(bytes) = msg {
                if let ServerMessage::Pong { nonce, .. } = bincode::deserialize(&bytes).unwrap() {
                    assert_eq!(nonce, 99);
                    saw_pong = true;
                    break;
                }
            }
        }
        assert!(saw_pong);

        let _ = ws.close(None).await;
        server.abort();
        assert!(state.active_room_count() <= 1);
    }

    #[tokio::test]
    async fn websocket_rejects_bad_origin_and_records_metric() {
        let (addr, state, server) = spawn_server(test_config()).await;
        let result = tokio_tungstenite::connect_async(ws_request(
            addr,
            "/ws",
            Some("https://evil.example"),
        ))
        .await;
        assert!(result.is_err());
        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"origin\"} 1"));
        server.abort();
    }

    #[tokio::test]
    async fn websocket_enforces_per_ip_connection_cap_with_close_reason() {
        let config = Config {
            max_conns_per_ip: 1,
            ..test_config()
        };
        let (addr, state, server) = spawn_server(config).await;
        let (mut ws1, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        // Wait until the first connection has been fully accepted.
        let _ = tokio::time::timeout(Duration::from_secs(1), ws1.next())
            .await
            .unwrap();

        let (mut ws2, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        let mut close_reason = None;
        for _ in 0..5 {
            let msg = tokio::time::timeout(Duration::from_secs(1), ws2.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match msg {
                ClientWsMessage::Close(frame) => {
                    close_reason = frame.map(|frame| frame.reason.to_string());
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(close_reason.as_deref(), Some("too many connections from this IP"));
        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"cap_ip\"} 1"));
        let _ = ws1.close(None).await;
        server.abort();
    }

    #[tokio::test]
    async fn websocket_rejects_oversized_or_text_frames() {
        let (addr, state, server) = spawn_server(test_config()).await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        // Drain welcome.
        let _ = tokio::time::timeout(Duration::from_secs(1), ws.next())
            .await
            .unwrap();
        ws.send(ClientWsMessage::Text("not binary".to_owned().into()))
            .await
            .unwrap();
        let mut closed = false;
        for _ in 0..10 {
            let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientWsMessage::Close(frame) = msg {
                assert_eq!(frame.unwrap().reason.to_string(), "binary frames only");
                closed = true;
                break;
            }
        }
        assert!(closed);
        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"bad_frame\"}"));
        server.abort();
    }

    async fn read_close_reason(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        max_wait: Duration,
    ) -> Option<String> {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let msg = tokio::time::timeout(remaining, ws.next()).await.ok()??;
            match msg {
                Ok(ClientWsMessage::Close(frame)) => {
                    return Some(
                        frame
                            .map(|frame| frame.reason.to_string())
                            .unwrap_or_default(),
                    );
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    #[tokio::test]
    async fn websocket_rejects_room_capacity_and_full_room_with_clear_reasons() {
        let config = Config {
            max_rooms: 1,
            max_clients_per_room: 1,
            ..test_config()
        };
        let (addr, state, server) = spawn_server(config).await;

        let (mut ws1, _) = tokio_tungstenite::connect_async(ws_request(
            addr,
            "/ws?room=alpha_room",
            Some(TEST_ORIGIN),
        ))
        .await
        .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), ws1.next())
            .await
            .unwrap();

        let (mut ws_other, _) = tokio_tungstenite::connect_async(ws_request(
            addr,
            "/ws?room=beta_room",
            Some(TEST_ORIGIN),
        ))
        .await
        .unwrap();
        let reason = read_close_reason(&mut ws_other, Duration::from_secs(1)).await;
        assert_eq!(reason.as_deref(), Some("server at room capacity"));

        let (mut ws_full, _) = tokio_tungstenite::connect_async(ws_request(
            addr,
            "/ws?room=alpha_room",
            Some(TEST_ORIGIN),
        ))
        .await
        .unwrap();
        let reason = read_close_reason(&mut ws_full, Duration::from_secs(1)).await;
        assert_eq!(reason.as_deref(), Some("room full"));

        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"cap_rooms\"} 2"));
        let _ = ws1.close(None).await;
        server.abort();
    }

    #[tokio::test]
    async fn websocket_rate_limits_message_flood_and_shot_flood() {
        // Message-rate flood.
        let (addr, state, server) = spawn_server(test_config()).await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        for nonce in 0..210u32 {
            let ping = bincode::serialize(&ClientMessage::Ping { nonce }).unwrap();
            if ws.send(ClientWsMessage::Binary(ping.into())).await.is_err() {
                break;
            }
        }
        let reason = read_close_reason(&mut ws, Duration::from_secs(2)).await;
        assert_eq!(reason.as_deref(), Some("message rate limit exceeded"));
        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"rate_limit\"} 1"));
        server.abort();

        // Shot-rate flood (25 shots in under one second; limit is 20/s).
        let (addr, state, server) = spawn_server(test_config()).await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        for sequence in 1..=25u32 {
            let message = ClientMessage::Input(game_common::InputPacket {
                sequence,
                timestamp_ms: 1_000,
                render_time_ms: 900,
                movement: glam::Vec2::ZERO,
                fire: true,
                aim_angle: 0.0,
            });
            let bytes = bincode::serialize(&message).unwrap();
            if ws.send(ClientWsMessage::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
        let reason = read_close_reason(&mut ws, Duration::from_secs(2)).await;
        assert_eq!(reason.as_deref(), Some("shot rate limit exceeded"));
        let rendered = state.metrics.render().unwrap();
        assert!(rendered.contains("game_ws_rejections_total{reason=\"rate_limit\"} 1"));
        server.abort();
    }

    #[tokio::test]
    async fn websocket_closes_idle_client_with_idle_reason() {
        let config = Config {
            idle_room_timeout_secs: 1,
            ..test_config()
        };
        let (addr, _state, server) = spawn_server(config).await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_request(addr, "/ws", Some(TEST_ORIGIN)))
                .await
                .unwrap();
        let reason = read_close_reason(&mut ws, Duration::from_secs(3)).await;
        assert_eq!(reason.as_deref(), Some("idle timeout"));
        server.abort();
    }
}
