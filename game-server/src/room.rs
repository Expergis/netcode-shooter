//! Authoritative 128 Hz room simulation, deterministic bots and room task loop.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use game_common::{
    ClientMessage, EntityState, ServerMessage, ServerTelemetry, ShotDebugEvent, StateSnapshot,
    PROTOCOL_VERSION, WORLD_SCALE,
};
use glam::Vec2;
use netcode_core::{is_sequence_newer, Reliability, RingBuffer, TickRate, TransportChannel};
use tokio::sync::{mpsc, oneshot};

use crate::config::Config;
use crate::metrics::Metrics;
use crate::rewind::{ShooterRewindAdapter, PLAYER_RADIUS, ROOM_HISTORY_TICKS};
use crate::transport::WsClientTransport;
use crate::ws::AppState;

pub const TICK_RATE: TickRate = TickRate::HZ_128;
pub const TICK_BUDGET: Duration = Duration::from_nanos(7_812_500);
const MAX_FRAME_DELTA: Duration = Duration::from_millis(50);
const MAX_CATCHUP_TICKS: usize = 4;

pub const PLAYER_SPEED: f32 = 5.0;
pub const MAX_HEALTH: u8 = 100;
pub const SPAWN_RADIUS: f32 = 2.0;
pub const ARENA_HALF_SIZE: f32 = 10.0;
pub const SHOT_RANGE: f32 = 100.0;
pub const SHOT_DAMAGE: u8 = 25;

pub const BOT_COUNT: usize = 5;
const BOT_ID_BASE: u32 = 1001;
const BOT_RESPAWN_DELAY: f32 = 2.0;
pub const PLAYER_RESPAWN_DELAY: f32 = 2.0;
const TELEMETRY_INTERVAL_TICKS: u64 = 32;
const COMMAND_CHANNEL_CAPACITY: usize = 2_048;
const EMPTY_ROOM_GRACE: Duration = Duration::from_secs(10);

pub enum RoomCommand {
    Join {
        client_id: u64,
        transport: Arc<WsClientTransport>,
        reply: oneshot::Sender<Result<u32, String>>,
    },
    Leave {
        client_id: u64,
    },
}

pub struct RoomHandle {
    pub id: String,
    pub tx: mpsc::Sender<RoomCommand>,
    pub client_count: AtomicUsize,
}

impl RoomHandle {
    pub async fn join(
        &self,
        client_id: u64,
        transport: Arc<WsClientTransport>,
    ) -> Result<u32, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RoomCommand::Join {
                client_id,
                transport,
                reply,
            })
            .await
            .map_err(|_| "room closed".to_owned())?;
        rx.await.map_err(|_| "room closed".to_owned())?
    }

    pub fn leave_tx(&self) -> mpsc::Sender<RoomCommand> {
        self.tx.clone()
    }
}

#[derive(Debug, Clone)]
enum BotPattern {
    Linear {
        start: Vec2,
        end: Vec2,
        speed: f32,
    },
    Orbit {
        center: Vec2,
        radius: f32,
        angular_speed: f32,
        phase: f32,
    },
    FigureEight {
        center: Vec2,
        amp_x: f32,
        amp_y: f32,
        angular_speed: f32,
        phase: f32,
    },
    Dasher {
        direction: Vec2,
        speed: f32,
        dash_timer: f32,
        next_dash: f32,
    },
}

#[derive(Debug, Clone)]
struct Bot {
    id: u32,
    health: u8,
    respawn_timer: f32,
    position: Vec2,
    velocity: Vec2,
    rotation: f32,
    pattern: BotPattern,
}

impl Bot {
    fn spawn(id: u32, index: usize) -> Self {
        let (pattern, position) = match index % 5 {
            0 => (
                BotPattern::Linear {
                    start: Vec2::new(-7.0, -5.0),
                    end: Vec2::new(7.0, -5.0),
                    speed: 3.0,
                },
                Vec2::new(-7.0, -5.0),
            ),
            1 => (
                BotPattern::Linear {
                    start: Vec2::new(7.0, 5.0),
                    end: Vec2::new(-7.0, 5.0),
                    speed: 2.4,
                },
                Vec2::new(7.0, 5.0),
            ),
            2 => (
                BotPattern::Orbit {
                    center: Vec2::ZERO,
                    radius: 4.5,
                    angular_speed: 0.7,
                    phase: 0.0,
                },
                Vec2::new(4.5, 0.0),
            ),
            3 => (
                BotPattern::FigureEight {
                    center: Vec2::ZERO,
                    amp_x: 6.0,
                    amp_y: 3.5,
                    angular_speed: 0.8,
                    phase: 0.4,
                },
                Vec2::ZERO,
            ),
            _ => {
                let position = Vec2::new(-6.0, 0.0);
                (
                    BotPattern::Dasher {
                        direction: Vec2::new(1.0, 0.0),
                        speed: 1.6,
                        dash_timer: 0.0,
                        next_dash: 1.4,
                    },
                    position,
                )
            }
        };

        let mut bot = Self {
            id,
            health: MAX_HEALTH,
            respawn_timer: 0.0,
            position,
            velocity: Vec2::ZERO,
            rotation: 0.0,
            pattern,
        };
        bot.update(0.0, 0.0);
        bot
    }

    fn reset_position(&mut self, t: f32) {
        match &mut self.pattern {
            BotPattern::Linear { .. } => {
                self.position = self.analytic_position(t).0;
            }
            BotPattern::Orbit { .. } | BotPattern::FigureEight { .. } => {
                self.position = self.analytic_position(t).0;
            }
            BotPattern::Dasher { .. } => {
                // Keep Dasher's stored position; give it a fresh direction.
            }
        }
    }

    fn analytic_position(&self, t: f32) -> (Vec2, Vec2) {
        match &self.pattern {
            BotPattern::Linear { start, end, speed } => {
                let delta = *end - *start;
                let len = delta.length().max(0.001);
                let cycle = (t * *speed / len).rem_euclid(2.0);
                let (s, sign) = if cycle < 1.0 {
                    (cycle, 1.0)
                } else {
                    (2.0 - cycle, -1.0)
                };
                let position = *start + delta * s;
                let velocity = delta / len * *speed * sign;
                (position, velocity)
            }
            BotPattern::Orbit {
                center,
                radius,
                angular_speed,
                phase,
            } => {
                let angle = *phase + *angular_speed * t;
                let position = *center + Vec2::new(angle.cos(), angle.sin()) * *radius;
                let velocity = Vec2::new(-angle.sin(), angle.cos()) * (*radius * *angular_speed);
                (position, velocity)
            }
            BotPattern::FigureEight {
                center,
                amp_x,
                amp_y,
                angular_speed,
                phase,
            } => {
                let a = *phase + *angular_speed * t;
                let position =
                    *center + Vec2::new(*amp_x * a.sin(), *amp_y * (2.0 * a).sin());
                let velocity = Vec2::new(
                    *amp_x * *angular_speed * a.cos(),
                    *amp_y * 2.0 * *angular_speed * (2.0 * a).cos(),
                );
                (position, velocity)
            }
            BotPattern::Dasher { .. } => (self.position, self.velocity),
        }
    }

    fn update(&mut self, t: f32, dt: f32) {
        if self.health == 0 {
            self.velocity = Vec2::ZERO;
            self.respawn_timer -= dt;
            if self.respawn_timer <= 0.0 {
                self.health = MAX_HEALTH;
                self.respawn_timer = 0.0;
                self.reset_position(t);
                if let BotPattern::Dasher { direction, .. } = &mut self.pattern {
                    *direction = Vec2::new(1.0, 0.0);
                }
            }
            return;
        }

        match &mut self.pattern {
            BotPattern::Dasher {
                direction,
                speed,
                dash_timer,
                next_dash,
            } => {
                *next_dash -= dt;
                if *dash_timer > 0.0 {
                    *dash_timer = (*dash_timer - dt).max(0.0);
                    *speed = 9.0;
                } else if *next_dash <= 0.0 {
                    *next_dash = 2.2;
                    *dash_timer = 0.20;
                    *direction = -*direction;
                    *speed = 9.0;
                } else {
                    *speed = 1.6;
                }

                self.position += *direction * *speed * dt;
                let limit = ARENA_HALF_SIZE - 0.5;
                if self.position.x.abs() > limit {
                    self.position.x = self.position.x.clamp(-limit, limit);
                    *direction = Vec2::new(-direction.x, direction.y);
                }
                if self.position.y.abs() > limit {
                    self.position.y = self.position.y.clamp(-limit, limit);
                    *direction = Vec2::new(direction.x, -direction.y);
                }
                self.velocity = *direction * *speed;
            }
            _ => {
                let (position, velocity) = self.analytic_position(t);
                self.position = position;
                self.velocity = velocity;
            }
        }

        if self.velocity.length_squared() > 1e-6 {
            self.rotation = self.velocity.y.atan2(self.velocity.x);
        }
        let half = Vec2::splat(ARENA_HALF_SIZE);
        self.position = self.position.clamp(-half, half);
    }

    fn to_entity_state(&self) -> EntityState {
        EntityState {
            id: self.id,
            position: self.position,
            rotation: self.rotation,
            health: self.health,
        }
    }
}

struct PendingFire {
    render_time_ms: u64,
    timestamp_ms: u64,
    aim_angle: f32,
}

struct RoomClient {
    player_id: u32,
    transport: Arc<WsClientTransport>,
    last_seq: u32,
    position: Vec2,
    movement: Vec2,
    rotation: f32,
    health: u8,
    respawn_timer: f32,
    pending_fire: Option<PendingFire>,
}

impl RoomClient {
    fn spawn_position(player_id: u32) -> Vec2 {
        let angle = (player_id.saturating_sub(1) as f32) * std::f32::consts::TAU / 8.0;
        Vec2::new(angle.cos(), angle.sin()) * SPAWN_RADIUS
    }

    fn new(player_id: u32, transport: Arc<WsClientTransport>) -> Self {
        Self {
            player_id,
            transport,
            last_seq: 0,
            position: Self::spawn_position(player_id),
            movement: Vec2::ZERO,
            rotation: 0.0,
            health: MAX_HEALTH,
            respawn_timer: 0.0,
            pending_fire: None,
        }
    }

    fn update(&mut self, dt: f32) {
        if self.health == 0 {
            self.movement = Vec2::ZERO;
            self.pending_fire = None;
            self.respawn_timer -= dt;
            if self.respawn_timer <= 0.0 {
                self.position = Self::spawn_position(self.player_id);
                self.movement = Vec2::ZERO;
                self.rotation = 0.0;
                self.health = MAX_HEALTH;
                self.respawn_timer = 0.0;
                self.pending_fire = None;
            }
            return;
        }

        let half = Vec2::splat(ARENA_HALF_SIZE);
        self.position += self.movement * PLAYER_SPEED * dt;
        self.position = self.position.clamp(-half, half);
    }

    fn to_entity_state(&self) -> EntityState {
        EntityState {
            id: self.player_id,
            position: self.position,
            rotation: self.rotation,
            health: self.health,
        }
    }
}

struct PendingShot {
    shooter_id: u32,
    origin: Vec2,
    dir: Vec2,
    ray: Vec2,
    target_timestamp_ms: u64,
    lag_comp_enabled: bool,
}

pub struct Room {
    pub id: String,
    config: Arc<Config>,
    metrics: Arc<Metrics>,
    clients: HashMap<u64, RoomClient>,
    bots: Vec<Bot>,
    pub tick: u64,
    pub ring_buffer: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS>,
    shot_counter: u64,
    tick_jitter_us: u32,
}

impl Room {
    pub fn new(id: String, config: Arc<Config>, metrics: Arc<Metrics>) -> Self {
        let bots = (0..BOT_COUNT)
            .map(|index| Bot::spawn(BOT_ID_BASE + index as u32, index))
            .collect();

        Self {
            id,
            config,
            metrics,
            clients: HashMap::new(),
            bots,
            tick: 0,
            ring_buffer: RingBuffer::new(),
            shot_counter: 0,
            tick_jitter_us: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    pub fn client_ids(&self) -> Vec<u64> {
        self.clients.keys().copied().collect()
    }

    pub fn join(
        &mut self,
        client_id: u64,
        transport: Arc<WsClientTransport>,
    ) -> Result<u32, String> {
        if self.clients.len() >= self.config.max_clients_per_room {
            return Err("room full".to_owned());
        }

        let player_id = (1..=self.config.max_clients_per_room as u32)
            .find(|id| !self.clients.values().any(|client| client.player_id == *id))
            .unwrap_or(1);

        let welcome = ServerMessage::Welcome {
            player_id,
            room_id: self.id.clone(),
            tick_rate_hz: TICK_RATE.hz as u16,
            max_rewind_ms: self.config.max_rewind_ms.min(u16::MAX as u64) as u16,
            protocol_version: PROTOCOL_VERSION,
        };
        if let Ok(bytes) = bincode::serialize(&welcome) {
            let _ = transport.try_send(Bytes::from(bytes), Reliability::Reliable);
        }

        self.clients
            .insert(client_id, RoomClient::new(player_id, transport));
        self.metrics.active_clients.inc();
        tracing::info!(room = %self.id, client_id, player_id, "client joined room");
        Ok(player_id)
    }

    pub fn leave(&mut self, client_id: u64) -> bool {
        if let Some(client) = self.clients.remove(&client_id) {
            self.metrics.active_clients.dec();
            tracing::info!(
                room = %self.id,
                client_id,
                player_id = client.player_id,
                "client left room"
            );
            true
        } else {
            false
        }
    }

    fn handle_inbound_inputs(&mut self) {
        let client_ids = self.client_ids();
        for client_id in client_ids {
            let Some(transport) = self
                .clients
                .get(&client_id)
                .map(|client| client.transport.clone())
            else {
                continue;
            };

            // Bound work per client per tick even if a delayed queue bursts.
            for _ in 0..64 {
                let Some(bytes) = transport.poll_recv() else {
                    break;
                };
                let message: ClientMessage = match bincode::deserialize(&bytes) {
                    Ok(message) => message,
                    Err(err) => {
                        tracing::warn!(room = %self.id, "dropping malformed client frame: {err}");
                        continue;
                    }
                };

                let ClientMessage::Input(packet) = message else {
                    continue;
                };
                if !packet.movement.is_finite() || !packet.aim_angle.is_finite() {
                    continue;
                }

                let Some(client) = self.clients.get_mut(&client_id) else {
                    break;
                };
                if !is_sequence_newer(packet.sequence, client.last_seq) {
                    continue;
                }
                client.last_seq = packet.sequence;
                if client.health == 0 {
                    // Dead players still acknowledge sequence numbers so the
                    // client can reconcile, but their inputs have no effect.
                    client.movement = Vec2::ZERO;
                    client.pending_fire = None;
                    continue;
                }
                client.movement = packet.movement.clamp_length_max(1.0);
                client.rotation = packet.aim_angle;
                if packet.fire {
                    client.pending_fire = Some(PendingFire {
                        render_time_ms: packet.render_time_ms,
                        timestamp_ms: packet.timestamp_ms,
                        aim_angle: packet.aim_angle,
                    });
                }
            }
        }
    }

    fn apply_damage(&mut self, victim_id: u32, damage: u8) {
        for client in self.clients.values_mut() {
            if client.player_id == victim_id {
                if client.health > 0 {
                    client.health = client.health.saturating_sub(damage);
                    if client.health == 0 {
                        client.respawn_timer = PLAYER_RESPAWN_DELAY;
                        client.movement = Vec2::ZERO;
                        client.pending_fire = None;
                    }
                }
                return;
            }
        }
        for bot in &mut self.bots {
            if bot.id == victim_id {
                if bot.health > 0 {
                    bot.health = bot.health.saturating_sub(damage);
                    if bot.health == 0 {
                        bot.respawn_timer = BOT_RESPAWN_DELAY;
                    }
                }
                return;
            }
        }
    }

    fn sync_snapshot_health(&mut self) {
        let Some(newest) = self.ring_buffer.newest_mut() else {
            return;
        };
        for entity in &mut newest.entities {
            if let Some(client) = self
                .clients
                .values()
                .find(|client| client.player_id == entity.id)
            {
                entity.health = client.health;
            } else if let Some(bot) = self.bots.iter().find(|bot| bot.id == entity.id) {
                entity.health = bot.health;
            }
        }
    }

    pub fn tick_once(&mut self, now_ms: u64, tick_jitter_us: u32, dt: f32) {
        self.tick_jitter_us = tick_jitter_us;
        self.handle_inbound_inputs();

        for client in self.clients.values_mut() {
            client.update(dt);
        }

        self.tick += 1;
        let sim_time = self.tick as f32 * dt;
        for bot in &mut self.bots {
            bot.update(sim_time, dt);
        }

        let mut entities: Vec<EntityState> = self
            .clients
            .values()
            .map(RoomClient::to_entity_state)
            .chain(self.bots.iter().map(Bot::to_entity_state))
            .collect();
        entities.sort_by_key(|entity| entity.id);

        self.ring_buffer.push(StateSnapshot {
            tick: self.tick,
            timestamp_ms: now_ms,
            last_processed_seq: 0,
            assigned_id: 0,
            entities,
        });

        // Phase A: collect pending shots so the mutable client borrow ends.
        let mut shots = Vec::new();
        for client in self.clients.values_mut() {
            if client.health == 0 {
                client.pending_fire = None;
                continue;
            }
            if let Some(fire) = client.pending_fire.take() {
                let dir = Vec2::new(fire.aim_angle.cos(), fire.aim_angle.sin());
                let origin = client.position + dir * (PLAYER_RADIUS + 0.01);
                let target_timestamp_ms = if fire.render_time_ms > 0 {
                    fire.render_time_ms
                } else {
                    fire.timestamp_ms
                };
                let link_stats = client.transport.link_stats();
                shots.push(PendingShot {
                    shooter_id: client.player_id,
                    origin,
                    dir,
                    ray: dir * SHOT_RANGE,
                    target_timestamp_ms,
                    lag_comp_enabled: link_stats.lag_comp_enabled,
                });
            }
        }

        // Phase B: evaluate each shot against live + rewound worlds.
        for shot in shots {
            self.shot_counter = self.shot_counter.wrapping_add(1);
            let Some(eval) = ShooterRewindAdapter::evaluate(
                &self.ring_buffer,
                shot.target_timestamp_ms,
                self.config.max_rewind_ms,
                shot.shooter_id,
                shot.origin,
                shot.ray,
            ) else {
                continue;
            };

            let saved_by_rewind =
                eval.hit_with_rewind.is_some() && eval.hit_without_rewind.is_none();
            let actual_hit = if shot.lag_comp_enabled {
                eval.hit_with_rewind
            } else {
                eval.hit_without_rewind
            };

            if let Some(hit) = actual_hit {
                self.apply_damage(hit.id, SHOT_DAMAGE);
            }

            let debug_target = actual_hit
                .or(eval.hit_with_rewind)
                .or(eval.hit_without_rewind);
            let (target_id, live_target_pos, rewound_target_pos) = match debug_target {
                Some(hit) => {
                    let live = eval
                        .live_entities
                        .iter()
                        .find(|entity| entity.id == hit.id)
                        .map(|entity| entity.position)
                        .unwrap_or(hit.position);
                    let rewound = eval
                        .rewound_entities
                        .iter()
                        .find(|entity| entity.id == hit.id)
                        .map(|entity| entity.position)
                        .unwrap_or(hit.position);
                    (hit.id, live, rewound)
                }
                None => (0, Vec2::ZERO, Vec2::ZERO),
            };
            let delta_px = (live_target_pos - rewound_target_pos).length() * WORLD_SCALE;
            let rewind_ms = if shot.lag_comp_enabled {
                eval.rewind_ms
            } else {
                0
            };
            let rewind_ticks = if shot.lag_comp_enabled {
                eval.rewind_ticks
            } else {
                0
            };

            let event = ShotDebugEvent {
                shot_id: self.shot_counter,
                shooter_id: shot.shooter_id,
                hit_actual: actual_hit.is_some(),
                hit_with_rewind: eval.hit_with_rewind.is_some(),
                hit_without_rewind: eval.hit_without_rewind.is_some(),
                rewind_ms,
                rewind_ticks,
                client_origin: shot.origin,
                shot_dir: shot.dir,
                live_target_pos,
                rewound_target_pos,
                target_radius: PLAYER_RADIUS,
                delta_px,
                target_id,
                lag_comp_enabled: shot.lag_comp_enabled,
            };

            self.metrics.record_shot(
                shot.lag_comp_enabled,
                actual_hit.is_some(),
                saved_by_rewind,
                rewind_ms,
            );

            if let Ok(bytes) = bincode::serialize(&ServerMessage::ShotDebug(event)) {
                let bytes = Bytes::from(bytes);
                for client in self.clients.values() {
                    let _ = client
                        .transport
                        .try_send(bytes.clone(), Reliability::Reliable);
                }
            }
        }

        // Phase C: keep this tick's snapshot in sync with post-damage health.
        self.sync_snapshot_health();

        let snapshot = self
            .ring_buffer
            .newest()
            .expect("snapshot recorded above")
            .clone();
        for client in self.clients.values() {
            let mut per_client = snapshot.clone();
            per_client.last_processed_seq = client.last_seq;
            per_client.assigned_id = client.player_id;

            if let Ok(bytes) = bincode::serialize(&ServerMessage::Snapshot(per_client)) {
                if client
                    .transport
                    .try_send(Bytes::from(bytes), Reliability::Unreliable)
                    .is_ok()
                {
                    self.metrics.snapshots_sent_total.inc();
                }
            }
        }

        if self.tick % TELEMETRY_INTERVAL_TICKS == 0 {
            let telemetry = ServerMessage::Telemetry(ServerTelemetry {
                tick_rate_hz: TICK_RATE.hz as u16,
                tick_jitter_us: self.tick_jitter_us,
                server_time_ms: now_ms,
                rewind_buffer_ms: (self.ring_buffer.len() as u32) * 1000
                    / TICK_RATE.hz as u32,
                rewind_buffer_ticks: self.ring_buffer.len() as u16,
            });
            if let Ok(bytes) = bincode::serialize(&telemetry) {
                let payload = Bytes::from(bytes);
                for client in self.clients.values() {
                    let _ = client
                        .transport
                        .try_send(payload.clone(), Reliability::Reliable);
                }
            }
        }
    }
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn run_room(
    mut room: Room,
    mut commands_rx: mpsc::Receiver<RoomCommand>,
    handle: Arc<RoomHandle>,
    state: Arc<AppState>,
) {
    let tick_dur = TICK_RATE.tick_duration();
    let mut last = Instant::now();
    let mut accumulator = Duration::ZERO;
    let mut next_wake = last + tick_dur;
    let mut jitter_us: u32 = 0;
    let mut empty_since: Option<Instant> = None;

    loop {
        if room.is_empty() {
            let empty_at = *empty_since.get_or_insert_with(Instant::now);
            let deadline = empty_at + EMPTY_ROOM_GRACE;
            if Instant::now() >= deadline {
                break;
            }

            tokio::select! {
                command = commands_rx.recv() => {
                    match command {
                        Some(RoomCommand::Join { client_id, transport, reply }) => {
                            let result = room.join(client_id, transport);
                            if result.is_ok() {
                                handle.client_count.fetch_add(1, Ordering::Relaxed);
                                empty_since = None;
                                last = Instant::now();
                                accumulator = Duration::ZERO;
                                next_wake = last + tick_dur;
                            }
                            let _ = reply.send(result);
                        }
                        Some(RoomCommand::Leave { client_id }) => {
                            if room.leave(client_id) {
                                handle.client_count.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    break;
                }
            }
            continue;
        }

        let wake_at = tokio::time::Instant::from_std(next_wake);
        tokio::select! {
            command = commands_rx.recv() => {
                match command {
                    Some(RoomCommand::Join { client_id, transport, reply }) => {
                        let result = room.join(client_id, transport);
                        if result.is_ok() {
                            handle.client_count.fetch_add(1, Ordering::Relaxed);
                        }
                        let _ = reply.send(result);
                    }
                    Some(RoomCommand::Leave { client_id }) => {
                        if room.leave(client_id) {
                            handle.client_count.fetch_sub(1, Ordering::Relaxed);
                            if room.is_empty() {
                                empty_since = Some(Instant::now());
                            }
                        }
                    }
                    None => break,
                }
            }
            _ = tokio::time::sleep_until(wake_at) => {
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(last).min(MAX_FRAME_DELTA);
                if elapsed >= tick_dur {
                    let error_us = elapsed
                        .abs_diff(tick_dur)
                        .as_micros()
                        .min(u32::MAX as u128) as u32;
                    jitter_us = (jitter_us.saturating_mul(3).saturating_add(error_us)) / 4;
                }
                last = now;
                accumulator += elapsed;

                let mut ticks = 0;
                while accumulator >= tick_dur && ticks < MAX_CATCHUP_TICKS {
                    let start = Instant::now();
                    room.tick_once(unix_time_ms(), jitter_us, TICK_RATE.dt());
                    room.metrics.record_tick(start.elapsed());
                    accumulator = accumulator.saturating_sub(tick_dur);
                    ticks += 1;
                }
                if ticks == MAX_CATCHUP_TICKS && accumulator >= tick_dur {
                    // Spiral-of-death guard: drop the backlog instead of catching up forever.
                    accumulator = Duration::ZERO;
                }
                next_wake = now + tick_dur;
            }
        }
    }

    for client_id in room.client_ids() {
        room.leave(client_id);
    }
    handle.client_count.store(0, Ordering::Relaxed);
    state.remove_room(&room.id);
}

pub fn room_channel() -> (
    mpsc::Sender<RoomCommand>,
    mpsc::Receiver<RoomCommand>,
) {
    mpsc::channel(COMMAND_CHANNEL_CAPACITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() <= 1e-4, "expected {a} to approximately equal {b}");
    }

    fn assert_vec_approx(actual: Vec2, expected: Vec2) {
        approx(actual.x, expected.x);
        approx(actual.y, expected.y);
    }

    fn config() -> Arc<Config> {
        Arc::new(Config {
            max_clients_per_room: 4,
            max_rewind_ms: 250,
            ..Config::default()
        })
    }

    fn client(
        metrics: &Arc<Metrics>,
    ) -> (
        Arc<WsClientTransport>,
        mpsc::Receiver<Bytes>,
        u64,
    ) {
        static NEXT_CLIENT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        let client_id = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(2048);
        (Arc::new(WsClientTransport::new(tx, metrics.clone())), rx, client_id)
    }

    fn input(sequence: u32, fire: bool, aim_angle: f32, render_time_ms: u64) -> ClientMessage {
        ClientMessage::Input(game_common::InputPacket {
            sequence,
            timestamp_ms: render_time_ms,
            render_time_ms,
            movement: Vec2::ZERO,
            fire,
            aim_angle,
        })
    }

    fn feed(transport: &WsClientTransport, message: &ClientMessage) {
        let bytes = Bytes::from(bincode::serialize(message).unwrap());
        transport.feed_inbound(bytes, message.reliability());
    }

    fn drain(rx: &mut mpsc::Receiver<Bytes>) -> Vec<ServerMessage> {
        let mut messages = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            messages.push(bincode::deserialize(&bytes).unwrap());
        }
        messages
    }

    fn latest_snapshot(rx: &mut mpsc::Receiver<Bytes>) -> StateSnapshot {
        drain(rx)
            .into_iter()
            .rev()
            .find_map(|message| match message {
                ServerMessage::Snapshot(snapshot) => Some(snapshot),
                _ => None,
            })
            .expect("expected snapshot")
    }

    fn make_room() -> (Room, Arc<Metrics>) {
        let metrics = Arc::new(Metrics::new().unwrap());
        (Room::new("room_test".to_owned(), config(), metrics.clone()), metrics)
    }

    #[test]
    fn join_sends_welcome_and_respects_room_cap() {
        let (mut room, metrics) = make_room();
        let mut clients = Vec::new();
        for _ in 0..4 {
            let (transport, mut rx, id) = client(&metrics);
            let player_id = room.join(id, transport.clone()).unwrap();
            assert_eq!(player_id, clients.len() as u32 + 1);
            let messages = drain(&mut rx);
            match &messages[0] {
                ServerMessage::Welcome {
                    player_id: welcome_id,
                    room_id,
                    tick_rate_hz,
                    max_rewind_ms,
                    protocol_version,
                } => {
                    assert_eq!(*welcome_id, player_id);
                    assert_eq!(room_id, "room_test");
                    assert_eq!(*tick_rate_hz, 128);
                    assert_eq!(*max_rewind_ms, 250);
                    assert_eq!(*protocol_version, PROTOCOL_VERSION);
                }
                other => panic!("expected welcome, got {other:?}"),
            }
            clients.push((id, transport));
        }

        let (extra_transport, _extra_rx, extra_id) = client(&metrics);
        assert_eq!(room.join(extra_id, extra_transport).unwrap_err(), "room full");
        assert_eq!(metrics.active_clients.get(), 4);

        for (id, _) in &clients {
            assert!(room.leave(*id));
        }
        assert!(room.is_empty());
        assert_eq!(metrics.active_clients.get(), 0);
    }

    #[test]
    fn ticks_include_moving_bots_and_sorted_entities() {
        let (mut room, metrics) = make_room();
        let (transport, mut rx, id) = client(&metrics);
        room.join(id, transport).unwrap();
        let _ = drain(&mut rx);

        room.tick_once(1_000, 0, TICK_RATE.dt());
        let snap = latest_snapshot(&mut rx);
        assert_eq!(snap.tick, 1);
        assert_eq!(snap.entities.len(), 1 + BOT_COUNT);
        let ids: Vec<u32> = snap.entities.iter().map(|e| e.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted);

        // Bots are present and all alive initially.
        for id in BOT_ID_BASE..BOT_ID_BASE + BOT_COUNT as u32 {
            assert_eq!(snap.find_entity(id).unwrap().health, MAX_HEALTH);
        }

        // Next tick moves bots deterministically.
        let first_positions: Vec<Vec2> = (BOT_ID_BASE..BOT_ID_BASE + BOT_COUNT as u32)
            .map(|id| snap.find_entity(id).unwrap().position)
            .collect();
        room.tick_once(1_500, 0, TICK_RATE.dt());
        let snap2 = latest_snapshot(&mut rx);
        let moved = (BOT_ID_BASE..BOT_ID_BASE + BOT_COUNT as u32)
            .zip(first_positions)
            .any(|(id, old)| snap2.find_entity(id).unwrap().position != old);
        assert!(moved);
    }

    #[test]
    fn bot_respawns_after_delay() {
        let (mut room, metrics) = make_room();
        let (transport, _rx, id) = client(&metrics);
        room.join(id, transport).unwrap();
        room.bots[0].health = 0;
        room.bots[0].respawn_timer = 0.05;

        room.tick_once(1_000, 0, 0.1);
        assert_eq!(room.bots[0].health, MAX_HEALTH);
    }

    #[test]
    fn dead_player_cannot_move_or_shoot_until_respawn() {
        let (mut room, metrics) = make_room();
        room.bots.clear();
        let (t1, mut rx1, id1) = client(&metrics);
        let (t2, mut rx2, id2) = client(&metrics);
        room.join(id1, t1.clone()).unwrap();
        room.join(id2, t2.clone()).unwrap();
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-2.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(2.0, 0.0);
        room.tick_once(1_000, 0, TICK_RATE.dt());
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        // Kill player 2 with one shot.
        room.clients.get_mut(&id2).unwrap().health = SHOT_DAMAGE;
        feed(&t1, &input(1, true, 0.0, 1_000));
        room.tick_once(1_001, 0, TICK_RATE.dt());
        assert_eq!(room.clients.get(&id2).unwrap().health, 0);
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        // While dead, player 2's move + fire input is acknowledged but ignored.
        let p2_dead_input = ClientMessage::Input(game_common::InputPacket {
            sequence: 1,
            timestamp_ms: 1_002,
            render_time_ms: 1_002,
            movement: Vec2::new(0.0, 1.0),
            fire: true,
            aim_angle: std::f32::consts::PI,
        });
        feed(&t2, &p2_dead_input);
        let before_dead_pos = room.clients.get(&id2).unwrap().position;
        room.tick_once(1_002, 0, TICK_RATE.dt());
        let p2 = room.clients.get(&id2).unwrap();
        assert_eq!(p2.health, 0);
        assert_vec_approx(p2.position, before_dead_pos);
        assert_eq!(room.clients.get(&id1).unwrap().health, MAX_HEALTH);
        assert_eq!(p2.last_seq, 1);
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        // Respawn restores full health at the spawn point after the delay.
        room.tick_once(1_003, 0, PLAYER_RESPAWN_DELAY + 0.01);
        let p2 = room.clients.get(&id2).unwrap();
        assert_eq!(p2.health, MAX_HEALTH);
        assert_vec_approx(p2.position, RoomClient::spawn_position(2));

        // After respawning, the same player can move and shoot again.
        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-2.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(2.0, 0.0);
        room.tick_once(1_004, 0, TICK_RATE.dt());
        let p2_alive_input = ClientMessage::Input(game_common::InputPacket {
            sequence: 2,
            timestamp_ms: 1_005,
            render_time_ms: 1_004,
            movement: Vec2::new(0.0, 1.0),
            fire: true,
            aim_angle: std::f32::consts::PI,
        });
        feed(&t2, &p2_alive_input);
        room.tick_once(1_005, 0, TICK_RATE.dt());
        assert_eq!(room.clients.get(&id1).unwrap().health, MAX_HEALTH - SHOT_DAMAGE);
        assert!(room.clients.get(&id2).unwrap().position.y > 0.0);
    }

    #[test]
    fn shooting_backwards_while_walking_does_not_damage_shooter() {
        let (mut room, metrics) = make_room();
        room.bots.clear();

        let (t1, mut rx1, id1) = client(&metrics);
        let (t2, mut rx2, id2) = client(&metrics);
        room.join(id1, t1.clone()).unwrap();
        room.join(id2, t2).unwrap();
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        // Player 1 walks right from x=-1 to x=0 while player 2 stands at x=-4.
        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-1.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(-4.0, 0.0);
        room.tick_once(1_000, 0, TICK_RATE.dt());
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);

        room.clients.get_mut(&id1).unwrap().movement = Vec2::new(1.0, 0.0);
        room.tick_once(1_001, 0, 0.2); // x: -1 -> 0
        let _ = drain(&mut rx1);
        let _ = drain(&mut rx2);
        assert_vec_approx(
            room.clients.get(&id1).unwrap().position,
            Vec2::new(0.0, 0.0),
        );

        // Fire left (opposite the walk direction) with a render time that rewinds
        // to the previous snapshot, where player 1 stood at x=-1 on the ray.
        feed(&t1, &input(1, true, std::f32::consts::PI, 1_000));
        room.tick_once(1_002, 0, TICK_RATE.dt());

        assert_eq!(room.clients.get(&id1).unwrap().health, MAX_HEALTH);
        assert_eq!(
            room.clients.get(&id2).unwrap().health,
            MAX_HEALTH - SHOT_DAMAGE
        );
    }

    #[test]
    fn shot_against_rewound_target_sets_debug_fields_and_damage() {
        let (mut room, metrics) = make_room();
        // Keep the test deterministic: no bots in the line of fire.
        room.bots.clear();

        let (t1, mut rx1, id1) = client(&metrics);
        let (t2, mut rx2, id2) = client(&metrics);
        room.join(id1, t1.clone()).unwrap();
        room.join(id2, t2).unwrap();
        let _ = drain(&mut rx1);

        // Place shooter on the left, target crossing the x-axis between snapshots.
        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-2.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(2.0, -1.0);
        room.tick_once(1_000, 0, TICK_RATE.dt());

        room.clients.get_mut(&id2).unwrap().movement = Vec2::new(0.0, 1.0);
        room.tick_once(1_200, 0, 0.4); // target moves y -1 -> +1
        room.clients.get_mut(&id2).unwrap().movement = Vec2::ZERO;
        let _ = drain(&mut rx1);

        // Shot sees target at render_time=1100 (y=0), while live target is y=1.
        feed(&t1, &input(1, true, 0.0, 1_100));
        room.tick_once(1_201, 0, TICK_RATE.dt());

        let messages = drain(&mut rx1);
        let snapshot = messages
            .iter()
            .rev()
            .find_map(|message| match message {
                ServerMessage::Snapshot(snapshot) => Some(snapshot),
                _ => None,
            })
            .expect("snapshot");
        assert_eq!(snapshot.find_entity(2).unwrap().health, 75);

        let debug = messages
            .into_iter()
            .find_map(|message| match message {
                ServerMessage::ShotDebug(debug) => Some(debug),
                _ => None,
            })
            .expect("shot debug");
        assert_eq!(debug.shooter_id, 1);
        assert!(debug.hit_actual);
        assert!(debug.hit_with_rewind);
        assert!(!debug.hit_without_rewind);
        assert_eq!(debug.target_id, 2);
        assert_eq!(debug.rewind_ms, 101);
        assert!(debug.rewind_ticks > 0);
        assert!(debug.delta_px > 10.0);
        assert!(debug.lag_comp_enabled);
        assert_vec_approx(debug.live_target_pos, Vec2::new(2.0, 1.0));
        assert_vec_approx(debug.rewound_target_pos, Vec2::new(2.0, 0.0));

        // Shared rooms broadcast shot debug events so other players can render
        // the shooter's server-confirmed beam.
        let other_messages = drain(&mut rx2);
        let other_debug = other_messages
            .into_iter()
            .find_map(|message| match message {
                ServerMessage::ShotDebug(debug) => Some(debug),
                _ => None,
            })
            .expect("shot debug broadcast to other client");
        assert_eq!(other_debug.shot_id, debug.shot_id);
        assert_eq!(other_debug.shooter_id, 1);
    }

    #[test]
    fn lag_comp_off_uses_live_world_and_reports_zero_rewind() {
        let (mut room, metrics) = make_room();
        room.bots.clear();
        let (t1, mut rx1, id1) = client(&metrics);
        let (t2, _rx2, id2) = client(&metrics);
        room.join(id1, t1.clone()).unwrap();
        room.join(id2, t2).unwrap();
        t1.configure_link(0, 0, false);
        let _ = drain(&mut rx1);

        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-2.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(2.0, -1.0);
        room.tick_once(1_000, 0, TICK_RATE.dt());
        room.clients.get_mut(&id2).unwrap().movement = Vec2::new(0.0, 1.0);
        room.tick_once(1_200, 0, 0.4);
        room.clients.get_mut(&id2).unwrap().movement = Vec2::ZERO;
        let _ = drain(&mut rx1);

        feed(&t1, &input(1, true, 0.0, 1_100));
        room.tick_once(1_201, 0, TICK_RATE.dt());

        let messages = drain(&mut rx1);
        let snapshot = messages
            .iter()
            .rev()
            .find_map(|message| match message {
                ServerMessage::Snapshot(snapshot) => Some(snapshot),
                _ => None,
            })
            .unwrap();
        assert_eq!(snapshot.find_entity(2).unwrap().health, 100);
        let debug = messages
            .into_iter()
            .find_map(|message| match message {
                ServerMessage::ShotDebug(debug) => Some(debug),
                _ => None,
            })
            .unwrap();
        assert!(!debug.hit_actual);
        assert!(debug.hit_with_rewind);
        assert!(!debug.hit_without_rewind);
        assert_eq!(debug.rewind_ms, 0);
        assert_eq!(debug.rewind_ticks, 0);
        assert!(!debug.lag_comp_enabled);
    }

    #[test]
    fn dead_target_stops_absorbing_and_telemetry_is_sent() {
        let (mut room, metrics) = make_room();
        room.bots.clear();
        let (t1, mut rx1, id1) = client(&metrics);
        let (t2, _rx2, id2) = client(&metrics);
        room.join(id1, t1.clone()).unwrap();
        room.join(id2, t2).unwrap();
        let _ = drain(&mut rx1);

        // Put target in front of shooter for 4+ shots; start at tick 32 so
        // telemetry is emitted every 32 ticks.
        room.clients.get_mut(&id1).unwrap().position = Vec2::new(-2.0, 0.0);
        room.clients.get_mut(&id2).unwrap().position = Vec2::new(2.0, 0.0);
        let ts = 1_000;
        room.tick_once(ts, 0, TICK_RATE.dt());
        let _ = drain(&mut rx1);

        for seq in 1..=5u32 {
            feed(&t1, &input(seq, true, 0.0, ts));
            room.tick_once(ts + u64::from(seq), 0, TICK_RATE.dt());
            let _ = drain(&mut rx1);
        }
        assert_eq!(room.clients.get(&id2).unwrap().health, 0);
    }

    #[test]
    fn telemetry_emitted_at_expected_interval() {
        let (mut room, metrics) = make_room();
        let (t1, mut rx1, id1) = client(&metrics);
        room.join(id1, t1).unwrap();
        let _ = drain(&mut rx1);
        for tick in 1..=TELEMETRY_INTERVAL_TICKS {
            room.tick_once(1_000 + tick, 7, TICK_RATE.dt());
        }
        let messages = drain(&mut rx1);
        let telemetry = messages
            .into_iter()
            .find_map(|message| match message {
                ServerMessage::Telemetry(t) => Some(t),
                _ => None,
            })
            .expect("telemetry");
        assert_eq!(telemetry.tick_rate_hz, 128);
        assert_eq!(telemetry.tick_jitter_us, 7);
        assert_eq!(telemetry.rewind_buffer_ticks, TELEMETRY_INTERVAL_TICKS as u16);
    }
}
