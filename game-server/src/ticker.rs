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

        // Record the current tick's state before hit registration so rewind
        // resolves shots against this tick's positions instead of lagging one tick.
        self.tick += 1;

        let mut entities: Vec<EntityState> = self
            .clients
            .values()
            .map(|(id, entry)| entry.to_entity_state(*id))
            .collect();
        // Required: find_entity() binary-searches this slice.
        entities.sort_by_key(|e| e.id);

        self.ring_buffer.push(StateSnapshot {
            tick: self.tick,
            timestamp_ms: now_ms,
            last_processed_seq: 0,
            assigned_id: 0,
            entities,
        });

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

        // Keep this tick's recorded snapshot in sync with post-damage health.
        if let Some(newest) = self.ring_buffer.newest_mut() {
            for entity in &mut newest.entities {
                if let Some((_, entry)) = self.clients.values().find(|(id, _)| *id == entity.id) {
                    entity.health = entry.health;
                }
            }
        }

        // Broadcast snapshot to every connected client
        let snapshot = self
            .ring_buffer
            .newest()
            .expect("snapshot recorded above")
            .clone();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rewind::MAX_REWIND_MS;
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() <= 1e-4, "expected {a} to approximately equal {b}");
    }

    fn assert_vec_approx(actual: Vec2, expected: Vec2) {
        approx(actual.x, expected.x);
        approx(actual.y, expected.y);
    }

    async fn setup_server() -> (ServerTicker, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        (ServerTicker::new(socket), addr)
    }

    async fn new_client() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    fn input(
        sequence: u32,
        timestamp_ms: u64,
        movement: Vec2,
        fire: bool,
        aim_angle: f32,
    ) -> InputPacket {
        InputPacket {
            sequence,
            timestamp_ms,
            movement,
            fire,
            aim_angle,
        }
    }

    async fn send_input(sock: &UdpSocket, server: SocketAddr, packet: &InputPacket) {
        let bytes = bincode::serialize(packet).unwrap();
        sock.send_to(&bytes, server).await.unwrap();
    }

    async fn tick(ticker: &mut ServerTicker) {
        // Ensure each tick's snapshot timestamp is strictly newer.
        sleep(Duration::from_millis(2)).await;
        ticker.tick_once().await;
    }

    async fn recv_snapshot(sock: &UdpSocket) -> StateSnapshot {
        let mut buf = [0u8; 4096];
        let (len, _) = timeout(Duration::from_secs(1), sock.recv_from(&mut buf))
            .await
            .expect("timed out waiting for snapshot")
            .unwrap();
        bincode::deserialize(&buf[..len]).unwrap()
    }

    async fn expect_no_snapshot(sock: &UdpSocket) {
        let mut buf = [0u8; 4096];
        let result = timeout(Duration::from_millis(50), sock.recv_from(&mut buf)).await;
        assert!(result.is_err(), "expected no snapshot but one was received");
    }

    async fn recv_all(clients: &[(UdpSocket, SocketAddr)]) -> Vec<StateSnapshot> {
        let mut snapshots = Vec::with_capacity(clients.len());
        for (sock, _) in clients {
            snapshots.push(recv_snapshot(sock).await);
        }
        snapshots
    }

    /// Registers `n` clients sequentially so IDs are 1..=n and returns them
    /// with all registration snapshots already drained.
    async fn setup_clients(
        n: usize,
    ) -> (ServerTicker, SocketAddr, Vec<(UdpSocket, SocketAddr)>) {
        let (mut ticker, server) = setup_server().await;
        let mut clients = Vec::new();

        for _ in 0..n {
            let (sock, addr) = new_client().await;
            send_input(&sock, server, &input(1, 0, Vec2::ZERO, false, 0.0)).await;
            tick(&mut ticker).await;

            for (existing, _) in &clients {
                let _ = recv_snapshot(existing).await;
            }
            let _ = recv_snapshot(&sock).await;
            clients.push((sock, addr));
        }

        (ticker, server, clients)
    }

    fn aim_at(from: Vec2, to: Vec2) -> f32 {
        (to.y - from.y).atan2(to.x - from.x)
    }

    #[tokio::test]
    async fn malformed_and_non_finite_packets_are_ignored() {
        let (mut ticker, server) = setup_server().await;
        let (sock, _) = new_client().await;

        sock.send_to(b"not a valid packet", server).await.unwrap();
        send_input(
            &sock,
            server,
            &input(1, 1000, Vec2::new(f32::NAN, 0.0), false, 0.0),
        )
        .await;
        send_input(
            &sock,
            server,
            &input(2, 1000, Vec2::new(f32::INFINITY, 0.0), false, 0.0),
        )
        .await;
        send_input(
            &sock,
            server,
            &input(3, 1000, Vec2::new(0.0, 0.0), false, f32::NAN),
        )
        .await;

        tick(&mut ticker).await;

        assert!(ticker.clients.is_empty());
        assert_eq!(ticker.tick, 1);
        assert_eq!(ticker.ring_buffer.len(), 1);
        expect_no_snapshot(&sock).await;
    }

    #[tokio::test]
    async fn first_packet_registers_client_and_simulates_fixed_dt() {
        let (mut ticker, server) = setup_server().await;
        let (sock, client_addr) = new_client().await;

        send_input(&sock, server, &input(1, 1234, Vec2::new(1.0, 0.0), false, 0.25)).await;
        tick(&mut ticker).await;

        let snap = recv_snapshot(&sock).await;
        let expected_x = SPAWN_RADIUS + PLAYER_SPEED * TICK_RATE.dt();

        assert_eq!(snap.tick, 1);
        assert_eq!(snap.assigned_id, 1);
        assert_eq!(snap.last_processed_seq, 1);
        assert!(snap.timestamp_ms > 0);
        assert_eq!(snap.entities.len(), 1);

        let entity = snap.entities[0];
        assert_eq!(entity.id, 1);
        assert_vec_approx(entity.position, Vec2::new(expected_x, 0.0));
        assert_eq!(entity.rotation, 0.25);
        assert_eq!(entity.health, MAX_HEALTH);

        let (id, entry) = ticker.clients.get(&client_addr).unwrap();
        assert_eq!(*id, 1);
        assert_eq!(entry.last_seq, 1);
        assert_vec_approx(entry.position, Vec2::new(expected_x, 0.0));

        // Ring-buffer copy has no recipient-specific fields.
        let stored = ticker.ring_buffer.newest().unwrap();
        assert_eq!(stored.assigned_id, 0);
        assert_eq!(stored.last_processed_seq, 0);
        assert_eq!(stored.tick, 1);
    }

    #[tokio::test]
    async fn duplicate_and_older_sequences_are_ignored() {
        let (mut ticker, server, clients) = setup_clients(1).await;
        let (sock, client_addr) = &clients[0];
        let dt = TICK_RATE.dt();
        let step = PLAYER_SPEED * dt;

        // Accepted seq 2 moving +x.
        send_input(sock, server, &input(2, 0, Vec2::new(1.0, 0.0), false, 0.25)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, 2);
        assert_vec_approx(snap.entities[0].position, Vec2::new(SPAWN_RADIUS + step, 0.0));

        // Duplicate seq 2 trying to change movement, aim, and fire.
        send_input(sock, server, &input(2, 0, Vec2::new(0.0, 1.0), true, 1.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, 2);
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::new(SPAWN_RADIUS + 2.0 * step, 0.0),
        );
        assert_eq!(snap.entities[0].rotation, 0.25);

        // Older seq 1 is also ignored.
        send_input(sock, server, &input(1, 0, Vec2::new(-1.0, 0.0), true, 2.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, 2);
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::new(SPAWN_RADIUS + 3.0 * step, 0.0),
        );
        assert_eq!(snap.entities[0].rotation, 0.25);

        let (_, entry) = ticker.clients.get(client_addr).unwrap();
        assert_vec_approx(entry.movement, Vec2::new(1.0, 0.0));
        assert!(entry.pending_fire.is_none());

        // Newer seq 3 is accepted.
        send_input(sock, server, &input(3, 0, Vec2::new(0.0, 1.0), false, 1.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, 3);
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::new(SPAWN_RADIUS + 3.0 * step, step),
        );
        assert_eq!(snap.entities[0].rotation, 1.0);
    }

    #[tokio::test]
    async fn sequence_wraparound_accepts_newer_packets() {
        let (mut ticker, server, clients) = setup_clients(1).await;
        let (sock, client_addr) = &clients[0];
        let dt = TICK_RATE.dt();
        let step = PLAYER_SPEED * dt;

        // Simulate a long-running session near wrap-around.
        {
            let (_, entry) = ticker.clients.get_mut(client_addr).unwrap();
            entry.last_seq = u32::MAX - 1;
        }

        send_input(sock, server, &input(u32::MAX, 0, Vec2::new(1.0, 0.0), false, 0.5)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, u32::MAX);
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::new(SPAWN_RADIUS + step, 0.0),
        );

        send_input(sock, server, &input(0, 0, Vec2::new(0.0, 1.0), false, 1.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_eq!(snap.last_processed_seq, 0);
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::new(SPAWN_RADIUS + step, step),
        );
        assert_eq!(snap.entities[0].rotation, 1.0);
    }

    #[tokio::test]
    async fn movement_clamps_diagonal_speed_and_arena_bounds() {
        let (mut ticker, server, clients) = setup_clients(1).await;
        let (sock, client_addr) = &clients[0];
        let dt = TICK_RATE.dt();
        let expected_step = PLAYER_SPEED * dt;

        // Diagonal input must be normalized/clamped to length 1.
        send_input(sock, server, &input(2, 0, Vec2::new(1.0, 1.0), false, 0.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        let delta = snap.entities[0].position - Vec2::new(SPAWN_RADIUS, 0.0);
        approx(delta.length(), expected_step);
        approx(delta.x, delta.y);

        // Positive corner clamp.
        {
            let (_, entry) = ticker.clients.get_mut(client_addr).unwrap();
            entry.position = Vec2::new(ARENA_HALF_SIZE - 0.001, ARENA_HALF_SIZE - 0.001);
        }
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::splat(ARENA_HALF_SIZE),
        );

        // Negative corner clamp.
        {
            let (_, entry) = ticker.clients.get_mut(client_addr).unwrap();
            entry.position = Vec2::new(-ARENA_HALF_SIZE + 0.001, -ARENA_HALF_SIZE + 0.001);
        }
        send_input(sock, server, &input(3, 0, Vec2::new(-1.0, -1.0), false, 0.0)).await;
        tick(&mut ticker).await;
        let snap = recv_snapshot(sock).await;
        assert_vec_approx(
            snap.entities[0].position,
            Vec2::splat(-ARENA_HALF_SIZE),
        );
    }

    #[tokio::test]
    async fn multiple_clients_receive_own_assigned_id_and_sorted_entities() {
        let (mut ticker, server) = setup_server().await;
        let (sock_a, _) = new_client().await;
        let (sock_b, _) = new_client().await;

        send_input(&sock_a, server, &input(5, 0, Vec2::ZERO, false, 0.1)).await;
        tick(&mut ticker).await;
        let snap_a1 = recv_snapshot(&sock_a).await;
        assert_eq!(snap_a1.assigned_id, 1);
        assert_eq!(snap_a1.last_processed_seq, 5);
        assert_eq!(snap_a1.tick, 1);

        send_input(&sock_b, server, &input(9, 0, Vec2::ZERO, false, 0.2)).await;
        tick(&mut ticker).await;
        let snap_a2 = recv_snapshot(&sock_a).await;
        let snap_b = recv_snapshot(&sock_b).await;

        assert_eq!(snap_a2.assigned_id, 1);
        assert_eq!(snap_a2.last_processed_seq, 5);
        assert_eq!(snap_b.assigned_id, 2);
        assert_eq!(snap_b.last_processed_seq, 9);
        assert_eq!(snap_a2.tick, 2);
        assert_eq!(snap_b.tick, 2);

        for snap in [&snap_a2, &snap_b] {
            let ids: Vec<u32> = snap.entities.iter().map(|e| e.id).collect();
            assert_eq!(ids, vec![1, 2]);

            let id1 = snap.find_entity(1).unwrap();
            let id2 = snap.find_entity(2).unwrap();
            assert_vec_approx(id1.position, Vec2::new(SPAWN_RADIUS, 0.0));
            let angle = std::f32::consts::TAU / 8.0;
            assert_vec_approx(
                id2.position,
                Vec2::new(angle.cos(), angle.sin()) * SPAWN_RADIUS,
            );
            assert_eq!(id1.rotation, 0.1);
            assert_eq!(id2.rotation, 0.2);
            assert_eq!(id1.health, MAX_HEALTH);
            assert_eq!(id2.health, MAX_HEALTH);
        }
    }

    #[tokio::test]
    async fn ring_buffer_records_every_tick_snapshot() {
        let (mut ticker, _server, clients) = setup_clients(1).await;
        let (sock, _) = &clients[0];

        for _ in 0..2 {
            tick(&mut ticker).await;
            let _ = recv_snapshot(sock).await;
        }

        assert_eq!(ticker.tick, 3);
        assert_eq!(ticker.ring_buffer.len(), 3);

        let ticks: Vec<u64> = ticker.ring_buffer.iter().map(|s| s.tick).collect();
        assert_eq!(ticks, vec![1, 2, 3]);

        let timestamps: Vec<u64> = ticker
            .ring_buffer
            .iter()
            .map(|s| s.timestamp_ms)
            .collect();
        assert!(timestamps[0] < timestamps[1]);
        assert!(timestamps[1] < timestamps[2]);

        for snap in ticker.ring_buffer.iter() {
            assert_eq!(snap.assigned_id, 0);
            assert_eq!(snap.last_processed_seq, 0);
            assert_eq!(snap.entities.len(), 1);
        }
    }

    #[tokio::test]
    async fn fire_hits_rewound_target_and_deals_damage() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let shot_ts = newest.timestamp_ms;
        let aim = aim_at(shooter_pos, target_pos);

        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, aim)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        for snap in &snaps {
            assert_eq!(snap.find_entity(1).unwrap().health, 100);
            assert_eq!(snap.find_entity(2).unwrap().health, 75);
        }
        assert_eq!(snaps[0].assigned_id, 1);
        assert_eq!(snaps[0].last_processed_seq, 2);
        assert_eq!(snaps[1].assigned_id, 2);
        assert_eq!(snaps[1].last_processed_seq, 1);
    }

    #[tokio::test]
    async fn fire_coalesces_to_one_shot_per_tick() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let shot_ts = newest.timestamp_ms;
        let aim = aim_at(shooter_pos, target_pos);

        // Two fire packets arrive in the same tick; pending_fire is consumed once.
        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, aim)).await;
        send_input(sock_a, server, &input(3, shot_ts, Vec2::ZERO, true, aim)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        assert_eq!(snaps[1].find_entity(2).unwrap().health, 75);
        assert_eq!(snaps[0].last_processed_seq, 3);
    }

    #[tokio::test]
    async fn shots_newer_than_newest_snapshot_should_still_register() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let shot_ts = newest.timestamp_ms + 5; // newer than any stored snapshot
        let aim = aim_at(shooter_pos, target_pos);

        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, aim)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        // A shot timestamp newer than the newest snapshot must be clamped to
        // current state and still hit; currently the rewind engine has no
        // "after" snapshot and returns None.
        assert_eq!(
            snaps[1].find_entity(2).unwrap().health,
            75,
            "shot newer than newest snapshot was dropped instead of clamped"
        );
    }

    #[tokio::test]
    async fn shooter_does_not_hit_self() {
        let (mut ticker, server, clients) = setup_clients(1).await;
        let (sock_a, _) = &clients[0];

        for (index, angle) in [0.0f32, std::f32::consts::FRAC_PI_2, std::f32::consts::PI]
            .into_iter()
            .enumerate()
        {
            let shot_ts = ticker.ring_buffer.newest().unwrap().timestamp_ms;
            send_input(
                sock_a,
                server,
                &input(2 + index as u32, shot_ts, Vec2::ZERO, true, angle),
            )
            .await;
            tick(&mut ticker).await;
            let snap = recv_snapshot(sock_a).await;
            assert_eq!(snap.entities[0].health, 100);
        }
    }

    #[tokio::test]
    async fn damage_saturates_at_zero_and_dead_target_stops_absorbing() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let aim = aim_at(shooter_pos, target_pos);

        for (i, expected_health) in [75u8, 50, 25, 0, 0].into_iter().enumerate() {
            let shot_ts = ticker.ring_buffer.newest().unwrap().timestamp_ms;
            send_input(
                sock_a,
                server,
                &input(2 + i as u32, shot_ts, Vec2::ZERO, true, aim),
            )
            .await;
            tick(&mut ticker).await;
            let snaps = recv_all(&clients).await;

            assert_eq!(snaps[1].find_entity(2).unwrap().health, expected_health);
            assert_eq!(snaps[1].find_entity(1).unwrap().health, 100);
        }
    }

    #[tokio::test]
    async fn closest_target_is_hit() {
        let (mut ticker, server, clients) = setup_clients(3).await;
        let (sock_a, _) = &clients[0];

        {
            ticker.clients.get_mut(&clients[0].1).unwrap().1.position = Vec2::new(-2.0, 0.0);
            ticker.clients.get_mut(&clients[1].1).unwrap().1.position = Vec2::new(1.0, 0.0);
            ticker.clients.get_mut(&clients[2].1).unwrap().1.position = Vec2::new(3.0, 0.0);
        }
        tick(&mut ticker).await;
        let _ = recv_all(&clients).await;

        let shot_ts = ticker.ring_buffer.newest().unwrap().timestamp_ms;
        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, 0.0)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        for snap in &snaps {
            assert_eq!(snap.find_entity(1).unwrap().health, 100);
            assert_eq!(snap.find_entity(2).unwrap().health, 75);
            assert_eq!(snap.find_entity(3).unwrap().health, 100);
        }
    }

    #[tokio::test]
    async fn dead_entity_is_skipped_and_alive_target_behind_is_hit() {
        let (mut ticker, server, clients) = setup_clients(3).await;
        let (sock_a, _) = &clients[0];

        {
            ticker.clients.get_mut(&clients[0].1).unwrap().1.position = Vec2::new(-2.0, 0.0);
            ticker.clients.get_mut(&clients[1].1).unwrap().1.position = Vec2::new(1.0, 0.0);
            ticker.clients.get_mut(&clients[1].1).unwrap().1.health = 0;
            ticker.clients.get_mut(&clients[2].1).unwrap().1.position = Vec2::new(3.0, 0.0);
        }
        tick(&mut ticker).await;
        let _ = recv_all(&clients).await;

        let shot_ts = ticker.ring_buffer.newest().unwrap().timestamp_ms;
        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, 0.0)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        for snap in &snaps {
            assert_eq!(snap.find_entity(1).unwrap().health, 100);
            assert_eq!(snap.find_entity(2).unwrap().health, 0);
            assert_eq!(snap.find_entity(3).unwrap().health, 75);
        }
    }

    #[tokio::test]
    async fn shot_older_than_max_rewind_is_rejected() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let shot_ts = newest.timestamp_ms - MAX_REWIND_MS - 1;
        let aim = aim_at(shooter_pos, target_pos);

        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, aim)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        assert_eq!(snaps[1].find_entity(2).unwrap().health, 100);
    }

    #[tokio::test]
    async fn shot_before_oldest_snapshot_is_rejected() {
        let (mut ticker, server, clients) = setup_clients(2).await;
        let (sock_a, _) = &clients[0];

        let newest = ticker.ring_buffer.newest().unwrap();
        let oldest_ts = ticker.ring_buffer.oldest().unwrap().timestamp_ms;
        let shooter_pos = newest.find_entity(1).unwrap().position;
        let target_pos = newest.find_entity(2).unwrap().position;
        let shot_ts = oldest_ts.saturating_sub(50);
        let aim = aim_at(shooter_pos, target_pos);

        send_input(sock_a, server, &input(2, shot_ts, Vec2::ZERO, true, aim)).await;
        tick(&mut ticker).await;
        let snaps = recv_all(&clients).await;

        assert_eq!(snaps[1].find_entity(2).unwrap().health, 100);
    }

    #[test]
    fn client_entry_spawn_positions_are_deterministic() {
        let entry1 = ClientEntry::new(1);
        assert_eq!(entry1.last_seq, 0);
        assert_vec_approx(entry1.position, Vec2::new(SPAWN_RADIUS, 0.0));
        assert_vec_approx(entry1.movement, Vec2::ZERO);
        assert_eq!(entry1.rotation, 0.0);
        assert_eq!(entry1.health, MAX_HEALTH);
        assert!(entry1.pending_fire.is_none());

        let entry2 = ClientEntry::new(2);
        let angle = std::f32::consts::TAU / 8.0;
        assert_vec_approx(
            entry2.position,
            Vec2::new(angle.cos(), angle.sin()) * SPAWN_RADIUS,
        );

        // IDs after 8 repeat the ring.
        let entry9 = ClientEntry::new(9);
        assert_vec_approx(entry9.position, entry1.position);

        assert_eq!(entry1.to_entity_state(1).id, 1);
        assert_eq!(entry1.to_entity_state(7).id, 7);
    }
}
