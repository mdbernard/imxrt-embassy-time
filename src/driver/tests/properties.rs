//! Randomized tests of the timekeeping and alarm logic.

use super::*;
use proptest::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;

const WAKERS: usize = 8;
/// Most ticks that jitter can add during one operation.
const JITTER_MAX: u64 = 4;
const JITTER_BUDGET: u32 = 24;

/// Behaves like the queue integrated into `embassy-executor` tasks: one
/// entry per waker, holding the earliest deadline.
#[derive(Default)]
struct ModelQueue(Vec<(u64, Waker)>);

impl TimerQueue for ModelQueue {
    fn schedule_wake(&mut self, at: u64, waker: &Waker) -> bool {
        match self.0.iter_mut().find(|(_, w)| w.will_wake(waker)) {
            Some((old, _)) if at <= *old => {
                *old = at;
                true
            }
            Some(_) => false,
            None => {
                self.0.push((at, waker.clone()));
                true
            }
        }
    }

    fn next_expiration(&mut self, now: u64) -> u64 {
        let mut next = u64::MAX;
        self.0.retain(|(at, waker)| {
            if *at <= now {
                waker.wake_by_ref();
                false
            } else {
                next = next.min(*at);
                true
            }
        });
        next
    }
}

/// Wraps a queue and records what the driver asked of it.
struct Recorder<Q> {
    inner: Q,
    log: Rc<RefCell<Log>>,
}

#[derive(Default)]
struct Log {
    /// The `now` passed to the latest `next_expiration`.
    now: u64,
    /// How often each waker should have been woken.
    woken: [usize; WAKERS],
    /// Earliest pending deadline per waker.
    pending: [Option<u64>; WAKERS],
    wakers: Vec<Waker>,
}

impl<Q: TimerQueue> TimerQueue for Recorder<Q> {
    fn schedule_wake(&mut self, at: u64, waker: &Waker) -> bool {
        let mut log = self.log.borrow_mut();
        let id = log.wakers.iter().position(|w| w.will_wake(waker)).unwrap();
        let entry = &mut log.pending[id];
        *entry = Some(entry.map_or(at, |old| old.min(at)));
        self.inner.schedule_wake(at, waker)
    }

    fn next_expiration(&mut self, now: u64) -> u64 {
        let mut log = self.log.borrow_mut();
        log.now = now;
        for id in 0..WAKERS {
            if log.pending[id].is_some_and(|at| at <= now) {
                log.woken[id] += 1;
                log.pending[id] = None;
            }
        }
        drop(log);
        self.inner.next_expiration(now)
    }
}

#[derive(Clone, Debug)]
enum When {
    /// Relative to the current time.
    After(u64),
    Before(u64),
    /// Relative to the `n`th boundary from now.
    Boundary(u64, i64),
}

impl When {
    fn resolve(&self, now: u64) -> u64 {
        match *self {
            When::After(d) => now + d,
            When::Before(d) => now.saturating_sub(d),
            When::Boundary(n, d) => ((now / HALF + n) * HALF).saturating_add_signed(d),
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Schedule(usize, When),
    /// Let time pass, servicing interrupts promptly.
    Run(When),
    /// Let time pass with interrupts held off.
    Delay(u64),
    Service,
    Spurious,
}

fn when() -> impl Strategy<Value = When> {
    prop_oneof![
        4 => (0..20u64).prop_map(When::After),
        2 => (0..1_000_000u64).prop_map(When::After),
        1 => (HALF - 10..HALF + 10).prop_map(When::After),
        1 => (0..4 * WRAP).prop_map(When::After),
        1 => (0..1000u64).prop_map(When::Before),
        4 => (1..4u64, -10..10i64).prop_map(|(n, d)| When::Boundary(n, d)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0..WAKERS, when()).prop_map(|(id, w)| Op::Schedule(id, w)),
        5 => when().prop_map(Op::Run),
        2 => prop_oneof![0..50u64, 0..HALF / 4].prop_map(Op::Delay),
        2 => Just(Op::Service),
        1 => Just(Op::Spurious),
    ]
}

fn start() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0u64),
        (0..20u64).prop_map(|d| HALF - d),
        (0..20u64).prop_map(|d| WRAP - d),
        0..100 * WRAP,
    ]
}

struct Harness<Q> {
    hw: FakeHw,
    clock: Clock,
    alarms: Alarms<Recorder<Q>>,
    log: Rc<RefCell<Log>>,
    probes: Vec<Probe>,
    last: u64,
}

impl<Q: TimerQueue> Harness<Q> {
    fn new(queue: Q, start: u64, jitter: Option<u64>) -> Self {
        let probes: Vec<_> = (0..WAKERS).map(|_| Probe::new()).collect();
        let log = Rc::new(RefCell::new(Log {
            wakers: probes.iter().map(|p| p.1.clone()).collect(),
            ..Log::default()
        }));
        let hw = FakeHw::default();
        hw.time.set(start);
        hw.jitter.set(jitter.map(|seed| Jitter {
            seed: seed | 1,
            max: JITTER_MAX,
            budget: 0,
        }));
        let clock = Clock::new();
        clock.period.store((start >> 31) as u32, Ordering::Relaxed);
        Self {
            hw,
            clock,
            alarms: Alarms::new(Recorder {
                inner: queue,
                log: log.clone(),
            }),
            log,
            probes,
            last: start,
        }
    }

    fn time(&self) -> u64 {
        self.hw.time.get()
    }

    fn refill_jitter(&self) {
        if let Some(mut jitter) = self.hw.jitter.get() {
            jitter.budget = JITTER_BUDGET;
            self.hw.jitter.set(Some(jitter));
        }
    }

    fn read(&mut self) -> u64 {
        let before = self.time();
        let now = self.clock.now(&self.hw);
        assert_eq!(now, before, "clock disagrees with the hardware");
        assert!(now >= self.last, "clock went backwards");
        self.last = now;
        now
    }

    fn earliest(&self) -> Option<u64> {
        self.log.borrow().pending.iter().flatten().min().copied()
    }

    fn service(&mut self) {
        let mut handled = 0;
        while self.hw.pending() {
            self.alarms.on_interrupt(&self.clock, &self.hw);
            handled += 1;
            assert!(handled < 100, "interrupt storm");
        }
    }

    fn apply(&mut self, op: &Op) {
        self.refill_jitter();
        match op {
            Op::Schedule(id, when) => {
                let at = when.resolve(self.time());
                let waker = self.probes[*id].1.clone();
                self.alarms
                    .schedule(&self.clock, Some(&self.hw), at, &waker);
            }
            Op::Run(when) => {
                let target = when.resolve(self.time());
                self.service();
                while self.time() < target {
                    let step = self.hw.until_interrupt().min(target - self.time());
                    self.hw.advance(step);
                    self.service();
                }
            }
            Op::Delay(delta) => {
                // The driver requires service within half a period.
                let synced = (self.clock.period.load(Ordering::Relaxed) as u64) << 31;
                let limit = synced + 2 * HALF - 10_000;
                self.hw
                    .advance((*delta).min(limit.saturating_sub(self.time())));
            }
            Op::Service => self.service(),
            Op::Spurious => self.alarms.on_interrupt(&self.clock, &self.hw),
        }
        self.check();
    }

    fn check(&mut self) {
        self.read();
        let now = self.time();
        let log = self.log.borrow();
        assert!(log.now <= now, "queue was given a time in the future");

        // An early, missing, or repeated wakeup shows up here.
        for (id, probe) in self.probes.iter().enumerate() {
            assert_eq!(probe.wakes(), log.woken[id], "wake count of waker {id}");
        }
        drop(log);

        if self.hw.pending() {
            return;
        }
        let next_interrupt = now + self.hw.until_interrupt();
        if let Some(at) = self.earliest() {
            assert!(at > now, "deadline {at} is overdue at {now}");
            assert!(
                next_interrupt <= at,
                "deadline {at} but no interrupt before {next_interrupt}"
            );
        } else {
            assert!(!self.hw.armed.get(), "alarm armed with nothing pending");
        }
    }

    fn finish(&mut self) {
        self.service();
        let last = self.log.borrow().pending.iter().flatten().max().copied();
        if let Some(last) = last {
            self.apply(&Op::Run(When::After(last - self.time())));
        }
        self.service();
        assert_eq!(self.earliest(), None);
        self.check();
    }
}

fn run<Q: TimerQueue>(queue: Q, start: u64, jitter: Option<u64>, ops: &[Op]) {
    let mut harness = Harness::new(queue, start, jitter);
    for op in ops {
        harness.apply(op);
    }
    harness.finish();
}

/// Hardware that lets a higher-priority interrupt run between the two
/// halves of a `now()` call.
struct Preempted<'a> {
    hw: &'a FakeHw,
    clock: &'a Clock,
    alarms: RefCell<&'a mut Alarms<ConstGenericQueue<16>>>,
    gap: u64,
}

impl Hardware for Preempted<'_> {
    fn counter(&self) -> u32 {
        let mut left = self.gap;
        while left > 0 {
            let step = self.hw.until_interrupt().min(left);
            self.hw.advance(step);
            left -= step;
            while self.hw.pending() {
                self.alarms.borrow_mut().on_interrupt(self.clock, self.hw);
            }
        }
        self.hw.counter()
    }
    fn clear_status(&self) {
        unreachable!()
    }
    fn arm(&self, _: u32) {
        unreachable!()
    }
    fn disarm(&self) {
        unreachable!()
    }
}

proptest! {
    #[test]
    fn extend_matches_true_time(t in 0..(1u64 << 62), lag in 0..2u32) {
        let period = (t >> 31) as u32;
        let period = period.saturating_sub(lag);
        prop_assert_eq!(extend(period, t as u32), t);
    }

    #[test]
    fn divider_is_exact_or_absent(
        tick in prop_oneof![1..5000u64, 1..200_000_000u64],
        factor in prop_oneof![0..3u64, 4094..4099u64, 0..5000u64],
        offset in prop_oneof![3 => Just(0u64), 1 => 1..100u64],
    ) {
        let clock = (tick * factor + offset).min(u32::MAX as u64);
        let expected = (clock.is_multiple_of(tick) && (1..=4096).contains(&(clock / tick)))
            .then_some((clock / tick) as u32);
        prop_assert_eq!(divider(clock as u32, tick), expected);
    }

    #[test]
    fn preempted_read_is_consistent(start in start(), gap in 0..HALF) {
        let mut sim = Sim::new();
        sim.hw.time.set(start);
        sim.clock.period.store((start >> 31) as u32, Ordering::Relaxed);
        let hw = Preempted {
            hw: &sim.hw,
            clock: &sim.clock,
            alarms: RefCell::new(&mut sim.alarms),
            gap,
        };
        prop_assert_eq!(sim.clock.now(&hw), start + gap);
    }
}

/// Twice the usual number of cases, unless `PROPTEST_CASES` says otherwise.
fn thorough() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases *= 2;
    }
    config
}

proptest! {
    #![proptest_config(thorough())]

    #[test]
    fn generic_queue_invariants(
        start in start(),
        jitter in proptest::option::of(any::<u64>()),
        ops in proptest::collection::vec(op(), 1..60),
    ) {
        run(ConstGenericQueue::<16>::new(), start, jitter, &ops);
    }

    #[test]
    fn integrated_style_queue_invariants(
        start in start(),
        jitter in proptest::option::of(any::<u64>()),
        ops in proptest::collection::vec(op(), 1..60),
    ) {
        run(ModelQueue::default(), start, jitter, &ops);
    }
}

/// Every combination of a deadline and a delay around the moment the
/// alarm is armed.
#[test]
fn exhaustive_arming_race() {
    for start in [1000, HALF - 6, WRAP - 6] {
        for ahead in 0..12 {
            for slip in 0..14 {
                let mut harness = Harness::new(ModelQueue::default(), start, None);
                harness.apply(&Op::Schedule(1, When::After(100)));
                harness.hw.slip_on_arm.set(slip);
                harness.apply(&Op::Schedule(0, When::After(ahead)));
                harness.apply(&Op::Run(When::After(200)));
                harness.finish();
            }
        }
    }
}
