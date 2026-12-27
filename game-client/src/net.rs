//! Browser/native WebSocket transport for the WASM-first client.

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
use std::rc::Rc;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::closure::Closure;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;
#[cfg(target_arch = "wasm32")]
use web_sys::{CloseEvent, MessageEvent, WebSocket};

pub enum NetEvent {
    Message(Vec<u8>),
    Closed(String),
}

pub struct ClientNet {
    #[cfg(target_arch = "wasm32")]
    ws: WebSocket,
    #[cfg(target_arch = "wasm32")]
    incoming: Rc<RefCell<VecDeque<Vec<u8>>>>,
    #[cfg(target_arch = "wasm32")]
    closed: Rc<Cell<bool>>,
    #[cfg(target_arch = "wasm32")]
    close_reason: Rc<RefCell<String>>,
    #[cfg(target_arch = "wasm32")]
    closed_reported: bool,
    #[cfg(target_arch = "wasm32")]
    _on_open: Closure<dyn FnMut(wasm_bindgen::JsValue)>,
    #[cfg(target_arch = "wasm32")]
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    #[cfg(target_arch = "wasm32")]
    _on_close: Closure<dyn FnMut(CloseEvent)>,
    #[cfg(target_arch = "wasm32")]
    _on_error: Closure<dyn FnMut(wasm_bindgen::JsValue)>,

    #[cfg(not(target_arch = "wasm32"))]
    outgoing: tokio::sync::mpsc::Sender<Vec<u8>>,
    #[cfg(not(target_arch = "wasm32"))]
    incoming: std_mpsc::Receiver<NetEvent>,
    #[cfg(not(target_arch = "wasm32"))]
    closed: Arc<AtomicBool>,
    #[cfg(not(target_arch = "wasm32"))]
    close_reason: Arc<std::sync::Mutex<String>>,
    #[cfg(not(target_arch = "wasm32"))]
    closed_reported: bool,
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

impl ClientNet {
    pub fn connect(room: Option<&str>) -> Result<Self, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let url = wasm_ws_url(room);
            let ws = WebSocket::new(&url).map_err(|_| format!("invalid websocket URL: {url}"))?;
            ws.set_binary_type(web_sys::BinaryType::Arraybuffer);

            let incoming: Rc<RefCell<VecDeque<Vec<u8>>>> =
                Rc::new(RefCell::new(VecDeque::new()));
            let closed = Rc::new(Cell::new(false));
            let close_reason = Rc::new(RefCell::new(String::new()));

            let on_open = Closure::<dyn FnMut(wasm_bindgen::JsValue)>::new(|_| {});
            let incoming_cb = incoming.clone();
            let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                let data = event.data();
                if data.is_instance_of::<js_sys::ArrayBuffer>() {
                    let array = js_sys::Uint8Array::new(&data);
                    let mut bytes = vec![0u8; array.length() as usize];
                    array.copy_to(&mut bytes);
                    incoming_cb.borrow_mut().push_back(bytes);
                }
            });
            let closed_cb = closed.clone();
            let reason_cb = close_reason.clone();
            let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |event: CloseEvent| {
                let reason = event.reason();
                let reason = if reason.is_empty() {
                    format!("connection closed (code {})", event.code())
                } else {
                    reason
                };
                *reason_cb.borrow_mut() = reason;
                closed_cb.set(true);
            });
            let closed_err = closed.clone();
            let reason_err = close_reason.clone();
            let on_error = Closure::<dyn FnMut(wasm_bindgen::JsValue)>::new(move |_| {
                if !closed_err.get() {
                    *reason_err.borrow_mut() = "websocket connection error".to_owned();
                    closed_err.set(true);
                }
            });

            ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
            ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
            ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));

            Ok(Self {
                ws,
                incoming,
                closed,
                close_reason,
                closed_reported: false,
                _on_open: on_open,
                _on_message: on_message,
                _on_close: on_close,
                _on_error: on_error,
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
                outgoing: out_tx,
                incoming: in_rx,
                closed,
                close_reason,
                closed_reported: false,
            })
        }
    }

    #[allow(dead_code)]
    pub fn is_open(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            !self.closed.get() && self.ws.ready_state() == WebSocket::OPEN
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
            self.ws
                .send_with_u8_array(payload)
                .map_err(|_| "failed to send websocket frame".to_owned())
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
            let mut queue = self.incoming.borrow_mut();
            while let Some(bytes) = queue.pop_front() {
                events.push(NetEvent::Message(bytes));
            }
            if self.closed.get() && !self.closed_reported {
                self.closed_reported = true;
                let reason = self.close_reason.borrow().clone();
                events.push(NetEvent::Closed(if reason.is_empty() {
                    "connection closed".to_owned()
                } else {
                    reason
                }));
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
fn wasm_ws_url(room: Option<&str>) -> String {
    let window = web_sys::window().expect("browser window");
    let location = window.location();
    let protocol = location.protocol().unwrap_or_default();
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    let hostname = location.hostname().unwrap_or_else(|_| "localhost".to_owned());
    let authority = if hostname == "localhost" || hostname == "127.0.0.1" || hostname == "::1" {
        format!("{hostname}:8128")
    } else {
        location.host().unwrap_or_else(|_| hostname.clone())
    };
    let base = format!("{scheme}://{authority}/ws");
    with_room(&base, room)
}

pub fn requested_room_from_url() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let window = web_sys::window()?;
        let search = window.location().search().ok()?;
        let query = search.trim_start_matches('?');
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("room=") {
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::env::var("NETCODE_ROOM").ok().filter(|s| !s.is_empty())
    }
}

pub fn copy_to_clipboard(text: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            let _ = window.navigator().clipboard().write_text(text);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = text;
    }
}

pub fn open_url(url: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(window) = web_sys::window() {
            let _ = window.open_with_url(url);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}
