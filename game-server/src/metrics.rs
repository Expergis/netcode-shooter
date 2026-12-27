//! Prometheus metrics registry and low-cardinality instruments.

use std::time::Duration;

use anyhow::Result;
use prometheus::{
    Encoder, Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, Opts, Registry,
    TextEncoder,
};

use crate::room::TICK_BUDGET;

#[derive(Debug)]
pub struct Metrics {
    registry: Registry,
    pub active_rooms: IntGauge,
    pub active_clients: IntGauge,
    pub tick_duration_seconds: Histogram,
    pub tick_overruns_total: IntCounter,
    pub snapshots_sent_total: IntCounter,
    pub packets_dropped_sim_total: IntCounterVec,
    pub shots_total: IntCounterVec,
    pub hits_total: IntCounterVec,
    pub rewind_depth_ms: Histogram,
    pub ws_rejections_total: IntCounterVec,
}

impl Metrics {
    pub fn new() -> Result<Self> {
        let registry = Registry::new();

        let active_rooms = IntGauge::with_opts(Opts::new(
            "game_active_rooms",
            "Number of active game rooms",
        ))?;
        let active_clients = IntGauge::with_opts(Opts::new(
            "game_active_clients",
            "Number of connected game clients",
        ))?;
        let tick_duration_seconds = Histogram::with_opts(
            HistogramOpts::new(
                "game_tick_duration_seconds",
                "Duration of a single 128 Hz room simulation tick",
            )
            .buckets(vec![
                0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.0078125, 0.01,
            ]),
        )?;
        let tick_overruns_total = IntCounter::with_opts(Opts::new(
            "game_tick_overruns_total",
            "Ticks taking longer than the 7.8125 ms budget",
        ))?;
        let snapshots_sent_total = IntCounter::with_opts(Opts::new(
            "game_snapshots_sent_total",
            "Snapshots accepted by the transport for delivery",
        ))?;
        let packets_dropped_sim_total = IntCounterVec::new(
            Opts::new(
                "game_packets_dropped_sim_total",
                "Packets dropped by the simulated fault injector",
            ),
            &["direction"],
        )?;
        let shots_total = IntCounterVec::new(
            Opts::new("game_shots_total", "Shots evaluated by lag compensation"),
            &["lag_comp"],
        )?;
        let hits_total = IntCounterVec::new(
            Opts::new("game_hits_total", "Shot hit outcomes"),
            &["result"],
        )?;
        let rewind_depth_ms = Histogram::with_opts(
            HistogramOpts::new(
                "game_rewind_depth_ms",
                "Actual rewind depth applied to shots in milliseconds",
            )
            .buckets(vec![0.0, 10.0, 25.0, 50.0, 100.0, 150.0, 200.0, 250.0]),
        )?;
        let ws_rejections_total = IntCounterVec::new(
            Opts::new(
                "game_ws_rejections_total",
                "WebSocket/HTTP rejections by reason",
            ),
            &["reason"],
        )?;

        // Pre-initialise bounded label sets so dashboards see zero-valued series.
        for direction in ["in", "out"] {
            packets_dropped_sim_total.with_label_values(&[direction]);
        }
        for lag_comp in ["on", "off"] {
            shots_total.with_label_values(&[lag_comp]);
        }
        for result in ["hit", "miss", "saved_by_rewind"] {
            hits_total.with_label_values(&[result]);
        }
        for reason in ["origin", "cap_rooms", "cap_ip", "rate_limit", "bad_frame"] {
            ws_rejections_total.with_label_values(&[reason]);
        }

        registry.register(Box::new(active_rooms.clone()))?;
        registry.register(Box::new(active_clients.clone()))?;
        registry.register(Box::new(tick_duration_seconds.clone()))?;
        registry.register(Box::new(tick_overruns_total.clone()))?;
        registry.register(Box::new(snapshots_sent_total.clone()))?;
        registry.register(Box::new(packets_dropped_sim_total.clone()))?;
        registry.register(Box::new(shots_total.clone()))?;
        registry.register(Box::new(hits_total.clone()))?;
        registry.register(Box::new(rewind_depth_ms.clone()))?;
        registry.register(Box::new(ws_rejections_total.clone()))?;

        Ok(Self {
            registry,
            active_rooms,
            active_clients,
            tick_duration_seconds,
            tick_overruns_total,
            snapshots_sent_total,
            packets_dropped_sim_total,
            shots_total,
            hits_total,
            rewind_depth_ms,
            ws_rejections_total,
        })
    }

    pub fn record_tick(&self, duration: Duration) {
        self.tick_duration_seconds
            .observe(duration.as_secs_f64());
        if duration > TICK_BUDGET {
            self.tick_overruns_total.inc();
        }
    }

    pub fn record_sim_drop(&self, direction: &str) {
        self.packets_dropped_sim_total
            .with_label_values(&[direction])
            .inc();
    }

    pub fn record_shot(&self, lag_comp_enabled: bool, hit: bool, saved_by_rewind: bool, rewind_ms: u32) {
        self.shots_total
            .with_label_values(&[if lag_comp_enabled { "on" } else { "off" }])
            .inc();
        let result = if saved_by_rewind {
            "saved_by_rewind"
        } else if hit {
            "hit"
        } else {
            "miss"
        };
        self.hits_total.with_label_values(&[result]).inc();
        self.rewind_depth_ms.observe(rewind_ms as f64);
    }

    pub fn record_ws_rejection(&self, reason: &str) {
        self.ws_rejections_total
            .with_label_values(&[reason])
            .inc();
    }

    pub fn render(&self) -> Result<String> {
        let encoder = TextEncoder::new();
        let mut out = Vec::new();
        encoder.encode(&self.registry.gather(), &mut out)?;
        Ok(String::from_utf8(out)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_render_expected_names_and_labels() {
        let metrics = Metrics::new().unwrap();
        metrics.active_rooms.set(2);
        metrics.active_clients.set(3);
        metrics.record_tick(Duration::from_micros(100));
        metrics.record_tick(TICK_BUDGET + Duration::from_micros(1));
        metrics.snapshots_sent_total.inc();
        metrics.record_sim_drop("in");
        metrics.record_shot(true, true, true, 50);
        metrics.record_shot(false, false, false, 0);
        metrics.record_ws_rejection("origin");

        let rendered = metrics.render().unwrap();
        for expected in [
            "game_active_rooms 2",
            "game_active_clients 3",
            "game_tick_duration_seconds_bucket",
            "game_tick_overruns_total 1",
            "game_snapshots_sent_total 1",
            "game_packets_dropped_sim_total{direction=\"in\"} 1",
            "game_shots_total{lag_comp=\"on\"} 1",
            "game_shots_total{lag_comp=\"off\"} 1",
            "game_hits_total{result=\"saved_by_rewind\"} 1",
            "game_hits_total{result=\"miss\"} 1",
            "game_rewind_depth_ms_bucket",
            "game_ws_rejections_total{reason=\"origin\"} 1",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
    }
}
