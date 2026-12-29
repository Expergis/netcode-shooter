//! Network protocol types shared by server, client and future transports.
//!
//! Every WebSocket binary frame contains one `bincode`-serialized message from
//! [`ClientMessage`] or [`ServerMessage`].  Keeping the encoding independent of
//! WebSocket APIs lets the exact same framing move to WebTransport datagrams
//! later without touching simulation or rewind logic.

use glam::Vec2;
use netcode_core::is_sequence_newer;
use netcode_core::{Reliability, Timestamped};
use serde::{Deserialize, Serialize};

/// Protocol schema version exchanged in the Welcome message.
pub const PROTOCOL_VERSION: u16 = 2;

/// Sentinel shooter id for legacy v1 `ShotDebug` frames.
///
/// Protocol v1 did not include `shooter_id`; the server only sent those frames
/// to the shooter, so clients can safely treat them as local shots.
pub const LEGACY_SHOT_SHOOTER_ID: u32 = 0;

/// Hard limit for a single inbound WebSocket binary frame.
pub const MAX_WS_MESSAGE_BYTES: usize = 2 * 1024;

/// Server-authoritative cap for simulated RTT.
pub const MAX_SIM_RTT_MS: u16 = 250;
/// Server-authoritative cap for simulated packet loss.
pub const MAX_SIM_LOSS_PCT: u8 = 10;

/// World units -> reference pixels used for HUD `delta_px` values.
pub const WORLD_SCALE: f32 = 30.0;

// ── Client → Server ───────────────────────────────────────────────────────────

/// A single sampled frame of player input sent from client to server.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InputPacket {
    pub sequence: u32,
    pub timestamp_ms: u64,
    /// Estimated server render timestamp the client was looking at when firing
    /// (accounts for interpolation delay and simulated latency).
    pub render_time_ms: u64,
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

/// Top-level client → server binary message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Unreliable per-frame input/shots.
    Input(InputPacket),
    /// Reliable per-session fault-injection control.
    SetLinkSimulation {
        rtt_ms: u16,
        loss_pct: u8,
        lag_comp_enabled: bool,
    },
    /// Reliable latency probe; echoed back as `ServerMessage::Pong`.
    Ping { nonce: u32 },
}

impl ClientMessage {
    /// Classify the delivery class used by the transport fault injector.
    pub fn reliability(&self) -> Reliability {
        match self {
            Self::Input(_) => Reliability::Unreliable,
            Self::SetLinkSimulation { .. } | Self::Ping { .. } => Reliability::Reliable,
        }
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
        match self
            .entities
            .binary_search_by_key(&id, |entity_state| entity_state.id)
        {
            Ok(index) => self.entities.get(index),
            Err(_) => None,
        }
    }
}

/// Detailed result of a shot, evaluated against both live and rewound worlds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShotDebugEvent {
    pub shot_id: u64,
    /// Player entity id of the shooter (used to tell own shots from others).
    pub shooter_id: u32,
    pub hit_actual: bool,
    pub hit_with_rewind: bool,
    pub hit_without_rewind: bool,
    pub rewind_ms: u32,
    pub rewind_ticks: u32,
    pub client_origin: Vec2,
    pub shot_dir: Vec2,
    pub live_target_pos: Vec2,
    pub rewound_target_pos: Vec2,
    pub target_radius: f32,
    /// Distance in reference pixels between live and rewound target centres.
    pub delta_px: f32,
    /// Victim id used for the ghost/live comparison, 0 when no target was hit.
    pub target_id: u32,
    pub lag_comp_enabled: bool,
}

/// Periodic server timing telemetry (2–4 Hz).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ServerTelemetry {
    pub tick_rate_hz: u16,
    pub tick_jitter_us: u32,
    pub server_time_ms: u64,
    pub rewind_buffer_ms: u32,
    pub rewind_buffer_ticks: u16,
}

/// Top-level server → client binary message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Welcome {
        player_id: u32,
        room_id: String,
        tick_rate_hz: u16,
        max_rewind_ms: u16,
        protocol_version: u16,
    },
    /// Unreliable authoritative snapshot.
    Snapshot(StateSnapshot),
    /// Reliable shot debug / ghost hitbox payload.
    ShotDebug(ShotDebugEvent),
    /// Reliable periodic timing telemetry.
    Telemetry(ServerTelemetry),
    /// Reliable ping reply.
    Pong { nonce: u32, server_time_ms: u64 },
}

impl ServerMessage {
    pub fn reliability(&self) -> Reliability {
        match self {
            Self::Snapshot(_) => Reliability::Unreliable,
            Self::Welcome { .. }
            | Self::ShotDebug(_)
            | Self::Telemetry(_)
            | Self::Pong { .. } => Reliability::Reliable,
        }
    }
}

/// Protocol-v1 shot debug layout, kept for rolling deploys where a newer
/// browser client connects to a server still exposing `PROTOCOL_VERSION == 1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LegacyShotDebugEventV1 {
    shot_id: u64,
    hit_actual: bool,
    hit_with_rewind: bool,
    hit_without_rewind: bool,
    rewind_ms: u32,
    rewind_ticks: u32,
    client_origin: Vec2,
    shot_dir: Vec2,
    live_target_pos: Vec2,
    rewound_target_pos: Vec2,
    target_radius: f32,
    delta_px: f32,
    target_id: u32,
    lag_comp_enabled: bool,
}

impl From<LegacyShotDebugEventV1> for ShotDebugEvent {
    fn from(legacy: LegacyShotDebugEventV1) -> Self {
        Self {
            shot_id: legacy.shot_id,
            shooter_id: LEGACY_SHOT_SHOOTER_ID,
            hit_actual: legacy.hit_actual,
            hit_with_rewind: legacy.hit_with_rewind,
            hit_without_rewind: legacy.hit_without_rewind,
            rewind_ms: legacy.rewind_ms,
            rewind_ticks: legacy.rewind_ticks,
            client_origin: legacy.client_origin,
            shot_dir: legacy.shot_dir,
            live_target_pos: legacy.live_target_pos,
            rewound_target_pos: legacy.rewound_target_pos,
            target_radius: legacy.target_radius,
            delta_px: legacy.delta_px,
            target_id: legacy.target_id,
            lag_comp_enabled: legacy.lag_comp_enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum LegacyServerMessageV1 {
    Welcome {
        player_id: u32,
        room_id: String,
        tick_rate_hz: u16,
        max_rewind_ms: u16,
        protocol_version: u16,
    },
    Snapshot(StateSnapshot),
    ShotDebug(LegacyShotDebugEventV1),
    Telemetry(ServerTelemetry),
    Pong { nonce: u32, server_time_ms: u64 },
}

impl From<LegacyServerMessageV1> for ServerMessage {
    fn from(legacy: LegacyServerMessageV1) -> Self {
        match legacy {
            LegacyServerMessageV1::Welcome {
                player_id,
                room_id,
                tick_rate_hz,
                max_rewind_ms,
                protocol_version,
            } => Self::Welcome {
                player_id,
                room_id,
                tick_rate_hz,
                max_rewind_ms,
                protocol_version,
            },
            LegacyServerMessageV1::Snapshot(snapshot) => Self::Snapshot(snapshot),
            LegacyServerMessageV1::ShotDebug(event) => Self::ShotDebug(event.into()),
            LegacyServerMessageV1::Telemetry(telemetry) => Self::Telemetry(telemetry),
            LegacyServerMessageV1::Pong {
                nonce,
                server_time_ms,
            } => Self::Pong {
                nonce,
                server_time_ms,
            },
        }
    }
}

/// Decode a server frame using the layout negotiated in the Welcome message.
///
/// A v2 client talking to a v1 server must still decode `ShotDebug` frames, or
/// ghost hitboxes and shot counters silently disappear during a rolling deploy.
pub fn deserialize_server_message(
    bytes: &[u8],
    protocol_version: Option<u16>,
) -> Result<ServerMessage, bincode::Error> {
    match protocol_version {
        Some(version) if version < PROTOCOL_VERSION => {
            let legacy: LegacyServerMessageV1 = bincode::deserialize(bytes)?;
            Ok(legacy.into())
        }
        _ => bincode::deserialize(bytes),
    }
}

/// Clamp client-requested link simulation to safe server-side limits.
#[inline]
pub fn clamp_link_simulation(rtt_ms: u16, loss_pct: u8) -> (u16, u8) {
    (
        rtt_ms.min(MAX_SIM_RTT_MS),
        loss_pct.min(MAX_SIM_LOSS_PCT),
    )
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
            render_time_ms: 899,
            movement: Vec2::new(0.5, -0.5),
            fire: true,
            aim_angle: 1.25,
        }
    }

    fn shot_debug() -> ShotDebugEvent {
        ShotDebugEvent {
            shot_id: 9,
            shooter_id: 1,
            hit_actual: true,
            hit_with_rewind: true,
            hit_without_rewind: false,
            rewind_ms: 62,
            rewind_ticks: 8,
            client_origin: Vec2::new(-1.0, 0.0),
            shot_dir: Vec2::new(1.0, 0.0),
            live_target_pos: Vec2::new(3.0, 0.5),
            rewound_target_pos: Vec2::new(3.0, 0.0),
            target_radius: 0.4,
            delta_px: 15.0,
            target_id: 2,
            lag_comp_enabled: true,
        }
    }

    fn legacy_shot_debug() -> LegacyShotDebugEventV1 {
        let current = shot_debug();
        LegacyShotDebugEventV1 {
            shot_id: current.shot_id,
            hit_actual: current.hit_actual,
            hit_with_rewind: current.hit_with_rewind,
            hit_without_rewind: current.hit_without_rewind,
            rewind_ms: current.rewind_ms,
            rewind_ticks: current.rewind_ticks,
            client_origin: current.client_origin,
            shot_dir: current.shot_dir,
            live_target_pos: current.live_target_pos,
            rewound_target_pos: current.rewound_target_pos,
            target_radius: current.target_radius,
            delta_px: current.delta_px,
            target_id: current.target_id,
            lag_comp_enabled: current.lag_comp_enabled,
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
        assert_eq!(decoded.render_time_ms, 899);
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

    #[test]
    fn client_message_roundtrips_and_classifies_reliability() {
        let input = ClientMessage::Input(packet(4));
        let bytes = bincode::serialize(&input).unwrap();
        assert_eq!(bincode::deserialize::<ClientMessage>(&bytes).unwrap(), input);
        assert_eq!(input.reliability(), Reliability::Unreliable);

        let link = ClientMessage::SetLinkSimulation {
            rtt_ms: 120,
            loss_pct: 5,
            lag_comp_enabled: true,
        };
        let bytes = bincode::serialize(&link).unwrap();
        assert_eq!(bincode::deserialize::<ClientMessage>(&bytes).unwrap(), link);
        assert_eq!(link.reliability(), Reliability::Reliable);

        let ping = ClientMessage::Ping { nonce: 7 };
        assert_eq!(ping.reliability(), Reliability::Reliable);
    }

    #[test]
    fn server_messages_roundtrip() {
        let welcome = ServerMessage::Welcome {
            player_id: 2,
            room_id: "sandbox_1".to_owned(),
            tick_rate_hz: 128,
            max_rewind_ms: 250,
            protocol_version: PROTOCOL_VERSION,
        };
        let bytes = bincode::serialize(&welcome).unwrap();
        assert_eq!(
            bincode::deserialize::<ServerMessage>(&bytes).unwrap(),
            welcome
        );
        assert_eq!(welcome.reliability(), Reliability::Reliable);

        let snapshot = ServerMessage::Snapshot(snapshot());
        assert_eq!(snapshot.reliability(), Reliability::Unreliable);

        let debug = ServerMessage::ShotDebug(shot_debug());
        let bytes = bincode::serialize(&debug).unwrap();
        assert_eq!(
            bincode::deserialize::<ServerMessage>(&bytes).unwrap(),
            debug
        );
        assert_eq!(debug.reliability(), Reliability::Reliable);

        let telemetry = ServerMessage::Telemetry(ServerTelemetry {
            tick_rate_hz: 128,
            tick_jitter_us: 45,
            server_time_ms: 1_000,
            rewind_buffer_ms: 500,
            rewind_buffer_ticks: 64,
        });
        let bytes = bincode::serialize(&telemetry).unwrap();
        assert_eq!(
            bincode::deserialize::<ServerMessage>(&bytes).unwrap(),
            telemetry
        );

        let pong = ServerMessage::Pong {
            nonce: 5,
            server_time_ms: 1_001,
        };
        let bytes = bincode::serialize(&pong).unwrap();
        assert_eq!(bincode::deserialize::<ServerMessage>(&bytes).unwrap(), pong);
    }

    #[test]
    fn legacy_v1_shot_debug_still_decodes() {
        // Wire bytes produced by a v1 server (no shooter_id field).
        let legacy = LegacyServerMessageV1::ShotDebug(legacy_shot_debug());
        let bytes = bincode::serialize(&legacy).unwrap();
        let decoded = deserialize_server_message(&bytes, Some(1)).unwrap();
        let ServerMessage::ShotDebug(debug) = decoded else {
            panic!("expected shot debug");
        };
        assert_eq!(debug.shot_id, 9);
        assert_eq!(debug.shooter_id, LEGACY_SHOT_SHOOTER_ID);
        assert!(debug.hit_actual);
        assert!(debug.lag_comp_enabled);
        assert_eq!(debug.rewound_target_pos, Vec2::new(3.0, 0.0));
    }

    #[test]
    fn v2_shot_debug_uses_negotiated_layout() {
        let bytes = bincode::serialize(&ServerMessage::ShotDebug(shot_debug())).unwrap();
        assert_eq!(
            deserialize_server_message(&bytes, Some(PROTOCOL_VERSION)).unwrap(),
            ServerMessage::ShotDebug(shot_debug())
        );
    }

    #[test]
    fn link_simulation_is_clamped_server_side() {
        assert_eq!(clamp_link_simulation(0, 0), (0, 0));
        assert_eq!(clamp_link_simulation(120, 5), (120, 5));
        assert_eq!(clamp_link_simulation(250, 10), (250, 10));
        assert_eq!(clamp_link_simulation(u16::MAX, u8::MAX), (250, 10));
    }
}
