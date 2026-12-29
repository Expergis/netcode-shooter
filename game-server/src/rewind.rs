//! Lag-compensated shooter hit detection over historical snapshots.

use game_common::{lerp_vec2, segment_circle_intersect, EntityState, StateSnapshot};
use glam::Vec2;
use netcode_core::{RingBuffer, TimeRewindEngine};

pub const PLAYER_RADIUS: f32 = 0.4;

/// Ring buffer used by every room (128 ticks @ 128 Hz = 1 s of history).
pub const ROOM_HISTORY_TICKS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitTarget {
    pub id: u32,
    pub position: Vec2,
    pub t: f32,
}

#[derive(Debug, Clone)]
pub struct RewindEvaluation {
    pub hit_with_rewind: Option<HitTarget>,
    pub hit_without_rewind: Option<HitTarget>,
    pub live_entities: Vec<EntityState>,
    pub rewound_entities: Vec<EntityState>,
    #[allow(dead_code)]
    pub clamped_target_ms: u64,
    pub rewind_ms: u32,
    pub rewind_ticks: u32,
}

fn interpolate_entities(
    before: &StateSnapshot,
    after: &StateSnapshot,
    t: f32,
) -> Vec<EntityState> {
    before
        .entities
        .iter()
        .map(|b| match after.find_entity(b.id) {
            Some(a) => EntityState {
                id: b.id,
                position: lerp_vec2(b.position, a.position, t),
                rotation: b.rotation,
                health: a.health,
            },
            None => *b,
        })
        .collect()
}

fn cast_entities(
    entities: &[EntityState],
    ray_origin: Vec2,
    ray_dir: Vec2,
    shooter_id: u32,
) -> Option<HitTarget> {
    let mut best: Option<HitTarget> = None;

    for entity in entities {
        if entity.health == 0 || entity.id == shooter_id {
            continue;
        }

        if let Some(t) =
            segment_circle_intersect(ray_origin, ray_dir, entity.position, PLAYER_RADIUS)
        {
            if best.map_or(true, |hit| t < hit.t) {
                best = Some(HitTarget {
                    id: entity.id,
                    position: entity.position,
                    t,
                });
            }
        }
    }

    best
}

/// Shooter domain wrapper over `netcode_core::TimeRewindEngine`.
pub struct ShooterRewindAdapter;

impl ShooterRewindAdapter {
    /// Evaluate a shot against both server-now (live) and rewound worlds.
    ///
    /// The requested timestamp is clamped server-side to
    /// `[newest - max_rewind_ms, newest]` so clients can never rewind further
    /// than the configured budget or into the future.
    pub fn evaluate(
        ring_buffer: &RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS>,
        target_timestamp_ms: u64,
        max_rewind_ms: u64,
        shooter_id: u32,
        ray_origin: Vec2,
        ray_dir: Vec2,
    ) -> Option<RewindEvaluation> {
        let newest = ring_buffer.newest()?;
        let newest_ts = newest.timestamp_ms;
        let min_ts = newest_ts.saturating_sub(max_rewind_ms);
        let clamped_target_ms = target_timestamp_ms.clamp(min_ts, newest_ts);

        let rewound_entities = TimeRewindEngine::rewind_and_query(
            ring_buffer,
            clamped_target_ms,
            max_rewind_ms,
            interpolate_entities,
            |entities: &Vec<EntityState>| Some(entities.clone()),
        )
        .or_else(|| ring_buffer.oldest().map(|snap| snap.entities.clone()))
        .unwrap_or_else(|| newest.entities.clone());

        let hit_with_rewind =
            cast_entities(&rewound_entities, ray_origin, ray_dir, shooter_id);
        let hit_without_rewind =
            cast_entities(&newest.entities, ray_origin, ray_dir, shooter_id);

        let rewind_ms = newest_ts.saturating_sub(clamped_target_ms) as u32;
        let rewind_ticks = ring_buffer
            .iter()
            .filter(|snap| snap.timestamp_ms > clamped_target_ms)
            .count() as u32;

        Some(RewindEvaluation {
            hit_with_rewind,
            hit_without_rewind,
            live_entities: newest.entities.clone(),
            rewound_entities,
            clamped_target_ms,
            rewind_ms,
            rewind_ticks,
        })
    }

    /// Convenience wrapper returning only the rewound-world victim id.
    #[allow(dead_code)]
    pub fn rewind_and_cast(
        ring_buffer: &RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS>,
        shot_timestamp: u64,
        max_rewind_ms: u64,
        shooter_id: u32,
        ray_origin: Vec2,
        ray_dir: Vec2,
    ) -> Option<u32> {
        Self::evaluate(
            ring_buffer,
            shot_timestamp,
            max_rewind_ms,
            shooter_id,
            ray_origin,
            ray_dir,
        )?
        .hit_with_rewind
        .map(|hit| hit.id)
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
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        // Target moves perpendicular to the ray: at t=1000 y=-1, at t=1200 y=+1.
        // Only at the midpoint (y=0) does the ray along the x-axis hit it.
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, -1.0), 100)]));
        buf.push(snapshot(1200, vec![entity(2, Vec2::new(1.0, 1.0), 100)]));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1100,
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(2));
    }

    #[test]
    fn returns_closest_hit() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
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
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(2));
    }

    #[test]
    fn skips_dead_entities_and_hits_alive_behind_them() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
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
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, Some(3));
    }

    #[test]
    fn shooting_backwards_ignores_shooter_rewound_position() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        // Shooter id 1 walked right from x=-1 to x=0, then fired left while the
        // client's render time still mapped to the older snapshot. The ray from
        // just left of x=0 crosses id 1's own rewound hitbox at x=-1 before id 2.
        buf.push(snapshot(
            1000,
            vec![
                entity(1, Vec2::new(-1.0, 0.0), 100),
                entity(2, Vec2::new(-4.0, 0.0), 100),
            ],
        ));
        buf.push(snapshot(
            1200,
            vec![
                entity(1, Vec2::new(0.0, 0.0), 100),
                entity(2, Vec2::new(-4.0, 0.0), 100),
            ],
        ));

        let eval = ShooterRewindAdapter::evaluate(
            &buf,
            1000,
            250,
            1,
            Vec2::new(-0.41, 0.0),
            Vec2::new(-100.0, 0.0),
        )
        .unwrap();
        assert_eq!(eval.hit_with_rewind.unwrap().id, 2);
        assert_eq!(eval.hit_without_rewind.unwrap().id, 2);
    }

    #[test]
    fn miss_returns_none() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 1.0), 100)]));

        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn empty_ring_buffer_returns_none() {
        let buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        let hit = ShooterRewindAdapter::rewind_and_cast(
            &buf,
            1000,
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        );
        assert_eq!(hit, None);
    }

    #[test]
    fn clamps_shot_older_than_max_rewind() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        buf.push(snapshot(4000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));
        buf.push(snapshot(5000, vec![entity(2, Vec2::new(5.0, 0.0), 100)]));

        let eval = ShooterRewindAdapter::evaluate(
            &buf,
            3000,
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        )
        .unwrap();
        assert_eq!(eval.clamped_target_ms, 4000);
        assert_eq!(eval.hit_without_rewind.unwrap().id, 2);
        assert_eq!(eval.rewind_ms, 1000);
        assert_eq!(eval.rewind_ticks, 1);
    }

    #[test]
    fn falls_back_to_oldest_snapshot_before_history_starts() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));
        buf.push(snapshot(1200, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));

        let eval = ShooterRewindAdapter::evaluate(
            &buf,
            900,
            1000,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        )
        .unwrap();
        assert_eq!(eval.clamped_target_ms, 900);
        assert_eq!(eval.hit_with_rewind.unwrap().id, 2);
    }

    #[test]
    fn clamps_future_shot_to_newest_snapshot() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, 0.0), 100)]));

        let eval = ShooterRewindAdapter::evaluate(
            &buf,
            1100,
            250,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        )
        .unwrap();
        assert_eq!(eval.clamped_target_ms, 1000);
        assert_eq!(eval.rewind_ms, 0);
        assert_eq!(eval.rewind_ticks, 0);
        assert_eq!(eval.hit_with_rewind.unwrap().id, 2);
    }

    #[test]
    fn evaluates_live_and_rewound_worlds_separately() {
        let mut buf: RingBuffer<StateSnapshot, ROOM_HISTORY_TICKS> = RingBuffer::new();
        // Target crosses the x-axis at t=1100, but by live time t=1200 it
        // has moved out of the line of fire.
        buf.push(snapshot(1000, vec![entity(2, Vec2::new(1.0, -1.0), 100)]));
        buf.push(snapshot(1200, vec![entity(2, Vec2::new(1.0, 1.0), 100)]));

        let eval = ShooterRewindAdapter::evaluate(
            &buf,
            1100,
            250,
            1,
            Vec2::new(0.0, 0.0),
            Vec2::new(100.0, 0.0),
        )
        .unwrap();

        assert!(eval.hit_with_rewind.is_some());
        assert!(eval.hit_without_rewind.is_none());
        assert_eq!(eval.rewind_ms, 100);
        // Ring slots newer than target (t=1200) were walked back.
        assert_eq!(eval.rewind_ticks, 1);
    }
}
