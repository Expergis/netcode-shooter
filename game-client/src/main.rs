//! `game-client`: WASM-first macroquad arena shooter with WebSocket transport.
//!
//! The client connects immediately into a solo sandbox or a shared room via
//! `?room=<id>`, renders smoothly interpolated remote entities, predicts the
//! local player, and exposes server-side fault-injection controls plus lag
//! compensation debug ghost hitboxes.

mod interpolation;
mod net;
mod prediction;

use std::collections::{HashMap, VecDeque};

use game_common::{
    deserialize_server_message, ClientMessage, EntityState, ServerMessage, ServerTelemetry,
    ShotDebugEvent, StateSnapshot, LEGACY_SHOT_SHOOTER_ID,
};
use interpolation::{InterpolationBuffer, INTERP_DELAY_MS};
use macroquad::prelude::*;
use net::{ClientNet, NetEvent};
use prediction::PredictionEngine;

const ARENA_HALF_SIZE: f32 = 10.0;
const PLAYER_RADIUS: f32 = 0.4;
const INPUT_INTERVAL: f32 = 1.0 / 60.0;
const FIRE_COOLDOWN: f32 = 0.12;
const PING_INTERVAL_MS: u64 = 1_000;
const GHOST_FADE_MS: u64 = 1_200;
const MAX_GHOSTS: usize = 32;
const PLAYER_RESPAWN_DELAY_MS: u64 = 2_000;
const SHOT_BEAM_FADE_MS: u64 = 200;
const MAX_SHOT_BEAMS: usize = 64;
const LOCAL_TRACER_SPEED: f32 = 95.0; // world units per second
const LOCAL_TRACER_TRAIL: f32 = 1.4; // world units
const LOCAL_MUZZLE_FLASH_MS: u64 = 70;
const LOCAL_TRACER_FADE_MS: u64 = 70;
const MAX_LOCAL_TRACERS: usize = 24;

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba(r, g, b, a)
}

const COL_BG: Color = rgb(9, 9, 11);
const COL_PANEL: Color = rgb(18, 18, 21);
const COL_PANEL_EDGE: Color = rgb(39, 39, 46);
const COL_GOLD: Color = rgb(212, 175, 55);
const COL_TEXT: Color = rgb(244, 244, 245);
const COL_MUTED: Color = rgb(161, 161, 170);
const COL_LOCAL: Color = rgb(34, 197, 94);
const COL_ENEMY: Color = rgb(239, 68, 68);
const COL_BOT: Color = rgb(249, 115, 22);

#[cfg(not(target_arch = "wasm32"))]
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_micros(16_667);

fn unix_time_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (macroquad::miniquad::date::now() * 1000.0).round() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

fn view_scale() -> f32 {
    let avail_w = (screen_width() - 32.0).max(120.0);
    let avail_h = (screen_height() - 96.0).max(120.0);
    (avail_w.min(avail_h) / (ARENA_HALF_SIZE * 2.0 + 2.0)).clamp(10.0, 34.0)
}

fn world_to_screen(world: Vec2) -> Vec2 {
    let center = vec2(screen_width() / 2.0, screen_height() / 2.0);
    let scale = view_scale();
    vec2(center.x + world.x * scale, center.y - world.y * scale)
}

/// Distance from `origin` along unit `dir` until the ray leaves the arena.
fn ray_to_arena_exit(origin: Vec2, dir: Vec2) -> f32 {
    let dir_len = dir.length();
    if !dir_len.is_finite() || dir_len <= 1e-6 {
        return 0.0;
    }
    let dir = dir / dir_len;
    let half = ARENA_HALF_SIZE;
    let mut exit = f32::INFINITY;
    if dir.x > 1e-6 {
        exit = exit.min((half - origin.x) / dir.x);
    } else if dir.x < -1e-6 {
        exit = exit.min((-half - origin.x) / dir.x);
    }
    if dir.y > 1e-6 {
        exit = exit.min((half - origin.y) / dir.y);
    } else if dir.y < -1e-6 {
        exit = exit.min((-half - origin.y) / dir.y);
    }
    if exit.is_finite() && exit > 0.0 {
        exit
    } else {
        0.0
    }
}

/// Server-confirmed beam endpoint: hit target centre (rewound ghost circle
/// when lag-compensated, live circle otherwise) or arena boundary on a miss.
fn shot_beam_endpoint(event: &ShotDebugEvent) -> Vec2 {
    let dir_len = event.shot_dir.length();
    let dir = if dir_len.is_finite() && dir_len > 1e-6 {
        event.shot_dir / dir_len
    } else {
        Vec2::X
    };
    if event.hit_actual {
        if event.lag_comp_enabled && event.hit_with_rewind {
            event.rewound_target_pos
        } else {
            event.live_target_pos
        }
    } else {
        event.client_origin + dir * ray_to_arena_exit(event.client_origin, dir)
    }
}

// ── Simple UI rectangles / pointer abstraction ───────────────────────────────

#[derive(Clone, Copy)]
struct UiRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl UiRect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    fn contains(&self, p: Vec2) -> bool {
        p.x >= self.x && p.x <= self.x + self.w && p.y >= self.y && p.y <= self.y + self.h
    }
}

#[derive(Clone, Copy)]
struct Pointer {
    pos: Vec2,
    down: bool,
    pressed: bool,
    released: bool,
    is_touch: bool,
}

fn read_pointer() -> Pointer {
    let touch_list = touches();
    let active_touch = touch_list
        .iter()
        .find(|touch| matches!(touch.phase, TouchPhase::Started))
        .or_else(|| {
            touch_list.iter().find(|touch| {
                !matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled)
            })
        })
        .or_else(|| touch_list.first());

    if let Some(touch) = active_touch {
        Pointer {
            pos: touch.position,
            down: matches!(
                touch.phase,
                TouchPhase::Started | TouchPhase::Stationary | TouchPhase::Moved
            ),
            pressed: matches!(touch.phase, TouchPhase::Started),
            released: matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled),
            is_touch: true,
        }
    } else {
        let (mx, my) = mouse_position();
        Pointer {
            pos: vec2(mx, my),
            down: is_mouse_button_down(MouseButton::Left),
            pressed: is_mouse_button_pressed(MouseButton::Left),
            released: is_mouse_button_released(MouseButton::Left),
            is_touch: false,
        }
    }
}

// ── Client state ──────────────────────────────────────────────────────────────

enum Phase {
    Connecting,
    Connected,
    Disconnected(String),
}

struct GhostEffect {
    event: ShotDebugEvent,
    received_at_ms: u64,
}

struct LocalShotTracer {
    origin: Vec2,
    dir: Vec2,
    spawned_at_ms: u64,
    max_distance: f32,
}

impl LocalShotTracer {
    fn travel_ms(&self) -> u64 {
        ((self.max_distance.max(0.0) / LOCAL_TRACER_SPEED) * 1000.0).ceil() as u64
    }

    fn lifetime_ms(&self) -> u64 {
        self.travel_ms() + LOCAL_TRACER_FADE_MS
    }
}

struct ShotBeamEffect {
    event: ShotDebugEvent,
    received_at_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SliderId {
    Rtt,
    Loss,
}

struct GameClient {
    font: Font,
    net: Option<ClientNet>,
    phase: Phase,
    room_request: Option<String>,
    room_id: Option<String>,
    player_id: Option<u32>,
    server_protocol_version: Option<u16>,

    predictor: PredictionEngine,
    interpolator: InterpolationBuffer,
    latest_entities: HashMap<u32, EntityState>,
    local_health: u8,
    respawn_until_ms: u64,
    last_snapshot_ts: Option<u64>,
    snapshot_times: VecDeque<u64>,
    telemetry: ServerTelemetry,

    // Fault-injection controls
    rtt_ms: u16,
    loss_pct: u8,
    lag_comp_enabled: bool,
    debug_ghosts: bool,
    settings_dirty: bool,

    // Clock sync / effective RTT
    measured_net_rtt_ms: Option<f32>,
    server_time_offset_ms: i64,
    offset_synced: bool,
    ping_nonce: u32,
    pending_pings: VecDeque<(u32, u64)>,
    next_ping_at_ms: u64,

    // Stats
    total_shots: u64,
    hits: u64,
    misses: u64,
    saved_by_rewind: u64,
    last_debug: Option<ShotDebugEvent>,
    ghosts: VecDeque<GhostEffect>,
    shot_beams: VecDeque<ShotBeamEffect>,
    local_tracers: VecDeque<LocalShotTracer>,

    // Prediction snap indicator
    snap_until_ms: u64,
    snap_delta: f32,

    // UI / input
    panel_open: bool,
    narrow_initialized: bool,
    slider_drag: Option<SliderId>,
    aim_angle: f32,
    input_accum: f32,
    pending_fire: bool,
    fire_cooldown: f32,
    touch_origin: Option<Vec2>,
    joystick_touch: Option<u64>,
    aim_touch: Option<u64>,
    toast: String,
    toast_until_ms: u64,
}

impl GameClient {
    fn new() -> Self {
        let font = load_ttf_font_from_bytes(include_bytes!("../assets/FiraCode.ttf"))
            .unwrap_or_default();
        let room_request = net::requested_room_from_url();
        let mut client = Self {
            font,
            net: None,
            phase: Phase::Connecting,
            room_request: room_request.clone(),
            room_id: None,
            player_id: None,
            server_protocol_version: None,
            predictor: PredictionEngine::new(),
            interpolator: InterpolationBuffer::new(),
            latest_entities: HashMap::new(),
            local_health: 100,
            respawn_until_ms: 0,
            last_snapshot_ts: None,
            snapshot_times: VecDeque::new(),
            telemetry: ServerTelemetry {
                tick_rate_hz: 128,
                tick_jitter_us: 0,
                server_time_ms: 0,
                rewind_buffer_ms: 0,
                rewind_buffer_ticks: 0,
            },
            rtt_ms: 0,
            loss_pct: 0,
            lag_comp_enabled: true,
            debug_ghosts: true,
            settings_dirty: true,
            measured_net_rtt_ms: None,
            server_time_offset_ms: 0,
            offset_synced: false,
            ping_nonce: 1,
            pending_pings: VecDeque::new(),
            next_ping_at_ms: 0,
            total_shots: 0,
            hits: 0,
            misses: 0,
            saved_by_rewind: 0,
            last_debug: None,
            ghosts: VecDeque::new(),
            shot_beams: VecDeque::new(),
            local_tracers: VecDeque::new(),
            snap_until_ms: 0,
            snap_delta: 0.0,
            panel_open: true,
            narrow_initialized: false,
            slider_drag: None,
            aim_angle: 0.0,
            input_accum: 0.0,
            pending_fire: false,
            fire_cooldown: 0.0,
            touch_origin: None,
            joystick_touch: None,
            aim_touch: None,
            toast: String::new(),
            toast_until_ms: 0,
        };
        client.connect(room_request);
        client
    }

    fn connect(&mut self, room: Option<String>) {
        self.phase = Phase::Connecting;
        self.net = None;
        self.room_id = None;
        self.player_id = None;
        self.server_protocol_version = None;
        self.predictor = PredictionEngine::new();
        self.interpolator = InterpolationBuffer::new();
        self.latest_entities.clear();
        self.local_health = 100;
        self.respawn_until_ms = 0;
        self.last_snapshot_ts = None;
        self.snapshot_times.clear();
        self.ghosts.clear();
        self.shot_beams.clear();
        self.local_tracers.clear();
        self.last_debug = None;
        self.snap_until_ms = 0;
        self.snap_delta = 0.0;
        self.pending_pings.clear();
        self.offset_synced = false;
        self.measured_net_rtt_ms = None;
        self.input_accum = 0.0;
        self.pending_fire = false;
        self.fire_cooldown = 0.0;
        self.touch_origin = None;
        self.joystick_touch = None;
        self.aim_touch = None;
        self.room_request = room.clone();

        match ClientNet::connect(room.as_deref()) {
            Ok(net) => {
                self.net = Some(net);
                self.settings_dirty = true;
                self.next_ping_at_ms = 0;
            }
            Err(err) => {
                self.phase = Phase::Disconnected(err);
            }
        }
    }

    fn is_connected(&self) -> bool {
        matches!(self.phase, Phase::Connected)
    }

    fn effective_rtt_ms(&self) -> u32 {
        self.measured_net_rtt_ms.unwrap_or(0.0).round() as u32 + u32::from(self.rtt_ms)
    }

    fn send_message(&mut self, message: &ClientMessage) -> bool {
        let Some(net) = self.net.as_mut() else {
            return false;
        };
        match bincode::serialize(message) {
            Ok(bytes) => net.send(&bytes).is_ok(),
            Err(err) => {
                tracing::error!("failed to serialize client message: {err}");
                false
            }
        }
    }

    fn send_link_simulation(&mut self) {
        let message = ClientMessage::SetLinkSimulation {
            rtt_ms: self.rtt_ms,
            loss_pct: self.loss_pct,
            lag_comp_enabled: self.lag_comp_enabled,
        };
        self.send_message(&message);
    }

    fn show_toast(&mut self, text: impl Into<String>, now_ms: u64) {
        self.toast = text.into();
        self.toast_until_ms = now_ms + 2_000;
    }

    fn copy_room_link(&mut self, now_ms: u64) {
        let room = self
            .room_id
            .clone()
            .or_else(|| self.room_request.clone())
            .unwrap_or_else(|| "solo".to_owned());
        let link = format!("https://game.expergis.com/?room={room}");
        net::copy_to_clipboard(&link);
        self.show_toast(format!("Copied {link}"), now_ms);
    }

    fn reset_stats(&mut self) {
        self.total_shots = 0;
        self.hits = 0;
        self.misses = 0;
        self.saved_by_rewind = 0;
        self.last_debug = None;
        self.ghosts.clear();
        self.shot_beams.clear();
        self.local_tracers.clear();
    }

    fn spawn_local_tracer(&mut self, now_ms: u64, aim_angle: f32) {
        if !aim_angle.is_finite() {
            return;
        }
        let dir = vec2(aim_angle.cos(), aim_angle.sin());
        let origin = self.predictor.predicted_position + dir * (PLAYER_RADIUS + 0.01);
        let max_distance = ray_to_arena_exit(origin, dir);
        self.local_tracers.push_back(LocalShotTracer {
            origin,
            dir,
            spawned_at_ms: now_ms,
            max_distance,
        });
        while self.local_tracers.len() > MAX_LOCAL_TRACERS {
            self.local_tracers.pop_front();
        }
    }

    // ── Update ────────────────────────────────────────────────────────────────

    fn update(&mut self) {
        if !self.narrow_initialized {
            self.narrow_initialized = true;
            if screen_width() < 640.0 {
                self.panel_open = false;
            }
        }

        let now_ms = unix_time_ms();
        let dt = get_frame_time().min(0.1);
        let pointer = read_pointer();

        self.local_tracers.retain(|tracer| {
            now_ms.saturating_sub(tracer.spawned_at_ms) < tracer.lifetime_ms()
        });
        self.shot_beams.retain(|beam| {
            now_ms.saturating_sub(beam.received_at_ms) < SHOT_BEAM_FADE_MS
        });

        self.process_network(now_ms);

        if self.settings_dirty && self.is_connected() {
            self.settings_dirty = false;
            self.send_link_simulation();
        }

        if self.is_connected() && now_ms >= self.next_ping_at_ms {
            self.ping_nonce = self.ping_nonce.wrapping_add(1).max(1);
            if self.send_message(&ClientMessage::Ping {
                nonce: self.ping_nonce,
            }) {
                self.pending_pings.push_back((self.ping_nonce, now_ms));
                while self.pending_pings.len() > 8 {
                    self.pending_pings.pop_front();
                }
            }
            self.next_ping_at_ms = now_ms + PING_INTERVAL_MS;
        }

        // Keep the predicted shot timestamp aligned with interpolation + RTT.
        let effective_rtt = self.effective_rtt_ms();
        self.predictor.render_delay_ms =
            INTERP_DELAY_MS + u64::from(effective_rtt) / 2;
        self.predictor.server_time_offset_ms = self.server_time_offset_ms;

        // ── Sample movement / aim / fire ─────────────────────────────────────
        let mut movement = Vec2::ZERO;
        if is_key_down(KeyCode::W) || is_key_down(KeyCode::Up) {
            movement.y += 1.0;
        }
        if is_key_down(KeyCode::S) || is_key_down(KeyCode::Down) {
            movement.y -= 1.0;
        }
        if is_key_down(KeyCode::D) || is_key_down(KeyCode::Right) {
            movement.x += 1.0;
        }
        if is_key_down(KeyCode::A) || is_key_down(KeyCode::Left) {
            movement.x -= 1.0;
        }

        let local_screen = world_to_screen(self.predictor.predicted_position);
        let mut fire_held = false;
        let ui_blocked = self.ui_blocks(pointer.pos) || self.slider_drag.is_some();
        let touch_list = touches();
        let using_touch = pointer.is_touch || !touch_list.is_empty();

        if using_touch {
            // Multi-touch: one finger may hold the left virtual joystick while
            // another aims/fires on the right side of the screen.
            for touch in &touch_list {
                if matches!(touch.phase, TouchPhase::Started)
                    && !self.ui_blocks(touch.position)
                    && self.is_connected()
                {
                    if touch.position.x < screen_width() * 0.5 && self.joystick_touch.is_none() {
                        self.joystick_touch = Some(touch.id);
                        self.touch_origin = Some(touch.position);
                    } else if self.aim_touch.is_none() {
                        self.aim_touch = Some(touch.id);
                        self.pending_fire = true;
                    }
                }

                if self.joystick_touch == Some(touch.id) {
                    match touch.phase {
                        TouchPhase::Ended | TouchPhase::Cancelled => {
                            self.joystick_touch = None;
                            self.touch_origin = None;
                        }
                        _ => {
                            if let Some(origin) = self.touch_origin {
                                let delta = (touch.position - origin) / 64.0;
                                movement += delta.clamp_length_max(1.0);
                            }
                        }
                    }
                }

                if self.aim_touch == Some(touch.id) {
                    match touch.phase {
                        TouchPhase::Ended | TouchPhase::Cancelled => {
                            self.aim_touch = None;
                        }
                        _ => {
                            let delta = touch.position - local_screen;
                            let world_dir = vec2(delta.x, -delta.y);
                            if world_dir.length_squared() > 1e-4 {
                                self.aim_angle = world_dir.y.atan2(world_dir.x);
                            }
                            fire_held = true;
                        }
                    }
                }
            }

            // Drop stale touch ids if the platform omitted an Ended event.
            if self
                .joystick_touch
                .is_some_and(|id| !touch_list.iter().any(|touch| touch.id == id && !matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled)))
            {
                self.joystick_touch = None;
                self.touch_origin = None;
            }
            if self
                .aim_touch
                .is_some_and(|id| !touch_list.iter().any(|touch| touch.id == id && !matches!(touch.phase, TouchPhase::Ended | TouchPhase::Cancelled)))
            {
                self.aim_touch = None;
            }
        } else {
            let (mx, my) = mouse_position();
            let dir = vec2(mx - local_screen.x, local_screen.y - my);
            if dir.length_squared() > 1e-4 {
                self.aim_angle = dir.y.atan2(dir.x);
            }
            fire_held = pointer.down && !ui_blocked;
            if pointer.pressed && !ui_blocked {
                self.pending_fire = true;
            }
            if is_key_pressed(KeyCode::Space) && !ui_blocked {
                self.pending_fire = true;
            }
        }

        movement = if movement.is_finite() {
            movement.clamp_length_max(1.0)
        } else {
            Vec2::ZERO
        };

        self.fire_cooldown = (self.fire_cooldown - dt).max(0.0);

        let alive = self.local_health > 0;
        if !alive {
            movement = Vec2::ZERO;
            self.pending_fire = false;
            fire_held = false;
        }

        if self.is_connected() {
            self.input_accum += dt;
            if self.input_accum >= INPUT_INTERVAL {
                let step_dt = self.input_accum.min(0.05);
                self.input_accum = 0.0;

                let mut fire = self.pending_fire && alive;
                self.pending_fire = false;
                if fire_held && self.fire_cooldown <= 0.0 {
                    fire = true;
                }
                if fire {
                    self.fire_cooldown = FIRE_COOLDOWN;
                }

                let packet =
                    self.predictor
                        .apply_input(movement, fire, self.aim_angle, step_dt);
                if fire {
                    self.spawn_local_tracer(now_ms, packet.aim_angle);
                }
                self.send_message(&ClientMessage::Input(packet));
            }
        }
    }

    fn process_network(&mut self, now_ms: u64) {
        let events = match self.net.as_mut() {
            Some(net) => net.poll(),
            None => return,
        };

        for event in events {
            match event {
                NetEvent::Message(bytes) => {
                    let message = match deserialize_server_message(
                        &bytes,
                        self.server_protocol_version,
                    ) {
                        Ok(message) => message,
                        Err(err) => {
                            tracing::warn!("dropping malformed server message: {err}");
                            continue;
                        }
                    };
                    self.handle_server_message(message, now_ms);
                }
                NetEvent::Closed(reason) => {
                    tracing::info!("websocket closed: {reason}");
                    self.net = None;
                    self.phase = Phase::Disconnected(reason);
                    break;
                }
            }
        }
    }

    fn handle_server_message(&mut self, message: ServerMessage, now_ms: u64) {
        match message {
            ServerMessage::Welcome {
                player_id,
                room_id,
                tick_rate_hz,
                max_rewind_ms,
                protocol_version,
            } => {
                self.phase = Phase::Connected;
                self.player_id = Some(player_id);
                self.room_id = Some(room_id);
                self.server_protocol_version = Some(protocol_version);
                self.predictor.local_id = Some(player_id);
                self.telemetry.tick_rate_hz = tick_rate_hz;
                self.telemetry.rewind_buffer_ms = max_rewind_ms as u32 * 2;
                tracing::info!(
                    player_id,
                    protocol_version,
                    tick_rate_hz,
                    max_rewind_ms,
                    "welcome received"
                );
                self.settings_dirty = true;
            }
            ServerMessage::Snapshot(snapshot) => self.handle_snapshot(snapshot, now_ms),
            ServerMessage::ShotDebug(debug) => {
                let is_local = is_local_shot(debug.shooter_id, self.player_id);
                if is_local {
                    self.total_shots += 1;
                    if debug.hit_actual {
                        self.hits += 1;
                    } else {
                        self.misses += 1;
                    }
                    if debug.hit_with_rewind && !debug.hit_without_rewind {
                        self.saved_by_rewind += 1;
                    }
                    self.last_debug = Some(debug.clone());
                    self.ghosts.push_back(GhostEffect {
                        event: debug.clone(),
                        received_at_ms: now_ms,
                    });
                    while self.ghosts.len() > MAX_GHOSTS {
                        self.ghosts.pop_front();
                    }
                }
                self.shot_beams.push_back(ShotBeamEffect {
                    event: debug,
                    received_at_ms: now_ms,
                });
                while self.shot_beams.len() > MAX_SHOT_BEAMS {
                    self.shot_beams.pop_front();
                }
            }
            ServerMessage::Telemetry(telemetry) => {
                self.telemetry = telemetry;
            }
            ServerMessage::Pong {
                nonce,
                server_time_ms,
            } => {
                if let Some(index) = self
                    .pending_pings
                    .iter()
                    .position(|(pending_nonce, _)| *pending_nonce == nonce)
                {
                    if let Some((_, sent_ms)) = self.pending_pings.remove(index) {
                        let measured = now_ms.saturating_sub(sent_ms) as f32;
                        self.measured_net_rtt_ms = Some(match self.measured_net_rtt_ms {
                            Some(previous) => previous * 0.8 + measured * 0.2,
                            None => measured,
                        });
                        let smoothed = self.measured_net_rtt_ms.unwrap_or(measured);
                        let offset = server_time_ms as i64
                            - (sent_ms as i64 + (smoothed / 2.0) as i64);
                        self.server_time_offset_ms = offset;
                        self.predictor.server_time_offset_ms = offset;
                        self.offset_synced = true;
                    }
                }
            }
        }
    }

    fn handle_snapshot(&mut self, snapshot: StateSnapshot, now_ms: u64) {
        if self
            .last_snapshot_ts
            .is_some_and(|last| snapshot.timestamp_ms <= last)
        {
            return;
        }
        self.last_snapshot_ts = Some(snapshot.timestamp_ms);

        if !self.offset_synced {
            // Best-effort clock estimate until the first Pong arrives.
            let offset = snapshot.timestamp_ms as i64
                + i64::from(self.rtt_ms / 2)
                - now_ms as i64;
            self.server_time_offset_ms = offset;
            self.predictor.server_time_offset_ms = offset;
        }

        let before = self.predictor.predicted_position;
        let was_alive = self.local_health > 0;
        self.predictor.reconcile(&snapshot);

        if let Some(local_id) = self.predictor.local_id {
            if let Some(entity) = snapshot.find_entity(local_id) {
                if was_alive && entity.health == 0 {
                    self.respawn_until_ms = now_ms + PLAYER_RESPAWN_DELAY_MS;
                    self.pending_fire = false;
                    self.predictor.reset_prediction(entity.position);
                } else if entity.health > 0 {
                    self.respawn_until_ms = 0;
                }
                self.local_health = entity.health;
            }
        }

        let delta = (before - self.predictor.predicted_position).length();
        if delta > 0.02 {
            self.snap_until_ms = now_ms + 180;
            self.snap_delta = delta;
        }

        for entity in &snapshot.entities {
            self.latest_entities.insert(entity.id, *entity);
        }
        self.interpolator.push_snapshot(&snapshot);

        self.snapshot_times.push_back(now_ms);
        while self
            .snapshot_times
            .front()
            .is_some_and(|received| *received + 1_000 < now_ms)
        {
            self.snapshot_times.pop_front();
        }
    }

    // ── UI layout / drawing ───────────────────────────────────────────────────

    fn panel_width(&self) -> f32 {
        (screen_width() - 32.0).min(330.0)
    }

    fn panel_rect(&self) -> UiRect {
        let w = self.panel_width();
        let x = screen_width() - w - 16.0;
        let h = if self.panel_open { 320.0 } else { 38.0 };
        UiRect::new(x.max(16.0), 16.0, w, h)
    }

    fn collapse_rect(&self) -> UiRect {
        let rect = self.panel_rect();
        UiRect::new(rect.x, rect.y, rect.w, 38.0)
    }

    fn reconnect_rect(&self) -> UiRect {
        let w = 200.0;
        UiRect::new(
            screen_width() / 2.0 - w / 2.0,
            screen_height() / 2.0 + 54.0,
            w,
            42.0,
        )
    }

    fn ui_blocks(&self, pos: Vec2) -> bool {
        if !self.is_connected() && self.reconnect_rect().contains(pos) {
            return true;
        }
        if self.panel_open {
            self.panel_rect().contains(pos)
        } else {
            self.collapse_rect().contains(pos)
        }
    }

    fn draw(&mut self) {
        clear_background(COL_BG);
        let now_ms = unix_time_ms();
        let pointer = read_pointer();

        self.draw_arena(now_ms);
        self.draw_entities(now_ms);
        self.draw_local_tracers(now_ms);
        self.draw_shot_beams(now_ms);
        self.draw_ghosts(now_ms);
        self.draw_touch_controls();
        self.draw_hud(now_ms);
        self.draw_panel(pointer, now_ms);

        if !self.is_connected() {
            self.draw_connection_overlay(pointer);
        }

        if now_ms < self.toast_until_ms && !self.toast.is_empty() {
            let size = 15u16;
            let dim = measure_text(&self.toast, Some(&self.font), size, 1.0);
            let x = screen_width() / 2.0 - dim.width / 2.0;
            let y = screen_height() - 62.0;
            draw_rectangle(
                x - 12.0,
                y - 18.0,
                dim.width + 24.0,
                dim.height + 14.0,
                rgba(18, 18, 21, 235),
            );
            draw_rectangle_lines(
                x - 12.0,
                y - 18.0,
                dim.width + 24.0,
                dim.height + 14.0,
                1.0,
                COL_GOLD,
            );
            self.draw_text_centered_at(&self.toast.clone(), x, y, size as f32, COL_GOLD);
        }
    }

    fn draw_text_at(&self, text: &str, x: f32, y: f32, size: f32, color: Color) {
        draw_text_ex(
            text,
            x,
            y,
            TextParams {
                font: Some(&self.font),
                font_size: size as u16,
                font_scale: 1.0,
                font_scale_aspect: 1.0,
                rotation: 0.0,
                color,
            },
        );
    }

    fn draw_text_centered_at(&self, text: &str, x: f32, y: f32, size: f32, color: Color) {
        self.draw_text_at(text, x, y, size, color);
    }

    fn draw_arena(&self, _now_ms: u64) {
        let center = world_to_screen(Vec2::ZERO);
        let scale = view_scale();
        let half_px = ARENA_HALF_SIZE * scale;

        // Subtle world grid.
        for i in -10..=10 {
            let offset = i as f32 * scale;
            let color = rgba(63, 63, 70, 70);
            draw_line(
                center.x + offset,
                center.y - half_px,
                center.x + offset,
                center.y + half_px,
                1.0,
                color,
            );
            draw_line(
                center.x - half_px,
                center.y + offset,
                center.x + half_px,
                center.y + offset,
                1.0,
                color,
            );
        }

        // Arena boundary with gold corner ticks.
        let left = center.x - half_px;
        let top = center.y - half_px;
        let size = half_px * 2.0;
        draw_rectangle(left, top, size, size, rgba(18, 18, 21, 110));
        draw_rectangle_lines(left, top, size, size, 3.0, rgb(82, 82, 91));
        let tick = 22.0;
        for (x, y, dx, dy) in [
            (left, top, 1.0, 1.0),
            (left + size, top, -1.0, 1.0),
            (left, top + size, 1.0, -1.0),
            (left + size, top + size, -1.0, -1.0),
        ] {
            draw_line(x, y, x + dx * tick, y, 3.0, COL_GOLD);
            draw_line(x, y, x, y + dy * tick, 3.0, COL_GOLD);
        }
    }

    fn draw_entities(&self, now_ms: u64) {
        let render_now = (now_ms as i64 + self.server_time_offset_ms
            - i64::from(self.effective_rtt_ms() / 2))
            .max(0) as u64;
        let positions = self.interpolator.interpolated_positions(render_now);
        let local_id = self.predictor.local_id;
        let radius_px = PLAYER_RADIUS * view_scale();

        for (id, world_pos) in positions {
            if Some(id) == local_id {
                continue;
            }
            let screen_pos = world_to_screen(world_pos);
            let entity = self.latest_entities.get(&id).copied();
            let health = entity.map(|e| e.health).unwrap_or(100);
            let base = if id >= 1000 { COL_BOT } else { COL_ENEMY };
            let color = if health == 0 {
                rgba(82, 82, 91, 150)
            } else {
                base
            };
            draw_circle(screen_pos.x, screen_pos.y, radius_px, color);
            draw_circle_lines(screen_pos.x, screen_pos.y, radius_px, 2.0, COL_PANEL);

            if health == 0 {
                draw_line(
                    screen_pos.x - radius_px,
                    screen_pos.y - radius_px,
                    screen_pos.x + radius_px,
                    screen_pos.y + radius_px,
                    2.0,
                    COL_MUTED,
                );
                draw_line(
                    screen_pos.x + radius_px,
                    screen_pos.y - radius_px,
                    screen_pos.x - radius_px,
                    screen_pos.y + radius_px,
                    2.0,
                    COL_MUTED,
                );
            }

            // Health bar above the entity.
            let bar_w = radius_px * 2.0 + 8.0;
            let bar_x = screen_pos.x - bar_w / 2.0;
            let bar_y = screen_pos.y - radius_px - 11.0;
            draw_rectangle(bar_x, bar_y, bar_w, 5.0, rgba(24, 24, 27, 230));
            draw_rectangle(
                bar_x,
                bar_y,
                bar_w * (health as f32 / 100.0),
                5.0,
                if health == 0 { COL_MUTED } else { base },
            );

            let label = if id >= 1000 {
                format!("BOT {}", id - 1000 + 1)
            } else {
                format!("P{id}")
            };
            let dim = measure_text(&label, Some(&self.font), 11, 1.0);
            self.draw_text_at(
                &label,
                screen_pos.x - dim.width / 2.0,
                bar_y - 4.0,
                11.0,
                COL_MUTED,
            );
        }

        // Local player drawn from predicted state.
        let local = world_to_screen(self.predictor.predicted_position);
        let local_alive = self.local_health > 0;
        if now_ms < self.snap_until_ms {
            draw_circle_lines(local.x, local.y, radius_px + 6.0, 2.0, COL_GOLD);
        }
        let local_color = if local_alive {
            COL_LOCAL
        } else {
            rgba(82, 82, 91, 150)
        };
        draw_circle(local.x, local.y, radius_px, local_color);
        draw_circle_lines(local.x, local.y, radius_px, 2.0, COL_PANEL);

        if local_alive {
            let aim_dir = vec2(self.aim_angle.cos(), -self.aim_angle.sin());
            draw_line(
                local.x,
                local.y,
                local.x + aim_dir.x * 70.0,
                local.y + aim_dir.y * 70.0,
                2.0,
                rgba(212, 175, 55, 190),
            );
        } else {
            draw_line(
                local.x - radius_px,
                local.y - radius_px,
                local.x + radius_px,
                local.y + radius_px,
                2.0,
                COL_MUTED,
            );
            draw_line(
                local.x + radius_px,
                local.y - radius_px,
                local.x - radius_px,
                local.y + radius_px,
                2.0,
                COL_MUTED,
            );
            let label = if self.respawn_until_ms > now_ms {
                format!(
                    "RESPAWNING {:.1}s",
                    (self.respawn_until_ms - now_ms) as f32 / 1000.0
                )
            } else {
                "RESPAWNING...".to_owned()
            };
            let dim = measure_text(&label, Some(&self.font), 15, 1.0);
            self.draw_text_at(
                &label,
                local.x - dim.width / 2.0,
                local.y - radius_px - 18.0,
                15.0,
                COL_GOLD,
            );
        }
    }

    fn draw_local_tracers(&self, now_ms: u64) {
        for tracer in &self.local_tracers {
            let elapsed = now_ms.saturating_sub(tracer.spawned_at_ms);
            if elapsed >= tracer.lifetime_ms() {
                continue;
            }
            let travel_ms = tracer.travel_ms();
            let traveled =
                ((elapsed as f32 / 1000.0) * LOCAL_TRACER_SPEED).min(tracer.max_distance);
            let tail_dist = (traveled - LOCAL_TRACER_TRAIL).max(0.0);
            let head = world_to_screen(tracer.origin + tracer.dir * traveled);
            let tail = world_to_screen(tracer.origin + tracer.dir * tail_dist);
            let fade = if elapsed <= travel_ms {
                1.0
            } else {
                (1.0 - (elapsed - travel_ms) as f32 / LOCAL_TRACER_FADE_MS as f32)
                    .clamp(0.0, 1.0)
            };
            let alpha = (fade * 255.0).round().clamp(0.0, 255.0) as u8;

            draw_line(
                tail.x,
                tail.y,
                head.x,
                head.y,
                6.0,
                rgba(255, 200, 80, (fade * 60.0) as u8),
            );
            draw_line(
                tail.x,
                tail.y,
                head.x,
                head.y,
                2.4,
                rgba(255, 246, 205, alpha),
            );
            draw_circle(head.x, head.y, 3.0, rgba(255, 250, 225, alpha));

            if elapsed < LOCAL_MUZZLE_FLASH_MS {
                let mf = 1.0 - elapsed as f32 / LOCAL_MUZZLE_FLASH_MS as f32;
                let muzzle = world_to_screen(tracer.origin);
                draw_circle(
                    muzzle.x,
                    muzzle.y,
                    9.0 * (0.6 + 0.4 * mf),
                    rgba(255, 190, 70, (mf * 90.0) as u8),
                );
                draw_circle(
                    muzzle.x,
                    muzzle.y,
                    4.5 * (0.5 + 0.5 * mf),
                    rgba(255, 247, 214, (mf * 235.0) as u8),
                );
            }
        }
    }

    fn draw_shot_beams(&self, now_ms: u64) {
        for beam in &self.shot_beams {
            let age = now_ms.saturating_sub(beam.received_at_ms);
            if age >= SHOT_BEAM_FADE_MS {
                continue;
            }
            let fade = (1.0 - age as f32 / SHOT_BEAM_FADE_MS as f32).clamp(0.0, 1.0);
            let event = &beam.event;
            let origin = world_to_screen(event.client_origin);
            let endpoint = world_to_screen(shot_beam_endpoint(event));
            if (endpoint - origin).length_squared() < 0.25 {
                continue;
            }

            if event.hit_actual {
                let alpha = (fade * 245.0) as u8;
                draw_line(
                    origin.x,
                    origin.y,
                    endpoint.x,
                    endpoint.y,
                    9.0,
                    rgba(255, 190, 60, (fade * 45.0) as u8),
                );
                draw_line(
                    origin.x,
                    origin.y,
                    endpoint.x,
                    endpoint.y,
                    3.2,
                    rgba(255, 221, 112, alpha),
                );
                draw_circle(
                    endpoint.x,
                    endpoint.y,
                    4.5 + 3.0 * (1.0 - fade),
                    rgba(255, 245, 195, alpha),
                );
                draw_circle_lines(
                    endpoint.x,
                    endpoint.y,
                    9.0 + 6.0 * (1.0 - fade),
                    1.5,
                    rgba(255, 205, 80, (fade * 210.0) as u8),
                );
            } else {
                let alpha = (fade * 190.0) as u8;
                let color = rgba(148, 163, 184, alpha);
                draw_dashed_segment(origin, endpoint, 10.0, 7.0, 1.6, color);
                draw_circle(endpoint.x, endpoint.y, 2.5, color);
            }
        }
    }

    fn draw_ghosts(&self, now_ms: u64) {
        if !self.debug_ghosts {
            return;
        }
        let scale = view_scale();
        for ghost in &self.ghosts {
            let age = now_ms.saturating_sub(ghost.received_at_ms);
            if age >= GHOST_FADE_MS {
                continue;
            }
            let fade = 1.0 - age as f32 / GHOST_FADE_MS as f32;
            let event = &ghost.event;
            if event.target_id == 0 {
                continue;
            }

            let rewound = world_to_screen(event.rewound_target_pos);
            let live = world_to_screen(event.live_target_pos);
            let radius = event.target_radius * scale;

            // Fading wireframe ghost circle at the rewound position.
            let ghost_color = rgba(212, 175, 55, (fade * 235.0) as u8);
            draw_circle(
                rewound.x,
                rewound.y,
                radius * (0.75 + 0.25 * fade),
                rgba(212, 175, 55, (fade * 32.0) as u8),
            );
            draw_circle_lines(rewound.x, rewound.y, radius, 2.0, ghost_color);

            // Dashed marker at the live target position.
            draw_dashed_circle(live, radius, rgba(56, 189, 248, (fade * 220.0) as u8));

            // Displacement line between live and rewound centres.
            draw_line(
                rewound.x,
                rewound.y,
                live.x,
                live.y,
                2.0,
                rgba(239, 68, 68, (fade * 210.0) as u8),
            );
            draw_circle(live.x, live.y, 3.0, rgba(56, 189, 248, (fade * 230.0) as u8));

            if fade > 0.45 {
                let label = if event.lag_comp_enabled {
                    format!("rewind {}ms / {}t", event.rewind_ms, event.rewind_ticks)
                } else {
                    "rewind OFF".to_owned()
                };
                self.draw_text_at(
                    &label,
                    rewound.x + radius + 6.0,
                    rewound.y - 4.0,
                    11.0,
                    rgba(212, 175, 55, (fade * 230.0) as u8),
                );
            }
        }
    }

    fn draw_touch_controls(&self) {
        if screen_width() >= 640.0
            && touches().is_empty()
            && self.joystick_touch.is_none()
            && self.aim_touch.is_none()
        {
            return;
        }
        let base = self
            .touch_origin
            .unwrap_or_else(|| vec2(88.0, screen_height() - 108.0));
        draw_circle_lines(base.x, base.y, 56.0, 2.0, rgba(161, 161, 170, 140));
        draw_circle(
            base.x,
            base.y,
            22.0,
            rgba(212, 175, 55, if self.touch_origin.is_some() { 210 } else { 110 }),
        );
        self.draw_text_at(
            "MOVE",
            base.x - 17.0,
            base.y + 86.0,
            12.0,
            COL_MUTED,
        );
        let fire = vec2(screen_width() - 84.0, screen_height() - 108.0);
        draw_circle_lines(fire.x, fire.y, 46.0, 2.0, rgba(239, 68, 68, 160));
        draw_circle(
            fire.x,
            fire.y,
            30.0,
            rgba(239, 68, 68, if self.aim_touch.is_some() { 200 } else { 90 }),
        );
        self.draw_text_at("AIM / FIRE", fire.x - 40.0, fire.y + 68.0, 11.0, COL_MUTED);
    }

    fn draw_hud(&self, now_ms: u64) {
        let narrow = screen_width() < 640.0;
        let size = if narrow { 12.0 } else { 14.0 };
        let line_h = size + 7.0;
        let snap_hz = self.snapshot_times.len();
        let effective_rtt = self.effective_rtt_ms();
        let last_rewind = self
            .last_debug
            .as_ref()
            .map(|debug| format!("{} ms / {} ticks", debug.rewind_ms, debug.rewind_ticks))
            .unwrap_or_else(|| "- / -".to_owned());

        let lines = vec![
            (format!("NETCODE // SHOOTER"), COL_GOLD),
            (
                format!(
                    "Room {}  Player {}  HP {}",
                    self.room_id.as_deref().unwrap_or("..."),
                    self.player_id
                        .map(|id| format!("#{id}"))
                        .unwrap_or_else(|| "#?".to_owned()),
                    self.local_health
                ),
                COL_TEXT,
            ),
            (
                format!(
                    "Server {} Hz  jitter {} us  buffer {} ms",
                    self.telemetry.tick_rate_hz,
                    self.telemetry.tick_jitter_us,
                    self.telemetry.rewind_buffer_ms
                ),
                COL_TEXT,
            ),
            (
                format!(
                    "Snapshots {} Hz  effective RTT {} ms",
                    snap_hz, effective_rtt
                ),
                COL_TEXT,
            ),
            (
                format!("Rewind last {}", last_rewind),
                COL_TEXT,
            ),
            (
                format!(
                    "Hit {}  Miss {}  Saved by rewind: {}",
                    self.hits, self.misses, self.saved_by_rewind
                ),
                if self.saved_by_rewind > 0 {
                    COL_GOLD
                } else {
                    COL_TEXT
                },
            ),
        ];

        let max_width = lines
            .iter()
            .map(|(text, _)| measure_text(text, Some(&self.font), size as u16, 1.0).width)
            .fold(0.0f32, f32::max);
        let panel_w = max_width + 28.0;
        let panel_h = lines.len() as f32 * line_h + 20.0;
        draw_rectangle(16.0, 16.0, panel_w, panel_h, rgba(18, 18, 21, 225));
        draw_rectangle_lines(16.0, 16.0, panel_w, panel_h, 1.0, COL_PANEL_EDGE);
        draw_line(16.0, 16.0, 32.0, 16.0, 2.0, COL_GOLD);

        let mut y = 36.0;
        for (text, color) in lines {
            self.draw_text_at(&text, 28.0, y, size, color);
            y += line_h;
        }

        // Prediction snap indicator near the local player.
        if now_ms < self.snap_until_ms {
            let local = world_to_screen(self.predictor.predicted_position);
            let label = format!("SNAP {:.2}", self.snap_delta);
            let dim = measure_text(&label, Some(&self.font), 11, 1.0);
            self.draw_text_at(
                &label,
                local.x - dim.width / 2.0,
                local.y - 34.0,
                11.0,
                COL_GOLD,
            );
        }
    }

    fn draw_panel(&mut self, pointer: Pointer, now_ms: u64) {
        let rect = self.panel_rect();
        let collapsed = !self.panel_open;

        draw_rectangle(rect.x, rect.y, rect.w, 38.0, rgba(18, 18, 21, 240));
        draw_rectangle_lines(
            rect.x,
            rect.y,
            rect.w,
            38.0,
            1.0,
            if collapsed { COL_PANEL_EDGE } else { COL_GOLD },
        );
        let header = if self.panel_open {
            "CONTROLS  [v]"
        } else {
            "CONTROLS  [>]"
        };
        self.draw_text_at(header, rect.x + 14.0, rect.y + 24.0, 13.0, COL_GOLD);

        let header_rect = UiRect::new(rect.x, rect.y, rect.w, 38.0);
        if pointer.pressed && header_rect.contains(pointer.pos) {
            self.panel_open = !self.panel_open;
        }

        if collapsed {
            if pointer.released || !pointer.down {
                self.slider_drag = None;
            }
            return;
        }

        draw_rectangle(
            rect.x,
            rect.y + 38.0,
            rect.w,
            rect.h - 38.0,
            rgba(18, 18, 21, 235),
        );
        draw_rectangle_lines(rect.x, rect.y, rect.w, rect.h, 1.0, COL_PANEL_EDGE);

        let pad = 14.0;
        let inner_x = rect.x + pad;
        let inner_w = rect.w - pad * 2.0;
        let mut y = rect.y + 54.0;

        // RTT slider (0..250 step 5).
        self.draw_text_at(
            &format!("Simulated RTT: {} ms", self.rtt_ms),
            inner_x,
            y,
            12.0,
            COL_TEXT,
        );
        let rtt_track = UiRect::new(inner_x, y + 9.0, inner_w, 16.0);
        self.draw_slider(rtt_track, f32::from(self.rtt_ms) / 250.0);
        if pointer.pressed && rtt_track.contains(pointer.pos) {
            self.slider_drag = Some(SliderId::Rtt);
        }
        if self.slider_drag == Some(SliderId::Rtt) && pointer.down {
            let t = ((pointer.pos.x - rtt_track.x) / rtt_track.w).clamp(0.0, 1.0);
            let value = ((t * 250.0 / 5.0).round() as u16) * 5;
            if value != self.rtt_ms {
                self.rtt_ms = value;
                self.settings_dirty = true;
            }
        }
        y += 42.0;

        // Loss slider (0..10% step 1).
        self.draw_text_at(
            &format!("Simulated loss: {}%", self.loss_pct),
            inner_x,
            y,
            12.0,
            COL_TEXT,
        );
        let loss_track = UiRect::new(inner_x, y + 9.0, inner_w, 16.0);
        self.draw_slider(loss_track, f32::from(self.loss_pct) / 10.0);
        if pointer.pressed && loss_track.contains(pointer.pos) {
            self.slider_drag = Some(SliderId::Loss);
        }
        if self.slider_drag == Some(SliderId::Loss) && pointer.down {
            let t = ((pointer.pos.x - loss_track.x) / loss_track.w).clamp(0.0, 1.0);
            let value = (t * 10.0).round() as u8;
            if value != self.loss_pct {
                self.loss_pct = value;
                self.settings_dirty = true;
            }
        }
        if !pointer.down {
            self.slider_drag = None;
        }
        y += 40.0;

        // Toggles.
        if self.toggle_button(
            pointer,
            UiRect::new(inner_x, y - 10.0, inner_w, 30.0),
            &format!("Lag compensation: {}", on_off(self.lag_comp_enabled)),
            self.lag_comp_enabled,
        ) {
            self.lag_comp_enabled = !self.lag_comp_enabled;
            self.settings_dirty = true;
        }
        y += 34.0;
        if self.toggle_button(
            pointer,
            UiRect::new(inner_x, y - 10.0, inner_w, 30.0),
            &format!("Debug ghost hitboxes: {}", on_off(self.debug_ghosts)),
            self.debug_ghosts,
        ) {
            self.debug_ghosts = !self.debug_ghosts;
        }
        y += 40.0;

        // Action buttons.
        let half = (inner_w - 8.0) / 2.0;
        if self.action_button(
            pointer,
            UiRect::new(inner_x, y - 12.0, half, 32.0),
            "Copy Room Link",
            true,
        ) {
            self.copy_room_link(now_ms);
        }
        if self.action_button(
            pointer,
            UiRect::new(inner_x + half + 8.0, y - 12.0, half, 32.0),
            "Reset Stats",
            false,
        ) {
            self.reset_stats();
            self.show_toast("Stats reset", now_ms);
        }
        y += 40.0;

        // External links (also present as real HTML links under the canvas).
        if self.link_button(
            pointer,
            UiRect::new(inner_x, y - 12.0, 120.0, 22.0),
            "expergis.com",
        ) {
            net::open_url("https://expergis.com");
        }
        if self.link_button(
            pointer,
            UiRect::new(inner_x + 122.0, y - 12.0, inner_w - 122.0, 22.0),
            "GitHub repo",
        ) {
            net::open_url("https://github.com/Expergis/netcode-shooter");
        }
    }

    fn draw_slider(&self, rect: UiRect, t: f32) {
        let cy = rect.y + rect.h / 2.0;
        draw_rectangle(rect.x, cy - 3.0, rect.w, 6.0, rgb(39, 39, 46));
        draw_rectangle(rect.x, cy - 3.0, rect.w * t.clamp(0.0, 1.0), 6.0, COL_GOLD);
        let knob_x = rect.x + rect.w * t.clamp(0.0, 1.0);
        draw_circle(knob_x, cy, 7.0, COL_GOLD);
        draw_circle_lines(knob_x, cy, 7.0, 1.5, COL_PANEL);
    }

    fn toggle_button(&self, pointer: Pointer, rect: UiRect, label: &str, active: bool) -> bool {
        let hover = rect.contains(pointer.pos);
        let fill = if active {
            rgba(212, 175, 55, if hover { 58 } else { 38 })
        } else if hover {
            rgba(63, 63, 70, 200)
        } else {
            rgba(39, 39, 46, 200)
        };
        draw_rectangle(rect.x, rect.y, rect.w, rect.h, fill);
        draw_rectangle_lines(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            1.0,
            if active { COL_GOLD } else { COL_PANEL_EDGE },
        );
        self.draw_text_at(label, rect.x + 10.0, rect.y + 20.0, 12.0, COL_TEXT);
        pointer.pressed && hover
    }

    fn action_button(&self, pointer: Pointer, rect: UiRect, label: &str, primary: bool) -> bool {
        let hover = rect.contains(pointer.pos);
        let fill = if primary {
            if hover {
                rgb(224, 188, 72)
            } else {
                COL_GOLD
            }
        } else if hover {
            rgba(63, 63, 70, 230)
        } else {
            rgba(39, 39, 46, 230)
        };
        draw_rectangle(rect.x, rect.y, rect.w, rect.h, fill);
        draw_rectangle_lines(rect.x, rect.y, rect.w, rect.h, 1.0, COL_PANEL_EDGE);
        let size = 12.0;
        let dim = measure_text(label, Some(&self.font), size as u16, 1.0);
        self.draw_text_at(
            label,
            rect.x + (rect.w - dim.width) / 2.0,
            rect.y + 21.0,
            size,
            if primary { COL_BG } else { COL_TEXT },
        );
        pointer.pressed && hover
    }

    fn link_button(&self, pointer: Pointer, rect: UiRect, label: &str) -> bool {
        let hover = rect.contains(pointer.pos);
        let color = if hover { COL_GOLD } else { COL_MUTED };
        self.draw_text_at(label, rect.x, rect.y + 16.0, 11.0, color);
        let dim = measure_text(label, Some(&self.font), 11, 1.0);
        if hover {
            draw_line(rect.x, rect.y + 19.0, rect.x + dim.width, rect.y + 19.0, 1.0, color);
        }
        pointer.pressed && hover
    }

    fn draw_connection_overlay(&mut self, pointer: Pointer) {
        let overlay = rgba(9, 9, 11, 185);
        draw_rectangle(0.0, 0.0, screen_width(), screen_height(), overlay);

        let box_w = (screen_width() - 48.0).min(520.0);
        let box_h = 190.0;
        let x = screen_width() / 2.0 - box_w / 2.0;
        let y = screen_height() / 2.0 - box_h / 2.0;
        draw_rectangle(x, y, box_w, box_h, COL_PANEL);
        draw_rectangle_lines(x, y, box_w, box_h, 1.0, COL_GOLD);

        match &self.phase {
            Phase::Connecting => {
                let label = "CONNECTING TO ARENA...";
                let dim = measure_text(label, Some(&self.font), 18, 1.0);
                self.draw_text_at(
                    label,
                    screen_width() / 2.0 - dim.width / 2.0,
                    y + 90.0,
                    18.0,
                    COL_GOLD,
                );
            }
            Phase::Disconnected(reason) => {
                let title = "DISCONNECTED";
                let dim = measure_text(title, Some(&self.font), 20, 1.0);
                self.draw_text_at(
                    title,
                    screen_width() / 2.0 - dim.width / 2.0,
                    y + 46.0,
                    20.0,
                    COL_GOLD,
                );
                self.draw_wrapped_text(reason, x + 24.0, y + 78.0, box_w - 48.0, 13.0, COL_TEXT);

                let button = self.reconnect_rect();
                let hover = button.contains(pointer.pos);
                draw_rectangle(
                    button.x,
                    button.y,
                    button.w,
                    button.h,
                    if hover { rgb(224, 188, 72) } else { COL_GOLD },
                );
                let label = "Reconnect";
                let dim = measure_text(label, Some(&self.font), 15, 1.0);
                self.draw_text_at(
                    label,
                    button.x + (button.w - dim.width) / 2.0,
                    button.y + 27.0,
                    15.0,
                    COL_BG,
                );
                if pointer.pressed && hover {
                    let room = self.room_id.clone().or_else(|| self.room_request.clone());
                    self.connect(room);
                }
            }
            Phase::Connected => {}
        }
    }

    fn draw_wrapped_text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        max_width: f32,
        size: f32,
        color: Color,
    ) {
        let mut line = String::new();
        let mut line_y = y;
        for word in text.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_owned()
            } else {
                format!("{line} {word}")
            };
            if !line.is_empty()
                && measure_text(&candidate, Some(&self.font), size as u16, 1.0).width > max_width
            {
                self.draw_text_at(&line, x, line_y, size, color);
                line_y += size + 6.0;
                line = word.to_owned();
            } else {
                line = candidate;
            }
        }
        if !line.is_empty() {
            self.draw_text_at(&line, x, line_y, size, color);
        }
    }
}

fn is_local_shot(shooter_id: u32, player_id: Option<u32>) -> bool {
    shooter_id == LEGACY_SHOT_SHOOTER_ID || Some(shooter_id) == player_id
}

fn on_off(value: bool) -> &'static str {
    if value {
        "ON"
    } else {
        "OFF"
    }
}

fn draw_dashed_segment(
    from: Vec2,
    to: Vec2,
    dash_px: f32,
    gap_px: f32,
    width: f32,
    color: Color,
) {
    let delta = to - from;
    let length = delta.length();
    if length <= 1e-4 {
        return;
    }
    let dir = delta / length;
    let mut start = 0.0;
    while start < length {
        let end = (start + dash_px).min(length);
        let a = from + dir * start;
        let b = from + dir * end;
        draw_line(a.x, a.y, b.x, b.y, width, color);
        start += dash_px + gap_px;
    }
}

fn draw_dashed_circle(center: Vec2, radius: f32, color: Color) {
    let segments = 24;
    let step = std::f32::consts::TAU / segments as f32;
    for i in (0..segments).step_by(2) {
        let a0 = i as f32 * step;
        let a1 = a0 + step * 0.9;
        draw_line(
            center.x + a0.cos() * radius,
            center.y + a0.sin() * radius,
            center.x + a1.cos() * radius,
            center.y + a1.sin() * radius,
            2.0,
            color,
        );
    }
}

fn window_config() -> Conf {
    Conf {
        window_title: "netcode-shooter".to_owned(),
        window_width: 1100,
        window_height: 760,
        high_dpi: true,
        ..Default::default()
    }
}

#[macroquad::main(window_config)]
async fn main() {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_target(false)
            .compact()
            .try_init();
    }

    let mut client = GameClient::new();
    #[cfg(not(target_arch = "wasm32"))]
    let mut frame_start = std::time::Instant::now();

    loop {
        if is_key_pressed(KeyCode::Escape) {
            break;
        }

        client.update();
        client.draw();
        next_frame().await;

        // Software OpenGL under WSLg does not honor swap-interval vsync;
        // cap the frame rate on native builds so multiple windows don't
        // busy-spin the CPU and starve the compositor.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let elapsed = frame_start.elapsed();
            if elapsed < FRAME_INTERVAL {
                std::thread::sleep(FRAME_INTERVAL - elapsed);
            }
            frame_start = std::time::Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_vec_approx(actual: Vec2, expected: Vec2) {
        assert!(
            (actual - expected).length() < 1e-4,
            "expected {actual:?} to approximately equal {expected:?}"
        );
    }

    fn shot_event(hit_actual: bool, lag_comp: bool, hit_with_rewind: bool) -> ShotDebugEvent {
        ShotDebugEvent {
            shot_id: 1,
            shooter_id: 1,
            hit_actual,
            hit_with_rewind,
            hit_without_rewind: hit_actual,
            rewind_ms: 64,
            rewind_ticks: 8,
            client_origin: Vec2::new(-2.0, 0.0),
            shot_dir: Vec2::new(1.0, 0.0),
            live_target_pos: Vec2::new(2.0, 1.0),
            rewound_target_pos: Vec2::new(2.0, 0.0),
            target_radius: PLAYER_RADIUS,
            delta_px: 30.0,
            target_id: 2,
            lag_comp_enabled: lag_comp,
        }
    }

    #[test]
    fn ray_to_arena_exit_handles_axis_and_diagonal_rays() {
        assert!((ray_to_arena_exit(Vec2::ZERO, Vec2::new(1.0, 0.0)) - 10.0).abs() < 1e-4);
        assert!((ray_to_arena_exit(Vec2::ZERO, Vec2::new(0.0, -1.0)) - 10.0).abs() < 1e-4);
        let diag = std::f32::consts::FRAC_1_SQRT_2;
        let expected = 10.0 / diag;
        assert!(
            (ray_to_arena_exit(Vec2::ZERO, Vec2::new(diag, diag)) - expected).abs() < 1e-4
        );
        assert_eq!(ray_to_arena_exit(Vec2::ZERO, Vec2::ZERO), 0.0);
    }

    #[test]
    fn legacy_v1_shot_debug_is_treated_as_local() {
        assert!(is_local_shot(LEGACY_SHOT_SHOOTER_ID, Some(1)));
        assert!(is_local_shot(1, Some(1)));
        assert!(!is_local_shot(2, Some(1)));
    }

    #[test]
    fn hit_beam_aims_through_rewound_ghost_or_live_circle() {
        let rewound_hit = shot_event(true, true, true);
        assert_vec_approx(
            shot_beam_endpoint(&rewound_hit),
            rewound_hit.rewound_target_pos,
        );

        let live_hit = shot_event(true, false, true);
        assert_vec_approx(shot_beam_endpoint(&live_hit), live_hit.live_target_pos);
    }

    #[test]
    fn miss_beam_extends_to_arena_boundary_along_shot_direction() {
        let mut miss = shot_event(false, true, false);
        miss.client_origin = Vec2::new(0.0, 0.0);
        miss.shot_dir = Vec2::new(1.0, 0.0);
        assert_vec_approx(
            shot_beam_endpoint(&miss),
            Vec2::new(ARENA_HALF_SIZE, 0.0),
        );
    }
}
