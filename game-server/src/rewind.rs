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
