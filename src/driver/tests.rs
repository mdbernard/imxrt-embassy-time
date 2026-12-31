extern crate std;

use super::*;
use embassy_time_queue_utils::queue_generic::ConstGenericQueue;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::task::Wake;
use std::vec::Vec;

const HALF: u64 = HALF_PERIOD as u64;
const WRAP: u64 = 1 << 32;

impl<const N: usize> TimerQueue for ConstGenericQueue<N> {
    fn schedule_wake(&mut self, at: u64, waker: &Waker) -> bool {
        self.schedule_wake(at, waker)
    }
    fn next_expiration(&mut self, now: u64) -> u64 {
        self.next_expiration(now)
    }
}

/// Simulated free-running counter with compare interrupts.
#[derive(Default)]
struct FakeHw {
    time: Cell<u64>,
    compare: Cell<u32>,
    armed: Cell<bool>,
    alarm_flag: Cell<bool>,
    boundary_flag: Cell<bool>,
    /// Ticks that elapse right after the next `arm`.
    slip_on_arm: Cell<u64>,
    /// Ticks that elapse right after the next `clear_status`.
    slip_on_clear: Cell<u64>,
    /// Random delays inserted after hardware accesses.
    jitter: Cell<Option<Jitter>>,
}

/// Lets a few ticks pass after some hardware accesses, for a limited
/// number of accesses so that retry loops still terminate.
#[derive(Clone, Copy)]
struct Jitter {
    seed: u64,
    max: u64,
    budget: u32,
}

impl Jitter {
    fn next(&mut self) -> u64 {
        // xorshift64
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        if self.seed.is_multiple_of(3) {
            0
        } else {
            (self.seed >> 8) % (self.max + 1)
        }
    }
}

/// Whether advancing `delta` ticks from `from` lands on `target`.
fn crosses(from: u64, delta: u64, target: u32) -> bool {
    let distance = target.wrapping_sub(from as u32) as u64;
    let distance = if distance == 0 { WRAP } else { distance };
    distance <= delta
}

impl FakeHw {
    fn advance(&self, delta: u64) {
        let from = self.time.get();
        if crosses(from, delta, 0) || crosses(from, delta, HALF_PERIOD) {
            self.boundary_flag.set(true);
        }
        if crosses(from, delta, self.compare.get()) {
            self.alarm_flag.set(true);
        }
        self.time.set(from + delta);
    }

    fn slip(&self) {
        if let Some(mut jitter) = self.jitter.get()
            && jitter.budget > 0
        {
            jitter.budget -= 1;
            let delta = jitter.next();
            self.jitter.set(Some(jitter));
            self.advance(delta);
        }
    }

    fn pending(&self) -> bool {
        self.boundary_flag.get() || (self.armed.get() && self.alarm_flag.get())
    }

    /// Ticks until the next interrupt.
    fn until_interrupt(&self) -> u64 {
        let from = self.time.get() as u32;
        let until = |target: u32| match target.wrapping_sub(from) {
            0 => WRAP,
            d => d as u64,
        };
        let mut next = until(0).min(until(HALF_PERIOD));
        if self.armed.get() {
            next = next.min(until(self.compare.get()));
        }
        next
    }
}

impl Hardware for FakeHw {
    fn counter(&self) -> u32 {
        let counter = self.time.get() as u32;
        self.slip();
        counter
    }
    fn clear_status(&self) {
        self.alarm_flag.set(false);
        self.boundary_flag.set(false);
        self.advance(self.slip_on_clear.take());
        self.slip();
    }
    fn arm(&self, compare: u32) {
        self.compare.set(compare);
        self.alarm_flag.set(false);
        self.armed.set(true);
        self.advance(self.slip_on_arm.take());
        self.slip();
    }
    fn disarm(&self) {
        self.armed.set(false);
        self.slip();
    }
}

#[derive(Default)]
struct Counter(AtomicUsize);

impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Probe(Arc<Counter>, Waker);

impl Probe {
    fn new() -> Self {
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        Self(counter, waker)
    }
    fn wakes(&self) -> usize {
        self.0.0.load(Ordering::SeqCst)
    }
}

struct Sim {
    hw: FakeHw,
    clock: Clock,
    alarms: Alarms<ConstGenericQueue<16>>,
}

impl Sim {
    fn new() -> Self {
        Self {
            hw: FakeHw::default(),
            clock: Clock::new(),
            alarms: Alarms::new(ConstGenericQueue::new()),
        }
    }

    fn now(&self) -> u64 {
        self.clock.now(&self.hw)
    }

    fn schedule(&mut self, at: u64, probe: &Probe) {
        self.alarms
            .schedule(&self.clock, Some(&self.hw), at, &probe.1);
    }

    fn service(&mut self) {
        while self.hw.pending() {
            self.alarms.on_interrupt(&self.clock, &self.hw);
        }
    }

    /// Run up to `target`, servicing interrupts as they occur.
    fn run_until(&mut self, target: u64) {
        self.service();
        while self.hw.time.get() < target {
            let step = self.hw.until_interrupt().min(target - self.hw.time.get());
            self.hw.advance(step);
            self.service();
        }
        assert_eq!(self.now(), target);
    }

    /// Assert that a wakeup scheduled for `at` fires exactly then.
    fn expect_wake_at(&mut self, at: u64) {
        let probe = Probe::new();
        self.schedule(at, &probe);
        self.run_until(at - 1);
        assert_eq!(probe.wakes(), 0, "woke early for {at:#x}");
        self.run_until(at);
        assert_eq!(probe.wakes(), 1, "did not wake at {at:#x}");
    }
}

#[test]
fn divider_requires_exact_ratio_in_range() {
    assert_eq!(divider(1_000_000, 1_000_000), Some(1));
    assert_eq!(divider(24_000_000, 1_000_000), Some(24));
    assert_eq!(divider(4096, 1), Some(4096));
    assert_eq!(divider(4097, 1), None);
    assert_eq!(divider(1_000_000, 32_768), None);
    assert_eq!(divider(1_000_000, 2_000_000), None);
    assert_eq!(divider(0, 1_000_000), None);
    assert_eq!(divider(1_000_000, 0), None);
    assert_eq!(divider(u32::MAX, u32::MAX as u64), Some(1));
    assert_eq!(divider(u32::MAX, u64::MAX), None);
}

#[test]
fn extend_tolerates_a_stale_period() {
    for t in [
        0,
        1,
        HALF - 1,
        HALF,
        HALF + 1,
        WRAP - 1,
        WRAP,
        7 * HALF + 99,
    ] {
        let period = (t >> 31) as u32;
        assert_eq!(extend(period, t as u32), t);
        if period > 0 {
            assert_eq!(extend(period - 1, t as u32), t);
        }
    }
}

#[test]
fn extend_reaches_the_end_of_the_range() {
    let t = (u32::MAX as u64) << 31;
    assert_eq!(extend(u32::MAX, t as u32), t);
    assert_eq!(extend(u32::MAX - 1, t as u32), t);
    assert_eq!(extend(u32::MAX, (t + HALF - 1) as u32), t + HALF - 1);
}

#[test]
fn clock_survives_many_wraps() {
    let mut sim = Sim::new();
    for i in 1..20 {
        sim.run_until(i * HALF + 12345);
    }
}

#[test]
fn clock_is_correct_while_interrupt_is_delayed() {
    let mut sim = Sim::new();
    sim.run_until(WRAP - 10);
    sim.hw.advance(1000);
    assert!(sim.hw.pending());
    assert_eq!(sim.now(), WRAP + 990);
    sim.service();
    assert_eq!(sim.now(), WRAP + 990);
}

#[test]
fn wakes_on_time() {
    let mut sim = Sim::new();
    sim.run_until(100);
    sim.expect_wake_at(101);
    sim.expect_wake_at(50_000);
}

#[test]
fn past_and_present_wake_immediately() {
    let mut sim = Sim::new();
    sim.run_until(100);
    for at in [0, 99, 100] {
        let probe = Probe::new();
        sim.schedule(at, &probe);
        assert_eq!(probe.wakes(), 1);
    }
}

#[test]
fn wakes_across_boundaries() {
    for (start, at) in [
        (HALF - 10, HALF),
        (HALF - 10, HALF + 10),
        (WRAP - 10, WRAP - 1),
        (WRAP - 10, WRAP),
        (WRAP - 10, WRAP + 10),
    ] {
        let mut sim = Sim::new();
        sim.run_until(start);
        sim.expect_wake_at(at);
    }
}

#[test]
fn wakes_beyond_half_a_period() {
    for delta in [HALF - 1, HALF, HALF + 1, WRAP, WRAP + 5, 5 * WRAP + 77] {
        let mut sim = Sim::new();
        sim.run_until(1000);
        sim.expect_wake_at(1000 + delta);
    }
}

#[test]
fn earliest_alarm_wins() {
    let mut sim = Sim::new();
    let probes: Vec<_> = (0..4).map(|_| Probe::new()).collect();
    let times = [400, 200, 300, 100];
    for (probe, at) in probes.iter().zip(times) {
        sim.schedule(at, probe);
    }
    for step in [100, 200, 300, 400] {
        sim.run_until(step);
        for (probe, at) in probes.iter().zip(times) {
            assert_eq!(probe.wakes(), usize::from(at <= step));
        }
    }
    assert!(!sim.hw.armed.get());
}

#[test]
fn deadline_missed_while_arming_still_wakes() {
    let mut sim = Sim::new();
    let (early, late) = (Probe::new(), Probe::new());
    sim.schedule(500, &late);
    sim.hw.slip_on_arm.set(20);
    sim.schedule(10, &early);
    assert_eq!(early.wakes(), 1);
    assert_eq!(late.wakes(), 0);
    sim.run_until(500);
    assert_eq!(late.wakes(), 1);
}

#[test]
fn wakeups_queued_before_start_are_kept() {
    let mut sim = Sim::new();
    let (now, later) = (Probe::new(), Probe::new());
    sim.alarms.schedule::<FakeHw>(&sim.clock, None, 0, &now.1);
    sim.alarms
        .schedule::<FakeHw>(&sim.clock, None, 50, &later.1);
    assert_eq!(now.wakes(), 0);
    sim.alarms.update(&sim.clock, &sim.hw);
    assert_eq!(now.wakes(), 1);
    sim.run_until(50);
    assert_eq!(later.wakes(), 1);
}

#[test]
fn spurious_interrupt_changes_nothing() {
    let mut sim = Sim::new();
    let probe = Probe::new();
    sim.schedule(1000, &probe);
    sim.run_until(10);
    sim.alarms.on_interrupt(&sim.clock, &sim.hw);
    assert_eq!(probe.wakes(), 0);
    sim.run_until(1000);
    assert_eq!(probe.wakes(), 1);
}

#[test]
fn far_future_deadline_keeps_alarm_disarmed() {
    let mut sim = Sim::new();
    let probe = Probe::new();
    sim.schedule(u64::MAX, &probe);
    assert!(!sim.hw.armed.get());
    sim.run_until(3 * WRAP);
    assert_eq!(probe.wakes(), 0);
}

#[test]
fn boundary_crossed_during_handler_is_not_lost() {
    // The boundary passes right after the handler clears the status, so
    // the flag stays set and a second interrupt follows.
    let mut sim = Sim::new();
    sim.run_until(HALF - 1);
    let probe = Probe::new();
    sim.schedule(HALF + HALF / 2, &probe);
    sim.hw.slip_on_clear.set(2);
    sim.alarms.on_interrupt(&sim.clock, &sim.hw);
    assert!(sim.hw.pending());
    sim.service();
    assert_eq!(sim.clock.period.load(Ordering::Relaxed), 1);
    sim.run_until(HALF + HALF / 2);
    assert_eq!(probe.wakes(), 1);
}

#[test]
fn stale_alarm_is_replaced_by_earlier_one() {
    let mut sim = Sim::new();
    let (late, early) = (Probe::new(), Probe::new());
    sim.schedule(1000, &late);
    sim.schedule(100, &early);
    assert_eq!(sim.hw.compare.get(), 100);
    // A later deadline leaves the armed alarm alone.
    sim.schedule(2000, &Probe::new());
    assert_eq!(sim.hw.compare.get(), 100);
    sim.run_until(100);
    assert_eq!(early.wakes(), 1);
    assert_eq!(sim.hw.compare.get(), 1000);
}

mod properties;
