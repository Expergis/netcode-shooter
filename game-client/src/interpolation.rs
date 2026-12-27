//! Remote entity snapshot interpolation buffer.

use std::collections::{HashMap, VecDeque};

use game_common::{lerp_vec2, StateSnapshot};
use glam::Vec2;

pub const INTERP_DELAY_MS: u64 = 100;
const MAX_SNAPSHOTS: usize = 32;

pub struct InterpolationBuffer {
    snapshots: VecDeque<StateSnapshot>,
}

impl InterpolationBuffer {
    pub fn new() -> Self {
        Self {
            snapshots: VecDeque::with_capacity(MAX_SNAPSHOTS),
        }
    }

    /// Stores a snapshot in timestamp order, dropping duplicates/out-of-order
    /// packets and pruning entries beyond the fixed capacity.
    pub fn push_snapshot(&mut self, snap: &StateSnapshot) {
        if let Some(last) = self.snapshots.back() {
            if snap.timestamp_ms <= last.timestamp_ms {
                return;
            }
        }

        self.snapshots.push_back(snap.clone());
        while self.snapshots.len() > MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
    }

    /// Returns LERPed world positions for all entities at `now_ms - 100ms`.
    pub fn interpolated_positions(&self, now_ms: u64) -> HashMap<u32, Vec2> {
        let render_time = now_ms.saturating_sub(INTERP_DELAY_MS);

        let Some(oldest) = self.snapshots.front() else {
            return HashMap::new();
        };

        // Not enough history yet: clamp to the oldest snapshot we have.
        if render_time <= oldest.timestamp_ms {
            return oldest
                .entities
                .iter()
                .map(|entity| (entity.id, entity.position))
                .collect();
        }

        let newest = self.snapshots.back().unwrap();
        // Render time is ahead of the newest snapshot (starvation): hold newest.
        if render_time >= newest.timestamp_ms {
            return newest
                .entities
                .iter()
                .map(|entity| (entity.id, entity.position))
                .collect();
        }

        // Snapshots are sorted ascending; find the first one at/after render_time.
        let after_index = self
            .snapshots
            .iter()
            .position(|snapshot| snapshot.timestamp_ms >= render_time)
            .unwrap_or(self.snapshots.len() - 1);

        let after = &self.snapshots[after_index];
        let before = if after_index > 0 {
            &self.snapshots[after_index - 1]
        } else {
            after
        };

        let span = after.timestamp_ms.saturating_sub(before.timestamp_ms);
        let t = if span == 0 {
            0.0
        } else {
            (render_time.saturating_sub(before.timestamp_ms) as f32 / span as f32)
                .clamp(0.0, 1.0)
        };

        after
            .entities
            .iter()
            .map(|after_entity| {
                let position = match before.find_entity(after_entity.id) {
                    Some(before_entity) => {
                        lerp_vec2(before_entity.position, after_entity.position, t)
                    }
                    None => after_entity.position,
                };
                (after_entity.id, position)
            })
            .collect()
    }
}

impl Default for InterpolationBuffer {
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

    fn snapshot(ts: u64, entities: Vec<EntityState>) -> StateSnapshot {
        StateSnapshot {
            tick: ts,
            timestamp_ms: ts,
            last_processed_seq: 0,
            assigned_id: 0,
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
    fn empty_buffer_returns_empty_positions() {
        let buf = InterpolationBuffer::new();
        assert!(buf.interpolated_positions(0).is_empty());
        assert!(buf.interpolated_positions(10_000).is_empty());
        assert!(InterpolationBuffer::default().interpolated_positions(500).is_empty());
    }

    #[test]
    fn push_snapshot_keeps_snapshots_in_timestamp_order() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(100, vec![entity(1, Vec2::new(1.0, 0.0))]));
        buf.push_snapshot(&snapshot(200, vec![entity(1, Vec2::new(2.0, 0.0))]));
        buf.push_snapshot(&snapshot(300, vec![entity(1, Vec2::new(3.0, 0.0))]));

        let timestamps: Vec<u64> = buf.snapshots.iter().map(|s| s.timestamp_ms).collect();
        assert_eq!(timestamps, vec![100, 200, 300]);
    }

    #[test]
    fn push_snapshot_clones_stored_data() {
        let mut buf = InterpolationBuffer::new();
        let mut snap = snapshot(100, vec![entity(1, Vec2::new(1.0, 0.0))]);
        buf.push_snapshot(&snap);

        snap.entities[0].position = Vec2::new(99.0, 99.0);
        let positions = buf.interpolated_positions(1000);
        assert_vec_approx(positions[&1], Vec2::new(1.0, 0.0));
    }

    #[test]
    fn push_snapshot_discards_duplicates_and_out_of_order_packets() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(100, vec![entity(1, Vec2::new(1.0, 0.0))]));
        buf.push_snapshot(&snapshot(200, vec![entity(1, Vec2::new(2.0, 0.0))]));

        // Duplicate timestamp (different payload must be ignored).
        buf.push_snapshot(&snapshot(200, vec![entity(1, Vec2::new(50.0, 0.0))]));
        // Older timestamp.
        buf.push_snapshot(&snapshot(150, vec![entity(1, Vec2::new(60.0, 0.0))]));
        // Newer timestamp accepted.
        buf.push_snapshot(&snapshot(300, vec![entity(1, Vec2::new(3.0, 0.0))]));

        let timestamps: Vec<u64> = buf.snapshots.iter().map(|s| s.timestamp_ms).collect();
        assert_eq!(timestamps, vec![100, 200, 300]);
    }

    #[test]
    fn buffer_is_capped_at_32_snapshots_and_prunes_oldest() {
        let mut buf = InterpolationBuffer::new();
        for ts in 0..40u64 {
            buf.push_snapshot(&snapshot(ts, vec![entity(1, Vec2::new(ts as f32, 0.0))]));
        }

        assert_eq!(buf.snapshots.len(), MAX_SNAPSHOTS);
        assert_eq!(buf.snapshots.front().unwrap().timestamp_ms, 8);
        assert_eq!(buf.snapshots.back().unwrap().timestamp_ms, 39);
    }

    #[test]
    fn interpolates_midpoint_between_two_snapshots() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(
            1000,
            vec![
                entity(1, Vec2::new(0.0, 0.0)),
                entity(2, Vec2::new(10.0, 20.0)),
            ],
        ));
        buf.push_snapshot(&snapshot(
            1100,
            vec![
                entity(1, Vec2::new(10.0, 0.0)),
                entity(2, Vec2::new(30.0, 40.0)),
            ],
        ));

        // now_ms = 1150 => render_time = 1050 (halfway between 1000 and 1100).
        let positions = buf.interpolated_positions(1150);
        assert_eq!(positions.len(), 2);
        assert_vec_approx(positions[&1], Vec2::new(5.0, 0.0));
        assert_vec_approx(positions[&2], Vec2::new(20.0, 30.0));
    }

    #[test]
    fn interpolates_quarter_point() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(1000, vec![entity(1, Vec2::new(0.0, 0.0))]));
        buf.push_snapshot(&snapshot(1100, vec![entity(1, Vec2::new(40.0, 8.0))]));

        // now_ms = 1125 => render_time = 1025 => t = 0.25.
        let positions = buf.interpolated_positions(1125);
        assert_vec_approx(positions[&1], Vec2::new(10.0, 2.0));
    }

    #[test]
    fn exact_snapshot_timestamp_yields_snapshot_position() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(1000, vec![entity(1, Vec2::new(0.0, 0.0))]));
        buf.push_snapshot(&snapshot(1100, vec![entity(1, Vec2::new(10.0, 0.0))]));
        buf.push_snapshot(&snapshot(1200, vec![entity(1, Vec2::new(20.0, 0.0))]));

        // now_ms = 1200 => render_time = 1100, exactly the middle snapshot.
        let positions = buf.interpolated_positions(1200);
        assert_vec_approx(positions[&1], Vec2::new(10.0, 0.0));
    }

    #[test]
    fn clamps_to_oldest_snapshot_before_history_starts() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(2000, vec![entity(1, Vec2::new(2.0, 0.0))]));
        buf.push_snapshot(&snapshot(2100, vec![entity(1, Vec2::new(4.0, 0.0))]));

        // render_time = 1950 < oldest (2000).
        let positions = buf.interpolated_positions(2050);
        assert_vec_approx(positions[&1], Vec2::new(2.0, 0.0));

        // saturating_sub when now_ms < INTERP_DELAY_MS does not underflow.
        let positions = buf.interpolated_positions(10);
        assert_vec_approx(positions[&1], Vec2::new(2.0, 0.0));
    }

    #[test]
    fn clamps_to_newest_snapshot_when_render_time_is_ahead() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(2000, vec![entity(1, Vec2::new(2.0, 0.0))]));
        buf.push_snapshot(&snapshot(2100, vec![entity(1, Vec2::new(4.0, 0.0))]));

        // render_time = 2400 > newest (2100).
        let positions = buf.interpolated_positions(2500);
        assert_vec_approx(positions[&1], Vec2::new(4.0, 0.0));
    }

    #[test]
    fn single_snapshot_returns_its_positions_for_any_now() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(1000, vec![entity(1, Vec2::new(3.0, 4.0))]));

        for now_ms in [0, 500, 1000, 1100, 50_000] {
            let positions = buf.interpolated_positions(now_ms);
            assert_vec_approx(positions[&1], Vec2::new(3.0, 4.0));
        }
    }

    #[test]
    fn entity_missing_from_before_snapshot_uses_after_position() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(
            100,
            vec![
                entity(1, Vec2::new(0.0, 0.0)),
                entity(2, Vec2::new(10.0, 0.0)),
            ],
        ));
        buf.push_snapshot(&snapshot(
            200,
            vec![
                entity(1, Vec2::new(10.0, 0.0)),
                entity(2, Vec2::new(20.0, 0.0)),
                entity(3, Vec2::new(30.0, 0.0)),
            ],
        ));

        // render_time = 150 (halfway).
        let positions = buf.interpolated_positions(250);
        assert_eq!(positions.len(), 3);
        assert_vec_approx(positions[&1], Vec2::new(5.0, 0.0));
        assert_vec_approx(positions[&2], Vec2::new(15.0, 0.0));
        assert_vec_approx(positions[&3], Vec2::new(30.0, 0.0));
    }

    #[test]
    fn entity_only_in_before_snapshot_is_omitted() {
        let mut buf = InterpolationBuffer::new();
        buf.push_snapshot(&snapshot(
            100,
            vec![
                entity(1, Vec2::new(0.0, 0.0)),
                entity(2, Vec2::new(10.0, 0.0)),
            ],
        ));
        buf.push_snapshot(&snapshot(200, vec![entity(1, Vec2::new(10.0, 0.0))]));

        let positions = buf.interpolated_positions(250);
        assert_eq!(positions.len(), 1);
        assert!(positions.contains_key(&1));
        assert!(!positions.contains_key(&2));
    }

    #[test]
    fn pruned_oldest_snapshot_is_not_used_for_interpolation() {
        let mut buf = InterpolationBuffer::new();
        for ts in 0..40u64 {
            buf.push_snapshot(&snapshot(ts, vec![entity(1, Vec2::new(ts as f32, 0.0))]));
        }

        // Retained snapshots are 8..=39; render_time = 8.5 occurs at now_ms = 108.5;
        // use integer now_ms = 108 => render_time = 8 => newest-retained oldest border.
        let positions = buf.interpolated_positions(109); // render_time = 9
        assert_vec_approx(positions[&1], Vec2::new(9.0, 0.0));
    }
}
