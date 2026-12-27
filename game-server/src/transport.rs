//! WebSocket-backed [`TransportChannel`] with an isolated per-client fault injector.
//!
//! The game loop never knows about WebSockets: it only sees framed `Bytes`
//! datagrams, a reliability hint and session link stats.  Inbound/outbound
//! simulated delay queues and packet loss live entirely in this wrapper.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use game_common::clamp_link_simulation;
use netcode_core::{LinkStats, Reliability, SendError, TransportChannel};
use tokio::sync::mpsc;

use crate::metrics::Metrics;

const MAX_PENDING_QUEUE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinkConfig {
    rtt_ms: u16,
    loss_pct: u8,
    lag_comp_enabled: bool,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            rtt_ms: 0,
            loss_pct: 0,
            lag_comp_enabled: true,
        }
    }
}

#[derive(Debug, Default)]
struct TransportInner {
    config: LinkConfig,
    stats: LinkStats,
    inbound_due: VecDeque<(Instant, Bytes)>,
    inbound_ready: VecDeque<Bytes>,
    outbound_due: VecDeque<(Instant, Bytes)>,
}

impl TransportInner {
    fn new() -> Self {
        Self {
            config: LinkConfig::default(),
            stats: LinkStats {
                lag_comp_enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn sync_stats(&mut self) {
        self.stats.rtt_ms = self.config.rtt_ms;
        self.stats.loss_pct = self.config.loss_pct;
        self.stats.lag_comp_enabled = self.config.lag_comp_enabled;
    }
}

pub struct WsClientTransport {
    inner: Mutex<TransportInner>,
    outbound_tx: mpsc::Sender<Bytes>,
    metrics: Arc<Metrics>,
}

impl WsClientTransport {
    pub fn new(outbound_tx: mpsc::Sender<Bytes>, metrics: Arc<Metrics>) -> Self {
        Self {
            inner: Mutex::new(TransportInner::new()),
            outbound_tx,
            metrics,
        }
    }

    /// Apply a (already clamped) per-session simulation profile.
    pub fn configure_link(&self, rtt_ms: u16, loss_pct: u8, lag_comp_enabled: bool) {
        let (rtt_ms, loss_pct) = clamp_link_simulation(rtt_ms, loss_pct);
        let mut inner = self.inner.lock().expect("transport mutex poisoned");
        inner.config = LinkConfig {
            rtt_ms,
            loss_pct,
            lag_comp_enabled,
        };
        inner.sync_stats();
    }

    /// Ingest a validated inbound binary frame from the WebSocket read task.
    pub fn feed_inbound(&self, payload: Bytes, reliability: Reliability) {
        let mut inner = self.inner.lock().expect("transport mutex poisoned");
        inner.stats.packets_received += 1;

        if reliability == Reliability::Unreliable {
            if inner.config.loss_pct > 0
                && fastrand::u8(0..100) < inner.config.loss_pct
            {
                inner.stats.simulated_drops_in += 1;
                self.metrics.record_sim_drop("in");
                return;
            }

            let delay = Duration::from_millis(u64::from(inner.config.rtt_ms) / 2);
            if !delay.is_zero() {
                if inner.inbound_due.len() < MAX_PENDING_QUEUE {
                    inner.inbound_due.push_back((Instant::now() + delay, payload));
                }
                return;
            }
        }

        if inner.inbound_ready.len() < MAX_PENDING_QUEUE {
            inner.inbound_ready.push_back(payload);
        }
    }

    fn send_now(&self, payload: Bytes) -> Result<(), SendError> {
        self.outbound_tx.try_send(payload).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => SendError::Backpressure,
            mpsc::error::TrySendError::Closed(_) => SendError::Closed,
        })
    }

    fn flush_outbound(&self, inner: &mut TransportInner) {
        let now = Instant::now();
        while inner
            .outbound_due
            .front()
            .is_some_and(|(due, _)| *due <= now)
        {
            let (_, payload) = inner.outbound_due.pop_front().expect("front checked");
            if let Err(err) = self.send_now(payload) {
                tracing::debug!("dropping delayed outbound packet: {err}");
            }
        }
    }

    fn flush_inbound(inner: &mut TransportInner) {
        let now = Instant::now();
        while inner
            .inbound_due
            .front()
            .is_some_and(|(due, _)| *due <= now)
        {
            let (_, payload) = inner.inbound_due.pop_front().expect("front checked");
            if inner.inbound_ready.len() < MAX_PENDING_QUEUE {
                inner.inbound_ready.push_back(payload);
            }
        }
    }
}

impl TransportChannel for WsClientTransport {
    fn try_send(&self, payload: Bytes, reliability: Reliability) -> Result<(), SendError> {
        let mut inner = self.inner.lock().expect("transport mutex poisoned");
        inner.stats.packets_sent += 1;
        self.flush_outbound(&mut inner);

        if reliability == Reliability::Unreliable {
            if inner.config.loss_pct > 0
                && fastrand::u8(0..100) < inner.config.loss_pct
            {
                inner.stats.simulated_drops_out += 1;
                self.metrics.record_sim_drop("out");
                return Ok(());
            }

            let delay = Duration::from_millis(u64::from(inner.config.rtt_ms) / 2);
            if !delay.is_zero() {
                if inner.outbound_due.len() < MAX_PENDING_QUEUE {
                    inner.outbound_due.push_back((Instant::now() + delay, payload));
                } else {
                    return Err(SendError::Backpressure);
                }
                return Ok(());
            }
        }

        self.send_now(payload)
    }

    fn poll_recv(&self) -> Option<Bytes> {
        let mut inner = self.inner.lock().expect("transport mutex poisoned");
        Self::flush_inbound(&mut inner);
        self.flush_outbound(&mut inner);
        inner.inbound_ready.pop_front()
    }

    fn link_stats(&self) -> LinkStats {
        let mut inner = self.inner.lock().expect("transport mutex poisoned");
        inner.sync_stats();
        inner.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(capacity: usize) -> (Arc<WsClientTransport>, mpsc::Receiver<Bytes>, Arc<Metrics>) {
        let metrics = Arc::new(Metrics::new().unwrap());
        let (tx, rx) = mpsc::channel(capacity);
        (Arc::new(WsClientTransport::new(tx, metrics.clone())), rx, metrics)
    }

    #[test]
    fn configure_link_clamps_limits() {
        let (transport, _rx, _metrics) = transport(4);
        transport.configure_link(10_000, 99, false);
        let stats = transport.link_stats();
        assert_eq!(stats.rtt_ms, 250);
        assert_eq!(stats.loss_pct, 10);
        assert!(!stats.lag_comp_enabled);
    }

    #[test]
    fn unreliable_inbound_is_delayed_but_reliable_is_immediate() {
        let (transport, _rx, _metrics) = transport(4);
        transport.configure_link(100, 0, true);

        transport.feed_inbound(Bytes::from_static(b"reliable"), Reliability::Reliable);
        transport.feed_inbound(Bytes::from_static(b"input"), Reliability::Unreliable);

        assert_eq!(transport.poll_recv(), Some(Bytes::from_static(b"reliable")));
        assert_eq!(transport.poll_recv(), None);

        std::thread::sleep(Duration::from_millis(55));
        assert_eq!(transport.poll_recv(), Some(Bytes::from_static(b"input")));
    }

    #[test]
    fn unreliable_outbound_is_delayed_and_flushed_by_poll() {
        let (transport, mut rx, _metrics) = transport(4);
        transport.configure_link(100, 0, true);

        transport
            .try_send(Bytes::from_static(b"snapshot"), Reliability::Unreliable)
            .unwrap();
        assert!(rx.try_recv().is_err());

        std::thread::sleep(Duration::from_millis(55));
        assert_eq!(transport.poll_recv(), None);
        assert_eq!(rx.try_recv().unwrap(), Bytes::from_static(b"snapshot"));
    }

    #[test]
    fn loss_drops_only_unreliable_and_counts_both_metrics_and_stats() {
        let (transport, mut rx, metrics) = transport(2048);
        transport.configure_link(0, 10, true);

        for _ in 0..500 {
            transport.feed_inbound(Bytes::from_static(b"in"), Reliability::Unreliable);
        }
        let mut received_in = 0;
        while transport.poll_recv().is_some() {
            received_in += 1;
        }
        assert!(received_in < 500);
        assert!(transport.link_stats().simulated_drops_in > 0);
        let in_drops = transport.link_stats().simulated_drops_in;
        assert_eq!(received_in + in_drops, 500);

        // Reliable control frames are never dropped by the fault injector.
        for i in 0..100u8 {
            transport.feed_inbound(Bytes::from(vec![i]), Reliability::Reliable);
        }
        let mut reliable_received = 0;
        while transport.poll_recv().is_some() {
            reliable_received += 1;
        }
        assert_eq!(reliable_received, 100);

        // Outbound unreliable loss.
        let mut sent_ok = 0;
        for _ in 0..500 {
            transport
                .try_send(Bytes::from_static(b"out"), Reliability::Unreliable)
                .unwrap();
        }
        while let Ok(_) = rx.try_recv() {
            sent_ok += 1;
        }
        transport
            .try_send(Bytes::from_static(b"reliable-out"), Reliability::Reliable)
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), Bytes::from_static(b"reliable-out"));
        assert!(sent_ok < 500);
        assert_eq!(sent_ok as u64 + transport.link_stats().simulated_drops_out, 500);

        let rendered = metrics.render().unwrap();
        assert!(rendered.contains("game_packets_dropped_sim_total{direction=\"in\"}"));
        assert!(rendered.contains("game_packets_dropped_sim_total{direction=\"out\"}"));
    }
}
