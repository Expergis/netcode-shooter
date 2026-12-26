//! 128 Hz server ticker skeleton.

use std::{collections::HashMap, net::SocketAddr};

use game_common::{EntityState, InputPacket, StateSnapshot};
use glam::Vec2;
use netcode_core::{is_sequence_newer, RingBuffer, TickRate};
use tokio::net::UdpSocket;

use crate::rewind::{ShooterRewindAdapter, PLAYER_RADIUS};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TICK_RATE: TickRate = TickRate::HZ_128;
pub const PLAYER_SPEED: f32 = 5.0;

struct ClientEntry {
    last_seq: u32,
    position: Vec2,
    movement: Vec2,
    rotation: f32,
    health: u8,
    pending_fire: Option<PendingFire>,
}

struct PendingFire {
    shot_timestamp: u64,
    aim_angle: f32,
}

const MAX_HEALTH: u8 = 100;
const SPAWN_RADIUS: f32 = 2.0;

const ARENA_HALF_SIZE: f32 = 10.0; // must match the client!
const SHOT_RANGE: f32 = 100.0;
const SHOT_DAMAGE: u8 = 25;

impl ClientEntry {
    fn new(id: u32) -> Self {
        // Deterministically spread players around the origin.
        // id 1..=8 land on a circle; later ids repeat the ring.
        let angle = (id.saturating_sub(1) as f32) * std::f32::consts::TAU / 8.0;
        let position = Vec2::new(angle.cos(), angle.sin()) * SPAWN_RADIUS;
        let movement = Vec2::ZERO;

        Self {
            last_seq: 0, // client's first InputPacket is seq 1
            position,
            movement,
            rotation: 0.0,
            health: MAX_HEALTH,
            pending_fire: None,
        }
    }

    fn to_entity_state(&self, id: u32) -> EntityState {
        EntityState {
            id,
            position: self.position,
            rotation: self.rotation,
            health: self.health,
        }
    }
}

pub struct ServerTicker {
    socket: UdpSocket,
    clients: HashMap<SocketAddr, (u32, ClientEntry)>,
    next_id: u32,
    tick: u64,
    ring_buffer: RingBuffer<StateSnapshot, 128>,
}

impl ServerTicker {
    pub fn new(socket: UdpSocket) -> Self {
        Self {
            socket,
            clients: HashMap::new(),
            next_id: 1,
            tick: 0,
            ring_buffer: RingBuffer::new(),
        }
    }

    pub async fn run(mut self) {
        let period = TICK_RATE.tick_duration(); // 7.8125 ms
        let mut interval = tokio::time::interval(period);

        // If a tick is late, skip missed ticks instead of firing a burst to catch up.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            self.tick_once().await;
        }
    }

    fn unix_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
    async fn tick_once(&mut self) {
        let now_ms = Self::unix_time_ms();
        let dt = TICK_RATE.dt();

        // Drain UDP sockets (non-blocking, max 256 per tick)
        let mut buf = [0u8; 1024];
        for _ in 0..256 {
            match self.socket.try_recv_from(&mut buf) {
                Ok((len, from)) => self.handle_datagram(&buf[..len], from, now_ms),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    tracing::warn!("recv_from failed: {e}");
                    break;
                }
            }
        }

        // Simulate physics at fixed dt
        let half = Vec2::splat(ARENA_HALF_SIZE);
        for (_id, entry) in self.clients.values_mut() {
            entry.position += entry.movement * PLAYER_SPEED * dt;
            entry.position = entry.position.clamp(-half, half);
        }

        // Lag-compensated hit registration (two-phase borrow pattern
        // Phase A: consume pending fires. This finishes the &mut self.clients
        // borrow before we touch self.ring_buffer.
        let mut shots: Vec<(u32, Vec2, Vec2, u64)> = Vec::new();
        for (id, entry) in self.clients.values_mut() {
            if let Some(fire) = entry.pending_fire.take() {
                let dir = Vec2::new(fire.aim_angle.cos(), fire.aim_angle.sin());
                // Start just outside the shooter's own circle so the ray
                // doesn't self-hit at t = 0.
                let muzzle = entry.position + dir * (PLAYER_RADIUS + 0.01);
                shots.push((*id, muzzle, dir * SHOT_RANGE, fire.shot_timestamp));
            }
        }

        // Phase B: rewind the ring buffer and raycast.
        let mut hits: Vec<(u32, u8)> = Vec::new();
        for (_shooter_id, muzzle, ray, shot_timestamp) in shots {
            if let Some(hit_id) = ShooterRewindAdapter::rewind_and_cast(
                &self.ring_buffer,
                shot_timestamp,
                muzzle,
                ray,
            ) {
                hits.push((hit_id, SHOT_DAMAGE));
            }
        }

        // Phase C: apply damage in a separate pass.
        for (victim_id, damage) in hits {
            for (id, entry) in self.clients.values_mut() {
                if *id == victim_id {
                    entry.health = entry.health.saturating_sub(damage);
                }
            }
        }

        // Record snapshot in the ring buffer
        self.tick += 1;

        let mut entities: Vec<EntityState> = self
            .clients
            .values()
            .map(|(id, entry)| entry.to_entity_state(*id))
            .collect();
        // Required: find_entity() binary-searches this slice.
        entities.sort_by_key(|e| e.id);

        let snapshot = StateSnapshot {
            tick: self.tick,
            timestamp_ms: now_ms,
            last_processed_seq: 0,
            assigned_id: 0,
            entities,
        };
        self.ring_buffer.push(snapshot.clone());

        // Broadcast snapshot to every connected client
        for (addr, (id, entry)) in &self.clients {
            let mut per_client = snapshot.clone();
            // Each client reconciles with its own last processed input sequence
            // and learns which entity it controls.
            per_client.last_processed_seq = entry.last_seq;
            per_client.assigned_id = *id;

            match bincode::serialize(&per_client) {
                Ok(encoded) => {
                    if let Err(e) = self.socket.send_to(&encoded, *addr).await {
                        tracing::warn!("send_to {addr} failed: {e}");
                    }
                }
                Err(e) => tracing::error!("failed to serialize snapshot: {e}"),
            }
        }
    }

    fn handle_datagram(&mut self, data: &[u8], from: SocketAddr, _now_ms: u64) {
        // Decode; drop malformed packets instead of panicking.
        let packet: InputPacket = match bincode::deserialize(data) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("dropping malformed packet from {from}: {e}");
                return;
            }
        };

        // Sanity check floats (NaN/inf can poison positions).
        if !packet.movement.is_finite() || !packet.aim_angle.is_finite() {
            return;
        }

        // Register unknown clients lazily.
        if !self.clients.contains_key(&from) {
            let id = self.next_id;
            self.next_id += 1;
            tracing::info!("client {from} joined as entity {id}");
            self.clients.insert(from, (id, ClientEntry::new(id)));
        }

        let (_id, entry) = self.clients.get_mut(&from).unwrap();

        // Reject duplicate / out-of-order / old sequences.
        if !is_sequence_newer(packet.sequence, entry.last_seq) {
            return;
        }
        entry.last_seq = packet.sequence;

        // Store latest input state.
        // clamp_length_max(1.0) prevents diagonal speed-up and speed hacks.
        entry.movement = packet.movement.clamp_length_max(1.0);
        entry.rotation = packet.aim_angle;

        // Record fire intent for this tick's rewind pass.
        if packet.fire {
            entry.pending_fire = Some(PendingFire {
                shot_timestamp: packet.timestamp_ms,
                aim_angle: packet.aim_angle,
            });
        }
    }
}
