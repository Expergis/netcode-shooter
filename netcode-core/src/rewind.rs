//! Generic lag-compensation time-rewind engine skeleton.

use crate::ring_buffer::RingBuffer;

/// Trait for snapshot types that store a timestamp in milliseconds.
pub trait Timestamped {
    fn timestamp_ms(&self) -> u64;
}

/// Generic time-rewind lag compensation engine.
pub struct TimeRewindEngine;

impl TimeRewindEngine {
    /// Rewinds world state in `ring_buffer` to `target_timestamp_ms`,
    /// interpolates between bracketing snapshots using `interpolate`, and executes `query`.
    pub fn rewind_and_query<S, const N: usize, RewoundState, HitResult>(
        ring_buffer: &RingBuffer<S, N>,
        target_timestamp_ms: u64,
        max_rewind_ms: u64,
        interpolate: impl FnOnce(&S, &S, f32) -> RewoundState,
        query: impl FnOnce(&RewoundState) -> Option<HitResult>,
    ) -> Option<HitResult>
    where
        S: Timestamped,
    {
        let newest = ring_buffer.newest()?;
        let newest_ts = newest.timestamp_ms();

        if newest_ts.saturating_sub(target_timestamp_ms) > max_rewind_ms {
            return None;
        }

        // A shot cannot be in the future relative to stored history.
        // Clamp it to the newest snapshot we have.
        let target_timestamp_ms = target_timestamp_ms.min(newest_ts);

        let mut before: Option<&S> = None;
        let mut after: Option<&S> = None;

        for snapshot in ring_buffer.iter() {
            let timestamp = snapshot.timestamp_ms();
            if timestamp <= target_timestamp_ms {
                match before {
                    Some(previous) if timestamp <= previous.timestamp_ms() => {} // Snapshot is older/equal so don't replace it
                    _ => before = Some(snapshot), // replace in every other case
                }
            }
            if timestamp >= target_timestamp_ms {
                match after {
                    Some(next) if timestamp >= next.timestamp_ms() => {} // Snapshot is newer/equal so don't replace it
                    _ => after = Some(snapshot),
                }
            }
        }

        let before = before?;
        let after = after?;

        let span = after.timestamp_ms().saturating_sub(before.timestamp_ms());

        let t = if span == 0 {
            0.0
        } else {
            let numerator = target_timestamp_ms.saturating_sub(before.timestamp_ms());

            (numerator as f32 / span as f32).clamp(0.0, 1.0)
        };
        let rewound_state = interpolate(before, after, t);
        query(&rewound_state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Debug)]
    struct DummySnapshot {
        ts: u64,
        value: f32,
    }

    impl Timestamped for DummySnapshot {
        fn timestamp_ms(&self) -> u64 {
            self.ts
        }
    }

    fn snap(ts: u64, value: f32) -> DummySnapshot {
        DummySnapshot { ts, value }
    }

    fn rewind_value(
        buf: &RingBuffer<DummySnapshot, 4>,
        target: u64,
        max_rewind: u64,
    ) -> Option<f32> {
        TimeRewindEngine::rewind_and_query(
            buf,
            target,
            max_rewind,
            |before, after, t| before.value + (after.value - before.value) * t,
            |value| Some(*value),
        )
    }

    fn approx(a: f32, b: f32) {
        assert!(
            (a - b).abs() <= 1e-4,
            "expected {a} to approximately equal {b}"
        );
    }

    #[test]
    fn test_rewind_empty_buffer_returns_none() {
        let buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        let result =
            TimeRewindEngine::rewind_and_query(&buf, 100, 1000, |b, _, _| b.value, |_| Some(()));
        assert_eq!(result, None);
    }

    #[test]
    fn interpolates_between_bracketing_snapshots() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(1100, 20.0));
        buf.push(snap(1400, 50.0));

        approx(rewind_value(&buf, 1050, 1000).unwrap(), 15.0);
        approx(rewind_value(&buf, 1250, 1000).unwrap(), 35.0);
    }

    #[test]
    fn target_exactly_on_snapshot_returns_that_snapshot() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(1100, 20.0));
        buf.push(snap(1400, 50.0));

        approx(rewind_value(&buf, 1000, 1000).unwrap(), 10.0);
        approx(rewind_value(&buf, 1100, 1000).unwrap(), 20.0);
        approx(rewind_value(&buf, 1400, 1000).unwrap(), 50.0);
    }

    #[test]
    fn rejects_shot_older_than_max_rewind_without_calling_closures() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(2000, 20.0));

        let interpolate_calls = Cell::new(0);
        let query_calls = Cell::new(0);
        let result = TimeRewindEngine::rewind_and_query(
            &buf,
            999, // newest (2000) - target (999) = 1001 > 1000
            1000,
            |before, after, t| {
                interpolate_calls.set(interpolate_calls.get() + 1);
                before.value + (after.value - before.value) * t
            },
            |value| {
                query_calls.set(query_calls.get() + 1);
                Some(*value)
            },
        );

        assert_eq!(result, None);
        assert_eq!(interpolate_calls.get(), 0);
        assert_eq!(query_calls.get(), 0);
    }

    #[test]
    fn accepts_target_exactly_at_max_rewind_boundary() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(2000, 20.0));

        approx(rewind_value(&buf, 1000, 1000).unwrap(), 10.0);
        assert_eq!(rewind_value(&buf, 999, 1000), None);
    }

    #[test]
    fn rejects_target_before_oldest_snapshot() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(1100, 20.0));

        // Within max_rewind, but there is no "before" snapshot.
        assert_eq!(rewind_value(&buf, 900, 1000), None);
    }

    #[test]
    fn clamps_target_after_newest_snapshot_to_newest() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(1100, 20.0));

        // Future targets are clamped to the newest snapshot.
        approx(rewind_value(&buf, 1200, 1000).unwrap(), 20.0);
        approx(rewind_value(&buf, u64::MAX, 1000).unwrap(), 20.0);
    }

    #[test]
    fn query_returning_none_yields_none() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));

        let result: Option<bool> = TimeRewindEngine::rewind_and_query(
            &buf,
            1000,
            1000,
            |before, after, t| before.value + (after.value - before.value) * t,
            |_| None,
        );
        assert_eq!(result, None);
    }

    #[test]
    fn query_receives_interpolated_state() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(1100, 20.0));

        let seen = Cell::new(0.0f32);
        let result = TimeRewindEngine::rewind_and_query(
            &buf,
            1050,
            1000,
            |before, after, t| before.value + (after.value - before.value) * t,
            |value| {
                seen.set(*value);
                Some(true)
            },
        );

        assert_eq!(result, Some(true));
        approx(seen.get(), 15.0);
    }

    #[test]
    fn ring_buffer_wrap_around_still_interpolates_recent_snapshots() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(100, 1.0));
        buf.push(snap(200, 2.0));
        buf.push(snap(300, 3.0));
        buf.push(snap(400, 4.0));
        buf.push(snap(500, 5.0)); // overwrites ts=100

        assert_eq!(rewind_value(&buf, 100, 1000), None);
        approx(rewind_value(&buf, 350, 1000).unwrap(), 3.5);
        approx(rewind_value(&buf, 500, 1000).unwrap(), 5.0);
    }

    #[test]
    fn zero_max_rewind_only_allows_newest_timestamp() {
        let mut buf: RingBuffer<DummySnapshot, 4> = RingBuffer::new();
        buf.push(snap(1000, 10.0));
        buf.push(snap(2000, 20.0));

        assert_eq!(rewind_value(&buf, 1999, 0), None);
        approx(rewind_value(&buf, 2000, 0).unwrap(), 20.0);
    }
}
