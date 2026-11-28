//! Wall clock abstraction.
//!
//! * Production ([`Clock::real`]): the system wall clock, read on every call, so NTP corrections
//!   and suspends are followed. [`Clock::take_jump`] compares the wall clock against the
//!   monotonic clock and reports a jump; the controller then skips control for one period.
//! * Tests ([`Clock::virtual_at`]): a virtual clock that starts at a given unix time and runs
//!   `speed` times faster than real time (every sleep in the service is scaled). On a paused
//!   tokio runtime it is fully deterministic. [`Clock::jump`] injects a wall-clock jump.
//! * Offline replays ([`Clock::manual`]): a clock that moves only when [`Clock::set`] is called.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// A wall-clock jump larger than this against the monotonic clock is reported (seconds).
pub const JUMP_THRESHOLD_S: f64 = 120.0;
/// Longest single sleep (seconds); longer requests are cut (a sleep never outlives a day).
const MAX_SLEEP_S: f64 = 86_400.0;

/// Cheap-to-clone clock handle.
#[derive(Clone)]
pub struct Clock {
    inner: Arc<Inner>,
}

struct Inner {
    source: Source,
    /// monotonic origin of [`Clock::mono_s`]
    origin: Instant,
    /// (wall time, monotonic seconds) at the previous [`Clock::take_jump`]
    last_check: Mutex<(f64, f64)>,
}

enum Source {
    /// The system wall clock.
    Real,
    /// `base_unix + offset + elapsed * speed`; `offset` (f64 bits) holds injected jumps.
    Scaled { base_unix: f64, speed: f64, offset: AtomicU64 },
    /// f64 bits of the current time, moved only by `set`.
    Manual { start: f64, now: AtomicU64 },
}

fn system_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

impl Clock {
    fn with(source: Source) -> Clock {
        let origin = Instant::now();
        let c = Clock { inner: Arc::new(Inner { source, origin, last_check: Mutex::new((0.0, 0.0)) }) };
        *c.lock_check() = (c.now_f(), 0.0);
        c
    }

    /// Real wall-clock time.
    pub fn real() -> Clock {
        Clock::with(Source::Real)
    }

    /// A clock starting at `start_unix` that runs `speed` times faster than real time.
    pub fn virtual_at(start_unix: f64, speed: f64) -> Clock {
        Clock::with(Source::Scaled { base_unix: start_unix, speed: speed.max(1e-6), offset: AtomicU64::new(0.0f64.to_bits()) })
    }

    /// A clock that only moves when `set` is called (offline replays, tests).
    pub fn manual(start_unix: f64) -> Clock {
        Clock::with(Source::Manual { start: start_unix, now: AtomicU64::new(start_unix.to_bits()) })
    }

    /// Set a manual clock (no-op for running clocks).
    pub fn set(&self, unix: f64) {
        if let Source::Manual { now, .. } = &self.inner.source {
            now.store(unix.to_bits(), Ordering::SeqCst);
        }
    }

    /// Move a virtual clock's wall time by `secs` without moving its monotonic time, like an NTP
    /// correction or a resume from suspend (tests; no-op for the real and manual clocks).
    pub fn jump(&self, secs: f64) {
        if let Source::Scaled { offset, .. } = &self.inner.source {
            let cur = f64::from_bits(offset.load(Ordering::SeqCst));
            offset.store((cur + secs).to_bits(), Ordering::SeqCst);
        }
    }

    /// Speed factor relative to real time.
    pub fn speed(&self) -> f64 {
        match &self.inner.source {
            Source::Scaled { speed, .. } => *speed,
            Source::Real | Source::Manual { .. } => 1.0,
        }
    }

    /// Current time (unix seconds, fractional).
    pub fn now_f(&self) -> f64 {
        match &self.inner.source {
            Source::Real => system_now(),
            Source::Scaled { base_unix, speed, offset } => {
                base_unix + f64::from_bits(offset.load(Ordering::SeqCst)) + self.inner.origin.elapsed().as_secs_f64() * speed
            }
            Source::Manual { now, .. } => f64::from_bits(now.load(Ordering::SeqCst)),
        }
    }

    /// Current time (whole unix seconds).
    pub fn now(&self) -> i64 {
        self.now_f().floor() as i64
    }

    /// Monotonic clock seconds since the clock was created (never affected by wall-clock jumps).
    pub fn mono_s(&self) -> f64 {
        match &self.inner.source {
            Source::Real | Source::Scaled { .. } => self.inner.origin.elapsed().as_secs_f64() * self.speed(),
            Source::Manual { start, .. } => self.now_f() - start,
        }
    }

    /// The wall-clock jump (seconds, signed) since the previous call, if it exceeds
    /// [`JUMP_THRESHOLD_S`]. Manual clocks never report jumps (replays move them at will).
    pub fn take_jump(&self) -> Option<f64> {
        if matches!(self.inner.source, Source::Manual { .. }) {
            return None;
        }
        let (wall, mono) = (self.now_f(), self.mono_s());
        let mut last = self.lock_check();
        let jump = (wall - last.0) - (mono - last.1);
        *last = (wall, mono);
        (jump.abs() > JUMP_THRESHOLD_S).then_some(jump)
    }

    fn lock_check(&self) -> std::sync::MutexGuard<'_, (f64, f64)> {
        self.inner.last_check.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Real duration of `secs` clock seconds (negative or NaN = zero, capped at one day).
    pub fn real_dur(&self, secs: f64) -> Duration {
        let s = (secs.min(MAX_SLEEP_S) / self.speed()).max(0.0);
        Duration::try_from_secs_f64(s).unwrap_or_default()
    }

    /// Sleep `secs` clock seconds.
    pub async fn sleep(&self, secs: f64) {
        if secs > 0.0 {
            tokio::time::sleep(self.real_dur(secs)).await;
        }
    }

    /// Sleep until the clock reaches `unix` (unix seconds).
    pub async fn sleep_until(&self, unix: f64) {
        // re-check after waking: real timers can fire marginally early relative to the scaled clock
        loop {
            let d = unix - self.now_f();
            if d <= 0.0 {
                return;
            }
            tokio::time::sleep(self.real_dur(d).max(Duration::from_micros(200))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_clock_reads_the_system_clock_every_time() {
        let c = Clock::real();
        assert!((c.now_f() - system_now()).abs() < 1.0);
        assert_eq!(c.take_jump(), None, "no jump without a clock change");
    }

    #[tokio::test(start_paused = true)]
    async fn wall_clock_jumps_are_reported_once() {
        let c = Clock::virtual_at(1_800_000_000.0, 1.0);
        c.sleep(30.0).await;
        assert_eq!(c.take_jump(), None);
        c.jump(60.0);
        assert_eq!(c.take_jump(), None, "a small correction is not a jump");
        c.jump(-600.0);
        c.sleep(10.0).await;
        let j = c.take_jump().unwrap_or_default();
        assert!((j + 600.0).abs() < 1e-6, "backward jump of 10 min, got {j}");
        assert_eq!(c.take_jump(), None, "reported once");
        assert!((c.mono_s() - 40.0).abs() < 1e-6, "monotonic time ignores jumps");
    }
}
