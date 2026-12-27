//! Browser/native WebSocket transport for the WASM-first client.
//!
//! On WASM the client boots through miniquad's `mq_js_bundle.js` rather than
//! wasm-bindgen, so browser APIs are reached through a tiny JS plugin
//! (`web/netcode_js_plugin.js`) registered on miniquad's `env` import object.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc as std_mpsc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

#[cfg(target_arch = "wasm32")]
use std::cell::{Cell, RefCell};
#[cfg(target_arch = "wasm32")]
use std::collections::VecDeque;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static WASM_INCOMING: RefCell<VecDeque<Vec<u8>>> = RefCell::new(VecDeque::new());
    static WASM_CLOSE: RefCell<Option<String>> = RefCell::new(None);
    static WASM_CLOSED: Cell<bool> = const { Cell::new(false) };
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
extern "C" {
    fn net_ws_connect(url_ptr: *const u8, url_len: usize) -> i32;
    fn net_ws_send(ptr: *const u8, len: usize) -> i32;
    fn net_ws_state() -> i32;
    fn net_location_href(ptr: *mut u8, cap: usize) -> i32;
    fn net_copy_clipboard(ptr: *const u8, len: usize) -> i32;
    fn net_open_url(ptr: *const u8, len: usize);
}

/// Version check used by `init_plugins` in `mq_js_bundle.js`.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn netcode_net_crate_version() -> u32 {
    1
}

/// Called from `web/netcode_js_plugin.js` for each binary WS frame.
///
/// The JS side allocates the buffer through miniquad's `allocate_vec_u8`, so
/// taking ownership with `Vec::from_raw_parts(ptr, len, len)` frees it cleanly.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn net_on_ws_message(ptr: *mut u8, len: usize) {
    let bytes = if len == 0 {
        Vec::new()
    } else {
        unsafe { Vec::from_raw_parts(ptr, len, len) }
    };
    WASM_INCOMING.with(|queue| queue.borrow_mut().push_back(bytes));
}

/// Called from `web/netcode_js_plugin.js` when the socket closes or errors.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
pub extern "C" fn net_on_ws_close(ptr: *mut u8, len: usize) {
    let bytes = if len == 0 {
        Vec::new()
    } else {
        unsafe { Vec::from_raw_parts(ptr, len, len) }
    };
    let reason = String::from_utf8_lossy(&bytes).into_owned();
    let reason = if reason.is_empty() {
        "connection closed".to_owned()
    } else {
        reason
    };
    WASM_CLOSED.with(|closed| closed.set(true));
    WASM_CLOSE.with(|slot| *slot.borrow_mut() = Some(reason));
}

pub enum NetEvent {
    Message(Vec<u8>),
    Closed(String),
}

pub struct ClientNet {
    closed_reported: bool,

    #[cfg(not(target_arch = "wasm32"))]
    outgoing: tokio::sync::mpsc::Sender<Vec<u8>>,
    #[cfg(not(target_arch = "wasm32"))]
    incoming: std_mpsc::Receiver<NetEvent>,
    #[cfg(not(target_arch = "wasm32"))]
    closed: Arc<AtomicBool>,
    #[cfg(not(target_arch = "wasm32"))]
    close_reason: Arc<std::sync::Mutex<String>>,
}

fn with_room(base_url: &str, room: Option<&str>) -> String {
    match room {
        Some(room_id) if !room_id.is_empty() => {
            let separator = if base_url.contains('?') { '&' } else { '?' };
            format!("{base_url}{separator}room={room_id}")
        }
        _ => base_url.to_owned(),
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn authority_hostname(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            // Include both brackets: "[::1]".
            return &authority[..end + 2];
        }
    }
    authority.split(':').next().unwrap_or(authority)
}

#[cfg(any(target_arch = "wasm32", test))]
fn ws_base_from_href(href: &str) -> String {
    let (scheme, rest) = href.split_once("://").unwrap_or(("http", href));
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|authority| !authority.is_empty())
        .unwrap_or("localhost");
    let ws_scheme = if scheme.eq_ignore_ascii_case("https") {
        "wss"
    } else {
        "ws"
    };
    let hostname = authority_hostname(authority);
    let bare_host = hostname.trim_matches(['[', ']']);
    let host_authority = if matches!(bare_host, "localhost" | "127.0.0.1" | "::1") {
        if hostname.starts_with('[') || bare_host.contains(':') {
            format!("[{bare_host}]:8128")
        } else {
            format!("{bare_host}:8128")
        }
    } else {
        authority.to_owned()
    };
    format!("{ws_scheme}://{host_authority}/ws")
}

#[cfg(any(target_arch = "wasm32", test))]
fn room_from_href(href: &str) -> Option<String> {
    let query = href.split_once('?')?.1.split('#').next().unwrap_or("");
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("room=") {
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

impl ClientNet {
    pub fn connect(room: Option<&str>) -> Result<Self, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let url = wasm_ws_url(room);
            WASM_INCOMING.with(|queue| queue.borrow_mut().clear());
            WASM_CLOSE.with(|slot| *slot.borrow_mut() = None);
            WASM_CLOSED.with(|closed| closed.set(false));
            let status = unsafe { net_ws_connect(url.as_ptr(), url.len()) };
            if status != 0 {
                return Err(format!("invalid websocket URL: {url}"));
            }
            Ok(Self {
                closed_reported: false,
            })
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;

            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            use tokio_tungstenite::tungstenite::http::HeaderValue;

            let base_url = std::env::var("NETCODE_WS_URL")
                .unwrap_or_else(|_| "ws://127.0.0.1:8128/ws".to_owned());
            let url = with_room(&base_url, room);
            let origin = std::env::var("NETCODE_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:8080".to_owned());
            let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(256);
            let (in_tx, in_rx) = std_mpsc::channel::<NetEvent>();
            let (ready_tx, ready_rx) = std_mpsc::channel::<Result<(), String>>();
            let closed = Arc::new(AtomicBool::new(false));
            let close_reason = Arc::new(std::sync::Mutex::new(String::new()));
            let thread_closed = closed.clone();
            let thread_reason = close_reason.clone();

            std::thread::spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let mut request = match url.as_str().into_client_request() {
                        Ok(request) => request,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.to_string()));
                            let _ = in_tx.send(NetEvent::Closed(err.to_string()));
                            return;
                        }
                    };
                    if let Ok(value) = HeaderValue::from_str(&origin) {
                        request.headers_mut().insert("origin", value);
                    }
                    let (mut ws, _) = match tokio_tungstenite::connect_async(request).await {
                        Ok(ws) => ws,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.to_string()));
                            let _ = in_tx.send(NetEvent::Closed(err.to_string()));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(()));
                    loop {
                        tokio::select! {
                            outbound = out_rx.recv() => {
                                match outbound {
                                    Some(bytes) => {
                                        if let Err(err) = ws.send(Message::Binary(bytes.into())).await {
                                            let _ = in_tx.send(NetEvent::Closed(err.to_string()));
                                            break;
                                        }
                                    }
                                    None => break,
                                }
                            }
                            incoming = ws.next() => {
                                match incoming {
                                    Some(Ok(Message::Binary(bytes))) => {
                                        let _ = in_tx.send(NetEvent::Message(bytes.to_vec()));
                                    }
                                    Some(Ok(Message::Close(frame))) => {
                                        let reason = frame
                                            .map(|frame| frame.reason.to_string())
                                            .filter(|reason| !reason.is_empty())
                                            .unwrap_or_else(|| "connection closed".to_owned());
                                        let _ = in_tx.send(NetEvent::Closed(reason));
                                        break;
                                    }
                                    Some(Ok(_)) => {}
                                    Some(Err(err)) => {
                                        let _ = in_tx.send(NetEvent::Closed(err.to_string()));
                                        break;
                                    }
                                    None => {
                                        let _ = in_tx.send(NetEvent::Closed("connection closed".to_owned()));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
                thread_closed.store(true, Ordering::Relaxed);
                let _ = thread_reason;
            });

            match ready_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err("timed out connecting to websocket server".to_owned()),
            }

            Ok(Self {
                closed_reported: false,
                outgoing: out_tx,
                incoming: in_rx,
                closed,
                close_reason,
            })
        }
    }

    #[allow(dead_code)]
    pub fn is_open(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            !WASM_CLOSED.with(|closed| closed.get()) && unsafe { net_ws_state() == 1 }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            !self.closed.load(Ordering::Relaxed)
        }
    }

    pub fn send(&mut self, payload: &[u8]) -> Result<(), String> {
        #[cfg(target_arch = "wasm32")]
        {
            if !self.is_open() {
                return Err("websocket is not open".to_owned());
            }
            let status = unsafe { net_ws_send(payload.as_ptr(), payload.len()) };
            match status {
                0 => Ok(()),
                -1 => Err("websocket is not open".to_owned()),
                _ => Err("failed to send websocket frame".to_owned()),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.closed.load(Ordering::Relaxed) {
                return Err("websocket is not open".to_owned());
            }
            self.outgoing
                .try_send(payload.to_vec())
                .map_err(|_| "websocket writer closed or full".to_owned())
        }
    }

    pub fn poll(&mut self) -> Vec<NetEvent> {
        let mut events = Vec::new();
        #[cfg(target_arch = "wasm32")]
        {
            WASM_INCOMING.with(|queue| {
                let mut queue = queue.borrow_mut();
                while let Some(bytes) = queue.pop_front() {
                    events.push(NetEvent::Message(bytes));
                }
            });
            if let Some(reason) = WASM_CLOSE.with(|slot| slot.borrow_mut().take()) {
                if !self.closed_reported {
                    self.closed_reported = true;
                    events.push(NetEvent::Closed(reason));
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            while let Ok(event) = self.incoming.try_recv() {
                match event {
                    NetEvent::Message(bytes) => events.push(NetEvent::Message(bytes)),
                    NetEvent::Closed(reason) => {
                        events.push(NetEvent::Closed(reason));
                    }
                }
            }
            if self.closed.load(Ordering::Relaxed) && !self.closed_reported {
                self.closed_reported = true;
                let reason = self
                    .close_reason
                    .lock()
                    .map(|reason| reason.clone())
                    .unwrap_or_default();
                if !events.iter().any(|event| matches!(event, NetEvent::Closed(_))) {
                    events.push(NetEvent::Closed(if reason.is_empty() {
                        "connection closed".to_owned()
                    } else {
                        reason
                    }));
                }
            }
        }
        events
    }
}

#[cfg(target_arch = "wasm32")]
fn page_href() -> String {
    let mut buf = vec![0u8; 4096];
    let len = unsafe { net_location_href(buf.as_mut_ptr(), buf.len()) };
    if len < 0 {
        return String::new();
    }
    let len = (len as usize).min(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

#[cfg(target_arch = "wasm32")]
fn wasm_ws_url(room: Option<&str>) -> String {
    let base = ws_base_from_href(&page_href());
    with_room(&base, room)
}

pub fn requested_room_from_url() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        room_from_href(&page_href())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::env::var("NETCODE_ROOM").ok().filter(|s| !s.is_empty())
    }
}

pub fn copy_to_clipboard(text: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = unsafe { net_copy_clipboard(text.as_ptr(), text.len()) };
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = text;
    }
}

pub fn open_url(url: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        unsafe {
            net_open_url(url.as_ptr(), url.len());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_base_uses_secure_origin_on_https_pages() {
        assert_eq!(
            ws_base_from_href("https://game.expergis.com/?room=abc123"),
            "wss://game.expergis.com/ws"
        );
    }

    #[test]
    fn ws_base_uses_local_game_port_on_loopback_pages() {
        assert_eq!(
            ws_base_from_href("http://localhost:8080/"),
            "ws://localhost:8128/ws"
        );
        assert_eq!(
            ws_base_from_href("http://127.0.0.1:8080/?room=test"),
            "ws://127.0.0.1:8128/ws"
        );
        assert_eq!(
            ws_base_from_href("http://[::1]:8080/"),
            "ws://[::1]:8128/ws"
        );
    }

    #[test]
    fn room_query_is_extracted_from_page_href() {
        assert_eq!(
            room_from_href("https://game.expergis.com/?room=alpha_1#frag"),
            Some("alpha_1".to_owned())
        );
        assert_eq!(room_from_href("https://game.expergis.com/?foo=bar&room=xyz9"), Some("xyz9".to_owned()));
        assert_eq!(room_from_href("https://game.expergis.com/"), None);
        assert_eq!(room_from_href("https://game.expergis.com/?room="), None);
    }

    #[test]
    fn with_room_appends_query_parameters() {
        assert_eq!(
            with_room("wss://game.expergis.com/ws", Some("room-1")),
            "wss://game.expergis.com/ws?room=room-1"
        );
        assert_eq!(
            with_room("ws://localhost:8128/ws?foo=1", Some("room-1")),
            "ws://localhost:8128/ws?foo=1&room=room-1"
        );
        assert_eq!(
            with_room("wss://game.expergis.com/ws", None),
            "wss://game.expergis.com/ws"
        );
    }
}
