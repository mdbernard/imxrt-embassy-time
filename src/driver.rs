//! Hardware-independent timekeeping and alarm logic.

use core::sync::atomic::{AtomicU32, Ordering, compiler_fence};
use core::task::Waker;

/// Ticks in half a wrap of the 32-bit counter.
pub(crate) const HALF_PERIOD: u32 = 1 << 31;

/// Largest divider the General Purpose Timer (GPT) prescaler supports.
const MAX_DIVIDER: u64 = 4096;

/// The operations the driver needs from a free-running 32-bit counter.
///
/// The counter must raise an interrupt each time it crosses `HALF_PERIOD`
/// and each time it wraps to zero.
pub(crate) trait Hardware {
    /// Current counter value.
    fn counter(&self) -> u32;
    /// Acknowledge every pending interrupt source.
    fn clear_status(&self);
    /// Raise an interrupt the next time the counter reaches `compare`.
    /// Any stale alarm status is discarded.
    fn arm(&self, compare: u32);
    /// Stop the alarm from raising interrupts.
    fn disarm(&self);
}

/// A queue of pending wakeups.
pub(crate) trait TimerQueue {
    fn schedule_wake(&mut self, at: u64, waker: &Waker) -> bool;
    fn next_expiration(&mut self, now: u64) -> u64;
}

#[cfg(not(test))]
impl TimerQueue for embassy_time_queue_utils::Queue {
    fn schedule_wake(&mut self, at: u64, waker: &Waker) -> bool {
        self.schedule_wake(at, waker)
    }
    fn next_expiration(&mut self, now: u64) -> u64 {
        self.next_expiration(now)
    }
}

/// Divider that turns `clock_hz` into exactly `tick_hz`.
pub(crate) const fn divider(clock_hz: u32, tick_hz: u64) -> Option<u32> {
    let clock_hz = clock_hz as u64;
    if tick_hz == 0 || !clock_hz.is_multiple_of(tick_hz) {
        return None;
    }
    let divider = clock_hz / tick_hz;
    if divider == 0 || divider > MAX_DIVIDER {
        return None;
    }
    Some(divider as u32)
}

/// Combine a half-period count with a counter value read after it.
///
/// The result stays correct when `period` lags the counter by one half
/// period, which happens between a boundary crossing and its interrupt.
#[inline]
pub(crate) const fn extend(period: u32, counter: u32) -> u64 {
    ((period as u64) << 31) + (counter ^ (period << 31)) as u64
}

/// Extends the 32-bit counter to 64 bits. Reads take no lock.
pub(crate) struct Clock {
    period: AtomicU32,
}

impl Clock {
    pub(crate) const fn new() -> Self {
        Self {
            period: AtomicU32::new(0),
        }
    }

    #[inline]
    pub(crate) fn now(&self, hw: &impl Hardware) -> u64 {
        let period = self.period.load(Ordering::Relaxed);
        // `extend` only tolerates a period that is older than the counter.
        compiler_fence(Ordering::Acquire);
        extend(period, hw.counter())
    }

    /// Bring the period up to date. Callers must hold the driver's lock.
    fn sync(&self, hw: &impl Hardware) {
        let now = self.now(hw);
        self.period.store((now >> 31) as u32, Ordering::Relaxed);
        compiler_fence(Ordering::Release);
    }
}

/// Pending wakeups. Callers must serialize access.
pub(crate) struct Alarms<Q> {
    queue: Q,
}

impl<Q: TimerQueue> Alarms<Q> {
    pub(crate) const fn new(queue: Q) -> Self {
        Self { queue }
    }

    /// Queue a wakeup. With no hardware yet, it is armed by the first
    /// [`update`](Self::update).
    pub(crate) fn schedule<H: Hardware>(
        &mut self,
        clock: &Clock,
        hw: Option<&H>,
        at: u64,
        waker: &Waker,
    ) {
        if self.queue.schedule_wake(at, waker)
            && let Some(hw) = hw
        {
            self.update(clock, hw);
        }
    }

    pub(crate) fn on_interrupt(&mut self, clock: &Clock, hw: &impl Hardware) {
        // Clear before reading the counter, so a boundary crossed after
        // the read raises another interrupt.
        hw.clear_status();
        clock.sync(hw);
        self.update(clock, hw);
    }

    /// Wake everything that has expired and arm the alarm for what is next.
    pub(crate) fn update(&mut self, clock: &Clock, hw: &impl Hardware) {
        loop {
            let next = self.queue.next_expiration(clock.now(hw));
            if set_alarm(clock, hw, next) {
                return;
            }
        }
    }
}

/// Returns `false` if `at` passed while the alarm was being programmed.
fn set_alarm(clock: &Clock, hw: &impl Hardware, at: u64) -> bool {
    let now = clock.now(hw);
    if at <= now {
        hw.disarm();
        return false;
    }
    if at - now >= HALF_PERIOD as u64 {
        // A half-period interrupt arrives first and re-evaluates.
        hw.disarm();
        return true;
    }
    hw.arm(at as u32);
    if clock.now(hw) >= at {
        // The counter may have passed the compare value before it was set.
        hw.disarm();
        return false;
    }
    true
}

#[cfg(test)]
mod tests;
