//! Input pacing (VOICE-10, VOICE req. 62): a token bucket refilling at 1.15x real time, holding at
//! most 3 s and starting full. When the stream falls over 100 ms behind real time with nothing
//! pending, silence fills the gap within the bucket. Over 3 s of pending input fails the session;
//! before the session starts, nothing drains input, so only the newest 3 s are kept instead.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::MODEL_BYTES_PER_SECOND;

const SAMPLE_BYTES: usize = size_of::<i16>();
const SAMPLE_RATE: u128 = (MODEL_BYTES_PER_SECOND / SAMPLE_BYTES) as u128;
const REFILL_RATE: u128 = SAMPLE_RATE * 23 / 20;
// Count billionths of a sample: one nanosecond advances SAMPLE_RATE units of audio time and
// refills REFILL_RATE units of capacity, without rounding either carry at chunk boundaries.
const UNITS_PER_SAMPLE: u128 = Duration::from_secs(1).as_nanos();
const HOLD_BYTES: usize = 3 * MODEL_BYTES_PER_SECOND;
const HOLD: u128 = units_for_bytes(HOLD_BYTES);
const BEHIND: u128 = Duration::from_millis(100).as_nanos() * SAMPLE_RATE;

/// Pending input beyond the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Overflow;

#[derive(Debug)]
pub(crate) struct Pacer {
    tokens: u128,
    started: Instant,
    refilled_ns: u128,
    pending: VecDeque<u8>,
    /// Audio time sent so far, in sample units since `started`.
    clock: u128,
}

const fn units_for_bytes(bytes: usize) -> u128 {
    (bytes / SAMPLE_BYTES) as u128 * UNITS_PER_SAMPLE
}

fn bucket_bytes(units: u128) -> usize {
    // Callers cap units at HOLD, so the quotient never exceeds 72,000 samples.
    (units / UNITS_PER_SAMPLE) as usize * SAMPLE_BYTES
}

impl Pacer {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            tokens: HOLD,
            started: now,
            refilled_ns: 0,
            pending: VecDeque::new(),
            clock: 0,
        }
    }

    /// Queues input.
    pub(crate) fn push(&mut self, pcm: &[u8]) -> Result<(), Overflow> {
        self.pending.extend(pcm);
        if self.pending.len() > HOLD_BYTES {
            return Err(Overflow);
        }
        Ok(())
    }

    /// Queues input while nothing can drain it (the session is starting): beyond 3 s the oldest
    /// input is dropped instead of failing, and the clock moves past it so no silence replaces it.
    pub(crate) fn keep_newest(&mut self, pcm: &[u8]) {
        self.pending.extend(pcm);
        // Whole samples only.
        let dropped = self
            .pending
            .len()
            .saturating_sub(HOLD_BYTES)
            .next_multiple_of(SAMPLE_BYTES);
        self.pending.drain(..dropped);
        self.clock += units_for_bytes(dropped);
    }

    /// Pending bytes.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }

    /// What may go out now (always an even number of bytes).
    pub(crate) fn pull(&mut self, now: Instant) -> Vec<u8> {
        let now_ns = now.saturating_duration_since(self.started).as_nanos();
        let elapsed = now_ns.saturating_sub(self.refilled_ns);
        self.refilled_ns = now_ns;
        self.tokens = (self.tokens + elapsed * REFILL_RATE).min(HOLD);
        let now_audio = now_ns * SAMPLE_RATE;
        let gap = now_audio.saturating_sub(self.clock);
        if self.pending.is_empty() && gap > BEHIND {
            let fill = bucket_bytes(gap.min(self.tokens));
            self.pending.extend(std::iter::repeat_n(0u8, fill));
            if fill == 0 {
                // No tokens left to pad: move the clock so the gap is not padded twice.
                self.clock = now_audio;
            }
        }
        let allowed = bucket_bytes(self.tokens).min(self.pending.len()) & !1;
        let sent = units_for_bytes(allowed);
        self.tokens -= sent;
        let out: Vec<u8> = self.pending.drain(..allowed).collect();
        self.clock += sent;
        self.clock = self.clock.max(now_audio.saturating_sub(HOLD));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_full_then_holds_the_rate() {
        let t0 = Instant::now();
        let mut p = Pacer::new(t0);
        // 2.5 s of lead-in goes out at once: the bucket starts full.
        p.push(&vec![1u8; 120_000]).unwrap();
        assert_eq!(p.pull(t0).len(), 120_000);
        // Feed 2x real time for 20 s; output may not exceed the remaining bucket plus 1.15x.
        let mut sent = 0usize;
        for i in 1..=1000u32 {
            let now = t0 + Duration::from_millis(20) * i;
            if p.pending() < 100_000 {
                p.push(&vec![1u8; 1920]).unwrap();
            }
            sent += p.pull(now).len();
        }
        assert_eq!(sent, 24_000 + 20 * 55_200);
    }

    #[test]
    fn pads_silence_when_behind_and_fails_over_three_seconds() {
        let t0 = Instant::now();
        let mut p = Pacer::new(t0);
        let out = p.pull(t0 + Duration::from_millis(500));
        assert!(out.len() >= 19_000 && out.iter().all(|&b| b == 0));
        assert_eq!(p.push(&vec![0u8; 150_000]), Err(Overflow));
    }

    #[test]
    fn refill_carries_fractional_samples_between_pulls() {
        let t0 = Instant::now();
        let mut p = Pacer::new(t0);
        p.push(&vec![0; 144_000]).unwrap();
        assert_eq!(p.pull(t0).len(), 144_000);
        let sample = [17, 23];
        p.push(&sample).unwrap();

        // At 27,600 samples/s, the first whole sample refills at 36,232 ns.
        for ns in [18_116, 36_231] {
            assert_eq!(p.pull(t0 + Duration::from_nanos(ns)), [] as [u8; 0]);
        }
        assert_eq!(p.pull(t0 + Duration::from_nanos(36_232)), sample);
    }

    #[test]
    fn silence_gap_starts_at_the_same_time_regardless_of_chunks() {
        let t0 = Instant::now();
        for samples in [1, 3, 8, 240] {
            let mut p = Pacer::new(t0);
            let chunk = vec![1; 2 * samples];
            for _ in 0..240 / samples {
                p.push(&chunk).unwrap();
                assert_eq!(p.pull(t0), chunk);
            }

            // 240 samples are exactly 10 ms. The gap must be strictly over 100 ms.
            let limit = t0 + Duration::from_millis(110);
            assert!(p.pull(limit).is_empty(), "{samples} samples per chunk");
            assert_eq!(
                p.pull(limit + Duration::from_nanos(1)),
                vec![0; 4800],
                "{samples} samples per chunk"
            );
        }
    }

    #[test]
    fn keeps_the_newest_three_seconds_while_starting() {
        let t0 = Instant::now();
        let mut p = Pacer::new(t0);
        // 5 s of input while the session starts: the oldest 2 s go, nothing fails.
        for i in 0..250u8 {
            p.keep_newest(&[i; 960]);
        }
        assert_eq!(p.pending(), 144_000);
        let out = p.pull(t0 + Duration::from_secs(5));
        assert_eq!(out.len(), 144_000);
        assert_eq!(
            (out[0], out[143_999]),
            (100, 249),
            "the newest 3 s, in order"
        );
        // The dropped 2 s count as sent: no silence is padded in their place.
        assert_eq!(p.pull(t0 + Duration::from_millis(5020)).len(), 0);
    }
}
