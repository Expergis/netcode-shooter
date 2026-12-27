//! Lag-compensated shooter hit detection adapter skeleton.

use game_common::EntityState;
use game_common::StateSnapshot;
use game_common::lerp_vec2;
use game_common::segment_circle_intersect;
use glam::Vec2;
use netcode_core::RingBuffer;
use netcode_core::TimeRewindEngine;

pub const PLAYER_RADIUS: f32 = 0.4;
pub const MAX_REWIND_MS: u64 = 1_000;

/// Shooter domain wrapper over `netcode_core::TimeRewindEngine`.
pub struct ShooterRewindAdapter;

impl ShooterRewindAdapter {
    /// Rewinds snapshot state and performs segment-circle hit detection.
    pub fn rewind_and_cast(
        ring_buffer: &RingBuffer<StateSnapshot, 128>,
        shot_timestamp: u64,
        ray_origin: Vec2,
        ray_dir: Vec2,
    ) -> Option<u32> {
        TimeRewindEngine::rewind_and_query(
            ring_buffer,
            shot_timestamp,
            MAX_REWIND_MS,
            |before: &StateSnapshot, after: &StateSnapshot, t: f32| -> Vec<EntityState> {
                before
                    .entities
                    .iter()
                    .map(|b| match after.find_entity(b.id) {
                        Some(a) => EntityState {
                            id: b.id,
                            position: lerp_vec2(b.position, a.position, t),
                            rotation: b.rotation,
                            health: b.health,
                        },
                        None => *b,
                    })
                    .collect()
            },
            |entities: &Vec<EntityState>| -> Option<u32> {
                let mut best: Option<(f32, u32)> = None;

                for entity in entities {
                    if entity.health == 0 {
                        continue;
                    }

                    if let Some(t) = segment_circle_intersect(
                        ray_origin,
                        ray_dir,
                        entity.position,
                        PLAYER_RADIUS,
                    ) {
                        if best.map_or(true, |(best_t, _)| t < best_t) {
                            best = Some((t, entity.id));
                        }
                    }
                }

                best.map(|(_, id)| id)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(id: u32, position: Vec2, health: u8) -> EntityState {
        EntityState {
            id,
            position,
            rotation: 0.0,
            health,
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

    #[test]
    fn hits_target_interpolated_to_shot_time() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        // Target moves perpendicular to the ray: at t=1000 y=-1, at t=1200 y=+1.
        // Only at the midpoint (y=0) does the ray along the x-axis hit it.
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, -1.0), 100)]));
        buf.push(snapshot(1200, vec![entity(2, Vec2::new(1.0, 1.0), 100)]));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1100,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(2));
    }

    #[test]
    fn returns_closest_hit() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(
            1000,
            // Sorted by id as required by find_entity.
            vec![
                entity(2, Vec2::new(2.0, 0.0), 100),
                entity(3, Vec2::new(4.0, 0.0), 100),
            ],
        ));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(2));
    }

    #[test]
    fn skips_dead_entities_and_hits_alive_behind_them() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(
            1000,
            vec![
                entity(2, Vec2::new(1.0, 0.0), 0),
                entity(3, Vec2::new(3.0, 0.0), 100),
            ],
        ));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(3));
    }

    #[test]
    fn miss_returns_none() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 1.0), 100)]));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn empty_ring_buffer_returns_none() {
        let buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn rejects_shot_older_than_max_rewind() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(5000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));

        let too_old = 5000 - MAX_REWIND_MS - 1;
        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            too_old,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn rejects_shot_before_oldest_snapshot() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));
        buf.push(snapshot(1200, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));

        // Age is within max rewind, but there is no snapshot <= timestamp.
        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            900,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn clamps_shot_after_newest_snapshot_to_newest() {
        let mut buf: RingBuffer<StateSnapshot, 128> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1100,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(2));
    }
}
