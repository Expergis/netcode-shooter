//! Client prediction & server reconciliation skeleton.

use std::collections::VecDeque;

use game_common::{InputPacket, StateSnapshot};
use glam::Vec2;

use netcode_core::sequence_less_than_or_equal;
use std::time::{SystemTime, UNIX_EPOCH};

const PLAYER_SPEED: f32 = 5.0; // must match game-server/src/ticker.rs
const ARENA_HALF_SIZE: f32 = 10.0; // must match server ARENA_HALF_SIZE

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone)]
struct InputRecord {
    packet: InputPacket,
    dt: f32,
}

pub struct PredictionEngine {
    pub local_id: Option<u32>,
    pub predicted_position: Vec2,
    history: VecDeque<InputRecord>,
    sequence: u32,
}

impl PredictionEngine {
    pub fn new() -> Self {
        Self {
            local_id: None,
            predicted_position: Vec2::ZERO,
            history: VecDeque::with_capacity(128),
            sequence: 0,
        }
    }

    pub fn apply_input(
        &mut self,
        movement: Vec2,
        fire: bool,
        aim_angle: f32,
        dt: f32,
    ) -> InputPacket {
        self.sequence = self.sequence.wrapping_add(1);

        // Match the server's sanitization so diagonal input isn't faster.
        let movement = if movement.is_finite() {
            movement.clamp_length_max(1.0)
        } else {
            Vec2::ZERO
        };

        let packet = InputPacket {
            sequence: self.sequence,
            timestamp_ms: unix_time_ms(), // server rewinds using this clock
            movement,
            fire,
            aim_angle,
        };

        // Predict immediately — don't wait for the server.
        self.integrate(movement, dt);

        // Keep it until the server acknowledges this sequence.
        self.history.push_back(InputRecord { packet, dt });

        packet
    }

    pub fn reconcile(&mut self, snapshot: &StateSnapshot) {
        // Learn our entity ID from the first authoritative snapshot.
        if snapshot.assigned_id != 0 {
            self.local_id = Some(snapshot.assigned_id);
        }

        let Some(local_id) = self.local_id else {
            return; // local id not known yet
        };
        let Some(entity) = snapshot.find_entity(local_id) else {
            return; // not in this snapshot yet
        };

        // Purge acknowledged inputs (seq <= last_processed_seq).
        while let Some(front_seq) = self.history.front().map(|r| r.packet.sequence) {
            if !sequence_less_than_or_equal(front_seq, snapshot.last_processed_seq) {
                break;
            }
            self.history.pop_front();
        }

        // Reset to the server's truth.
        self.predicted_position = entity.position;

        // Replay the inputs the server hasn't processed yet.
        // Clone first to avoid borrowing self.history while calling &mut self.
        let pending: Vec<InputRecord> = self.history.iter().cloned().collect();
        for record in pending {
            self.integrate(record.packet.movement, record.dt);
        }
    }

    fn integrate(&mut self, movement: Vec2, dt: f32) {
        self.predicted_position += movement * PLAYER_SPEED * dt;
        let half = Vec2::splat(ARENA_HALF_SIZE);
        self.predicted_position = self.predicted_position.clamp(-half, half);
    }
}

impl Default for PredictionEngine {
    fn default() -> Self {
        Self::new()
    }
}
