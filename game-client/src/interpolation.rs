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
