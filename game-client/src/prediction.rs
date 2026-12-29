//! Client prediction & server reconciliation skeleton.

use std::collections::VecDeque;

use game_common::{InputPacket, StateSnapshot};
use glam::Vec2;

use netcode_core::sequence_less_than_or_equal;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

const PLAYER_SPEED: f32 = 5.0; // must match game-server/src/ticker.rs
const ARENA_HALF_SIZE: f32 = 10.0; // must match server ARENA_HALF_SIZE

fn unix_time_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (macroquad::miniquad::date::now() * 1000.0).round() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

#[derive(Clone)]
struct InputRecord {
    packet: InputPacket,
    dt: f32,
}

pub struct PredictionEngine {
    pub local_id: Option<u32>,
    pub predicted_position: Vec2,
    /// Estimated `server_unix_ms - local_unix_ms`; used to stamp shots with
    /// the server render time (including interpolation and simulated delay).
    pub server_time_offset_ms: i64,
    /// Render delay in milliseconds (matches the interpolation buffer delay).
    pub render_delay_ms: u64,
    history: VecDeque<InputRecord>,
    sequence: u32,
}

impl PredictionEngine {
    pub fn new() -> Self {
        Self {
            local_id: None,
            predicted_position: Vec2::ZERO,
            server_time_offset_ms: 0,
            render_delay_ms: 100,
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

        let timestamp_ms = unix_time_ms();
        let server_now = (i128::from(timestamp_ms) + i128::from(self.server_time_offset_ms))
            .clamp(0, i128::from(u64::MAX)) as u64;
        let render_time_ms = server_now.saturating_sub(self.render_delay_ms);

        let packet = InputPacket {
            sequence: self.sequence,
            timestamp_ms,
            render_time_ms,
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

    /// Snap to an authoritative position and drop pending inputs, e.g. when
    /// the local player dies and queued pre-death inputs will be ignored.
    pub fn reset_prediction(&mut self, position: Vec2) {
        self.predicted_position = position;
        self.history.clear();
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

#[cfg(test)]
mod tests {
    use super::*;
    use game_common::EntityState;

    fn entity(id: u32, position: Vec2) -> EntityState {
        EntityState {
            id,
            position,
            rotation: 0.0,
            health: 100,
        }
    }

    fn snapshot(
        assigned_id: u32,
        last_processed_seq: u32,
        entities: Vec<EntityState>,
    ) -> StateSnapshot {
        StateSnapshot {
            tick: 1,
            timestamp_ms: 1_000,
            last_processed_seq,
            assigned_id,
            entities,
        }
    }

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() <= 1e-5, "expected {a} to approximately equal {b}");
    }

    fn assert_vec_approx(actual: Vec2, expected: Vec2) {
        approx(actual.x, expected.x);
        approx(actual.y, expected.y);
    }

    #[test]
    fn apply_input_increments_sequence_and_builds_packet() {
        let mut engine = PredictionEngine::new();

        let before = unix_time_ms();
        let packet = engine.apply_input(Vec2::new(1.0, 0.0), true, 0.5, 0.1);
        let after = unix_time_ms();

        assert_eq!(packet.sequence, 1);
        assert!(packet.timestamp_ms >= before && packet.timestamp_ms <= after);
        assert_eq!(packet.movement, Vec2::new(1.0, 0.0));
        assert!(packet.fire);
        assert_eq!(packet.aim_angle, 0.5);
        assert_eq!(packet.render_time_ms, packet.timestamp_ms.saturating_sub(100));

        // 5.0 units/sec * 0.1 sec = 0.5 units.
        assert_vec_approx(engine.predicted_position, Vec2::new(0.5, 0.0));

        assert_eq!(engine.history.len(), 1);
        let record = engine.history.front().unwrap();
        assert_eq!(record.packet.sequence, 1);
        assert_eq!(record.dt, 0.1);

        let second = engine.apply_input(Vec2::new(0.0, 1.0), false, -0.25, 0.2);
        assert_eq!(second.sequence, 2);
        assert_vec_approx(engine.predicted_position, Vec2::new(0.5, 1.0));
        assert_eq!(engine.history.len(), 2);
    }

    #[test]
    fn apply_input_clamps_movement_to_unit_length() {
        let mut engine = PredictionEngine::new();
        let dt = 0.1;
        let packet = engine.apply_input(Vec2::new(1.0, 1.0), false, 0.0, dt);

        let expected_dir = Vec2::new(1.0, 1.0).normalize();
        approx(packet.movement.length(), 1.0);
        assert_vec_approx(packet.movement, expected_dir);

        let expected = expected_dir * PLAYER_SPEED * dt;
        assert_vec_approx(engine.predicted_position, expected);

        // Diagonal movement must not be faster than straight movement.
        let mut straight_engine = PredictionEngine::new();
        straight_engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, dt);
        approx(engine.predicted_position.length(), straight_engine.predicted_position.length());

        let mut fast_engine = PredictionEngine::new();
        let fast_packet = fast_engine.apply_input(Vec2::new(100.0, 0.0), false, 0.0, dt);
        assert_eq!(fast_packet.movement, Vec2::new(1.0, 0.0));
    }

    #[test]
    fn apply_input_sanitizes_non_finite_movement() {
        let mut engine = PredictionEngine::new();

        let nan_packet = engine.apply_input(Vec2::new(f32::NAN, 0.0), false, 0.0, 0.1);
        assert_eq!(nan_packet.movement, Vec2::ZERO);
        assert_vec_approx(engine.predicted_position, Vec2::new(0.0, 0.0));

        let inf_packet = engine.apply_input(Vec2::new(f32::INFINITY, 1.0), false, 0.0, 0.1);
        assert_eq!(inf_packet.movement, Vec2::ZERO);
        assert_vec_approx(engine.predicted_position, Vec2::new(0.0, 0.0));
    }

    #[test]
    fn apply_input_clamps_position_to_arena_bounds() {
        let mut engine = PredictionEngine::new();

        // Big dt pushes far past the positive boundary.
        engine.apply_input(Vec2::new(1.0, 1.0), false, 0.0, 10.0);
        assert_vec_approx(
            engine.predicted_position,
            Vec2::splat(ARENA_HALF_SIZE),
        );

        // Move back across to the negative boundary.
        engine.apply_input(Vec2::new(-1.0, -1.0), false, 0.0, 100.0);
        assert_vec_approx(
            engine.predicted_position,
            Vec2::splat(-ARENA_HALF_SIZE),
        );
    }

    #[test]
    fn apply_input_sequence_wraps_around_u32() {
        let mut engine = PredictionEngine::new();
        engine.sequence = u32::MAX;

        let packet = engine.apply_input(Vec2::ZERO, false, 0.0, 0.1);
        assert_eq!(packet.sequence, 0);
        assert_eq!(engine.history.front().unwrap().packet.sequence, 0);
    }

    #[test]
    fn reset_prediction_clears_pending_inputs() {
        let mut engine = PredictionEngine::new();
        engine.local_id = Some(1);
        engine.apply_input(Vec2::new(1.0, 0.0), true, 0.0, 0.1);
        engine.reset_prediction(Vec2::new(2.0, 3.0));

        assert_eq!(engine.history.len(), 0);
        assert_vec_approx(engine.predicted_position, Vec2::new(2.0, 3.0));
    }

    #[test]
    fn reconcile_learns_local_id_from_assigned_id() {
        let mut engine = PredictionEngine::new();
        assert_eq!(engine.local_id, None);

        // Zero assigned_id (e.g. ring-buffer-style snapshot) is ignored.
        engine.reconcile(&snapshot(0, 0, vec![entity(1, Vec2::new(1.0, 1.0))]));
        assert_eq!(engine.local_id, None);
        assert_vec_approx(engine.predicted_position, Vec2::ZERO);

        let snap = snapshot(7, 0, vec![entity(7, Vec2::new(3.0, 4.0))]);
        engine.reconcile(&snap);
        assert_eq!(engine.local_id, Some(7));
        assert_vec_approx(engine.predicted_position, Vec2::new(3.0, 4.0));
    }

    #[test]
    fn reconcile_early_returns_when_entity_is_missing() {
        let mut engine = PredictionEngine::new();
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1);
        let predicted_before = engine.predicted_position;

        // Local ID known, but snapshot has only another entity.
        engine.local_id = Some(1);
        engine.reconcile(&snapshot(1, 1, vec![entity(2, Vec2::new(9.0, 9.0))]));

        assert_eq!(engine.local_id, Some(1));
        assert_vec_approx(engine.predicted_position, predicted_before);
        assert_eq!(engine.history.len(), 1);

        // Unknown local ID and no assigned ID: nothing happens.
        let mut unknown = PredictionEngine::new();
        unknown.reconcile(&snapshot(0, 1, vec![entity(2, Vec2::new(9.0, 9.0))]));
        assert_eq!(unknown.local_id, None);
        assert_vec_approx(unknown.predicted_position, Vec2::ZERO);
    }

    #[test]
    fn reconcile_purges_acknowledged_inputs_and_replays_pending() {
        let mut engine = PredictionEngine::new();

        // seq 1: +x for 0.1s, seq 2: +y for 0.1s, seq 3: +x for 0.2s
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1);
        engine.apply_input(Vec2::new(0.0, 1.0), false, 0.0, 0.1);
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.2);

        // Server processed seq 1 and 2, authoritative position is (5, 0).
        let snap = snapshot(1, 2, vec![entity(1, Vec2::new(5.0, 0.0))]);
        engine.reconcile(&snap);

        assert_eq!(engine.local_id, Some(1));
        assert_eq!(engine.history.len(), 1);
        assert_eq!(engine.history.front().unwrap().packet.sequence, 3);

        // Reset to (5, 0), then replay seq 3: +x 5.0 * 0.2 = +1.0.
        assert_vec_approx(engine.predicted_position, Vec2::new(6.0, 0.0));
    }

    #[test]
    fn reconcile_purges_all_inputs_when_all_acknowledged() {
        let mut engine = PredictionEngine::new();
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1);
        engine.apply_input(Vec2::new(0.0, 1.0), false, 0.0, 0.1);

        let snap = snapshot(1, 2, vec![entity(1, Vec2::new(2.0, 2.0))]);
        engine.reconcile(&snap);

        assert!(engine.history.is_empty());
        assert_vec_approx(engine.predicted_position, Vec2::new(2.0, 2.0));
    }

    #[test]
    fn reconcile_replays_everything_when_nothing_acknowledged() {
        let mut engine = PredictionEngine::new();
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1);
        engine.apply_input(Vec2::new(0.0, 1.0), false, 0.0, 0.1);

        // last_processed_seq = 0 acknowledges none of seq 1..=2.
        let snap = snapshot(1, 0, vec![entity(1, Vec2::new(1.0, 1.0))]);
        engine.reconcile(&snap);

        assert_eq!(engine.history.len(), 2);
        assert_vec_approx(engine.predicted_position, Vec2::new(1.5, 1.5));
    }

    #[test]
    fn reconcile_handles_sequence_wraparound() {
        let mut engine = PredictionEngine::new();
        engine.sequence = u32::MAX - 1;
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1); // seq MAX
        engine.apply_input(Vec2::new(0.0, 1.0), false, 0.0, 0.1); // seq 0

        assert_eq!(engine.history.len(), 2);
        assert_eq!(engine.history.front().unwrap().packet.sequence, u32::MAX);

        // Acking seq = 0 in wrapping order acknowledges both MAX and 0.
        let snap = snapshot(1, 0, vec![entity(1, Vec2::new(2.0, 2.0))]);
        engine.reconcile(&snap);
        assert!(engine.history.is_empty());
        assert_vec_approx(engine.predicted_position, Vec2::new(2.0, 2.0));

        // Now verify MAX ack purges MAX but leaves wrapped seq 0 pending.
        let mut engine = PredictionEngine::new();
        engine.sequence = u32::MAX - 1;
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1); // seq MAX
        engine.apply_input(Vec2::new(0.0, 1.0), false, 0.0, 0.1); // seq 0

        let snap = snapshot(1, u32::MAX, vec![entity(1, Vec2::new(2.0, 2.0))]);
        engine.reconcile(&snap);
        assert_eq!(engine.history.len(), 1);
        assert_eq!(engine.history.front().unwrap().packet.sequence, 0);
        // Replay seq 0: (2,2) + (0, 0.5) = (2, 2.5).
        assert_vec_approx(engine.predicted_position, Vec2::new(2.0, 2.5));
    }

    #[test]
    fn reconcile_clamps_each_replayed_step_to_arena_bounds() {
        let mut engine = PredictionEngine::new();
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1); // +0.5 on replay

        // Start near the right wall; replaying +0.5 must clamp to 10.
        let snap = snapshot(1, 0, vec![entity(1, Vec2::new(9.8, 0.0))]);
        engine.reconcile(&snap);
        assert_vec_approx(engine.predicted_position, Vec2::new(ARENA_HALF_SIZE, 0.0));
    }

    #[test]
    fn reconcile_keeps_existing_local_id_when_assigned_id_is_zero() {
        let mut engine = PredictionEngine::new();
        engine.local_id = Some(3);
        engine.apply_input(Vec2::new(1.0, 0.0), false, 0.0, 0.1);

        let snap = snapshot(0, 1, vec![entity(3, Vec2::new(4.0, 5.0))]);
        engine.reconcile(&snap);

        assert_eq!(engine.local_id, Some(3));
        assert!(engine.history.is_empty());
        assert_vec_approx(engine.predicted_position, Vec2::new(4.0, 5.0));
    }


    #[test]
    fn apply_input_uses_server_clock_offset_for_render_time() {
        let mut engine = PredictionEngine::new();
        engine.server_time_offset_ms = 250;
        engine.render_delay_ms = 100;
        let before = unix_time_ms();
        let packet = engine.apply_input(Vec2::ZERO, true, 0.0, 0.0);
        let after = unix_time_ms();
        let expected_min = before.saturating_add(250).saturating_sub(100);
        let expected_max = after.saturating_add(250).saturating_sub(100);
        assert!(packet.render_time_ms >= expected_min);
        assert!(packet.render_time_ms <= expected_max);
    }

    #[test]
    fn default_engine_starts_empty_and_at_origin() {
        let engine = PredictionEngine::default();
        assert_eq!(engine.local_id, None);
        assert_vec_approx(engine.predicted_position, Vec2::ZERO);
        assert!(engine.history.is_empty());
    }
}
