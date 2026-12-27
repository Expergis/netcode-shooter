//! Transport-agnostic datagram networking abstraction.
//!
//! The simulation loop only ever sees framed binary datagrams and a small
//! reliability hint.  A concrete transport can be a WebSocket connection, a
//! future WebTransport datagram channel, raw UDP, or an in-memory test double.

use std::fmt;
use std::net::SocketAddr;

use bytes::Bytes;

/// Delivery class for a framed binary packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reliability {
    /// Snapshots, player inputs and transient effects.  May be delayed or
    /// dropped by the server-side fault injector / real network.
    Unreliable,
    /// Session control, room metadata and shot debug events.  Never dropped
    /// by the simulated fault injector.
    Reliable,
}

/// Error returned when a transport cannot accept a packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The underlying connection is closed.
    Closed,
    /// The outbound queue is full or back-pressured.
    Backpressure,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "transport connection is closed"),
            Self::Backpressure => write!(f, "transport outbound queue is full"),
        }
    }
}

impl std::error::Error for SendError {}

/// Snapshot of per-session link / fault-injection metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinkStats {
    pub rtt_ms: u16,
    pub loss_pct: u8,
    pub lag_comp_enabled: bool,
    pub packets_sent: u64,
    pub packets_received: u64,
    pub simulated_drops_in: u64,
    pub simulated_drops_out: u64,
}

/// Minimal transport channel used by the game simulation.
pub trait TransportChannel: Send + Sync {
    /// Send a framed binary packet (may be delayed or dropped by fault injector).
    fn try_send(&self, payload: Bytes, reliability: Reliability) -> Result<(), SendError>;

    /// Pop next received packet ready for the current server tick.
    fn poll_recv(&self) -> Option<Bytes>;

    /// Optional RTT/drop metrics handle for the session.
    fn link_stats(&self) -> LinkStats;
}

/// An unbuffered, non-blocking datagram transport interface (legacy UDP abstraction).
pub trait DatagramTransport {
    type Error: std::fmt::Debug;

    /// Attempt to receive a single datagram without blocking.
    ///
    /// - Returns `Ok(Some((bytes_read, peer_addr)))` when a datagram is available.
    /// - Returns `Ok(None)` when no datagrams are queued (equivalent to WouldBlock).
    fn try_recv_from(&mut self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>, Self::Error>;

    /// Send a datagram packet to a target peer.
    fn send_to(&mut self, buf: &[u8], target: SocketAddr) -> Result<usize, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct MockTransport {
        outbound: Mutex<VecDeque<(Bytes, Reliability)>>,
        inbound: Mutex<VecDeque<Bytes>>,
    }

    impl TransportChannel for MockTransport {
        fn try_send(&self, payload: Bytes, reliability: Reliability) -> Result<(), SendError> {
            self.outbound
                .lock()
                .unwrap()
                .push_back((payload, reliability));
            Ok(())
        }

        fn poll_recv(&self) -> Option<Bytes> {
            self.inbound.lock().unwrap().pop_front()
        }

        fn link_stats(&self) -> LinkStats {
            LinkStats {
                rtt_ms: 42,
                loss_pct: 3,
                lag_comp_enabled: true,
                ..Default::default()
            }
        }
    }

    #[test]
    fn transport_channel_roundtrips_framed_datagrams_with_reliability() {
        let transport = MockTransport {
            outbound: Mutex::new(VecDeque::new()),
            inbound: Mutex::new(VecDeque::from([Bytes::from_static(b"snapshot")])),
        };

        transport
            .try_send(Bytes::from_static(b"input"), Reliability::Unreliable)
            .unwrap();
        transport
            .try_send(Bytes::from_static(b"welcome"), Reliability::Reliable)
            .unwrap();

        let outbound: Vec<_> = transport.outbound.lock().unwrap().drain(..).collect();
        assert_eq!(
            outbound,
            vec![
                (Bytes::from_static(b"input"), Reliability::Unreliable),
                (Bytes::from_static(b"welcome"), Reliability::Reliable),
            ]
        );
        assert_eq!(transport.poll_recv(), Some(Bytes::from_static(b"snapshot")));
        assert_eq!(transport.poll_recv(), None);
        assert_eq!(transport.link_stats().rtt_ms, 42);
        assert!(transport.link_stats().lag_comp_enabled);
    }

    #[test]
    fn send_error_formats_clearly() {
        assert!(SendError::Closed.to_string().contains("closed"));
        assert!(SendError::Backpressure.to_string().contains("full"));
    }
}
