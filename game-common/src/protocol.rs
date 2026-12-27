//! Network protocol types skeleton.

use glam::Vec2;
use netcode_core::Timestamped;
use serde::{Deserialize, Serialize};
use netcode_core::is_sequence_newer;

// ── Client → Server ───────────────────────────────────────────────────────────

/// A single sampled frame of player input sent from client to server.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InputPacket {
    pub sequence: u32,
    pub timestamp_ms: u64,
    pub movement: Vec2,
    pub fire: bool,
    pub aim_angle: f32,
}

impl InputPacket {
    #[inline]
    pub fn is_newer_than(&self, other: &Self) -> bool {
        is_sequence_newer(self.sequence, other.sequence)
    }
}

// ── Server → Client ───────────────────────────────────────────────────────────

/// Authoritative state for one entity at a given server tick.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EntityState {
    pub id: u32,
    pub position: Vec2,
    pub rotation: f32,
    pub health: u8,
}

/// A complete authoritative world snapshot broadcast by the server each tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub tick: u64,
    pub timestamp_ms: u64,
    pub last_processed_seq: u32,
    /// Entity ID assigned to the recipient of this snapshot.
    /// Stored/ring-buffer copies use 0.
    pub assigned_id: u32,
    pub entities: Vec<EntityState>,
}

impl Timestamped for StateSnapshot {
    fn timestamp_ms(&self) -> u64 {
        self.timestamp_ms
    }
}

impl StateSnapshot {
    pub fn find_entity(&self, id: u32) -> Option<&EntityState> {
        match self.entities.binary_search_by_key(&id, |entity_state| entity_state.id){
            Ok(index) => self.entities.get(index),
            Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netcode_core::Timestamped;

    fn entity(id: u32, x: f32) -> EntityState {
        EntityState {
            id,
            position: Vec2::new(x, x * 2.0),
            rotation: 0.5,
            health: 75,
        }
    }

    fn snapshot() -> StateSnapshot {
        StateSnapshot {
            tick: 42,
            timestamp_ms: 123_456,
            last_processed_seq: 7,
            assigned_id: 3,
            // Sorted by id, as required by find_entity.
            entities: vec![entity(1, 1.0), entity(3, 3.0), entity(5, 5.0)],
        }
    }

    fn packet(sequence: u32) -> InputPacket {
        InputPacket {
            sequence,
            timestamp_ms: 999,
            movement: Vec2::new(0.5, -0.5),
            fire: true,
            aim_angle: 1.25,
        }
    }

    #[test]
    fn find_entity_returns_present_entities() {
        let snap = snapshot();

        assert_eq!(snap.find_entity(1).unwrap().id, 1);
        assert_eq!(snap.find_entity(3).unwrap().id, 3);
        assert_eq!(snap.find_entity(5).unwrap().id, 5);
        assert_eq!(snap.find_entity(3).unwrap().position, Vec2::new(3.0, 6.0));
    }

    #[test]
    fn find_entity_returns_none_when_missing_or_empty() {
        let snap = snapshot();
        assert!(snap.find_entity(0).is_none());
        assert!(snap.find_entity(2).is_none());
        assert!(snap.find_entity(4).is_none());
        assert!(snap.find_entity(6).is_none());

        let empty = StateSnapshot {
            entities: Vec::new(),
            ..snapshot()
        };
        assert!(empty.find_entity(1).is_none());
    }

    #[test]
    fn input_packet_is_newer_than_uses_sequence_ordering() {
        assert!(packet(10).is_newer_than(&packet(5)));
        assert!(!packet(5).is_newer_than(&packet(10)));
        assert!(!packet(100).is_newer_than(&packet(100)));
        assert!(packet(0).is_newer_than(&packet(u32::MAX)));
        assert!(!packet(u32::MAX).is_newer_than(&packet(0)));
    }

    #[test]
    fn state_snapshot_timestamped_returns_timestamp() {
        assert_eq!(snapshot().timestamp_ms(), 123_456);
    }

    #[test]
    fn input_packet_bincode_roundtrip() {
        let original = packet(17);
        let bytes = bincode::serialize(&original).unwrap();
        let decoded: InputPacket = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn state_snapshot_bincode_roundtrip_preserves_assigned_id() {
        let original = snapshot();
        let bytes = bincode::serialize(&original).unwrap();
        let decoded: StateSnapshot = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(decoded.assigned_id, 3);
        assert_eq!(decoded.last_processed_seq, 7);
        assert_eq!(decoded.entities.len(), 3);
        assert_eq!(decoded.find_entity(5).unwrap().health, 75);
    }
}
