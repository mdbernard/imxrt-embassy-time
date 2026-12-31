//! On-target tests for `imxrt-embassy-time`. Results go to USB serial.
//! The LED blinks slowly on success and quickly on failure.

#![no_std]
#![no_main]

use core::future::pending;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::select;
use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, TICK_HZ, Ticker, Timer, with_timeout};
use teensy4_bsp::board;
use teensy4_bsp::hal::pit::{Channel, Pit};
use teensy4_examples::{GPT_NAME, arm_watchdog, disarm_watchdog, println};

/// Allowed lateness for a wakeup, in microseconds.
const SLACK_US: u64 = 500;

struct Report {
    failed: u32,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: core::fmt::Arguments) {
        if !ok {
            self.failed += 1;
        }
        let status = if ok { "PASS" } else { "FAIL" };
        println!("{status} {name}: {detail}");
    }
}

macro_rules! check {
    ($r:expr, $name:expr, $ok:expr, $($arg:tt)*) => {
        $r.check($name, $ok, format_args!($($arg)*))
    };
}

/// Independent reference: PIT channel 0 counting down at 1 MHz.
struct Reference(Pit);

impl Reference {
    fn new(mut pit: Pit) -> Self {
        pit.set_load_timer_value(Channel::Chan0, u32::MAX);
        pit.enable(Channel::Chan0);
        Self(pit)
    }
    fn micros(&self) -> u32 {
        const { assert!(board::PERCLK_FREQUENCY == 1_000_000) };
        u32::MAX - self.0.current_timer_value(Channel::Chan0)
    }
}

static FINISHED: AtomicU32 = AtomicU32::new(0);
static ORDER: AtomicU32 = AtomicU32::new(0);
static EARLY: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::task(pool_size = 8)]
async fn sleeper(id: u32, at: Instant) {
    Timer::at(at).await;
    if Instant::now() < at {
        EARLY.fetch_add(1, Ordering::Relaxed);
    }
    let order = ORDER.load(Ordering::Relaxed);
    ORDER.store(order * 10 + id, Ordering::Relaxed);
    FINISHED.fetch_add(1, Ordering::Relaxed);
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let board = teensy4_examples::setup();
    arm_watchdog(15_000);
    println!("imxrt-embassy-time selftest on {GPT_NAME} at {TICK_HZ} Hz");
    let reference = Reference::new(board.pit);
    let mut r = Report { failed: 0 };

    check!(
        r,
        "zero-before-init",
        board.ticks_before_init == 0,
        "{}",
        board.ticks_before_init
    );

    // The counter advances and never goes backwards.
    let start = Instant::now();
    let mut last = start;
    let mut monotonic = true;
    let t0 = reference.micros();
    while reference.micros().wrapping_sub(t0) < 20_000 {
        let now = Instant::now();
        monotonic &= now >= last;
        last = now;
    }
    let elapsed = (last - start).as_micros();
    check!(
        r,
        "clock-runs",
        monotonic && (19_900..20_200).contains(&elapsed),
        "{elapsed} us in 20000 us"
    );

    // Rate against the PIT over a longer sleep, with the core idle.
    let t0 = reference.micros();
    let start = Instant::now();
    Timer::after_secs(1).await;
    let elapsed = start.elapsed().as_micros();
    let measured = reference.micros().wrapping_sub(t0) as u64;
    check!(
        r,
        "one-second",
        (1_000_000..1_000_000 + SLACK_US).contains(&elapsed) && measured.abs_diff(elapsed) < 100,
        "driver {elapsed} us, pit {measured} us"
    );

    // Short deadlines, where arming races the counter.
    let (mut early, mut worst) = (0u32, 0u64);
    for i in 0..5000u64 {
        let at = Instant::now() + Duration::from_ticks(i % 40);
        Timer::at(at).await;
        let now = Instant::now();
        if now < at {
            early += 1;
        }
        worst = worst.max(now.saturating_duration_since(at).as_micros());
    }
    check!(
        r,
        "short-deadlines",
        early == 0 && worst < SLACK_US,
        "early {early}, worst {worst} us late"
    );

    // A deadline in the past returns at once.
    let start = Instant::now();
    Timer::at(Instant::from_ticks(0)).await;
    let took = start.elapsed().as_micros();
    check!(r, "past-deadline", took < SLACK_US, "{took} us");

    // Concurrent sleepers wake in deadline order.
    let base = Instant::now();
    for id in [8u32, 3, 6, 1, 7, 2, 5, 4] {
        let at = base + Duration::from_millis(10 * id as u64);
        spawner.spawn(sleeper(id, at).unwrap());
    }
    Timer::at(base + Duration::from_millis(100)).await;
    let order = ORDER.load(Ordering::Relaxed);
    let early = EARLY.load(Ordering::Relaxed);
    check!(
        r,
        "concurrent",
        order == 12_345_678 && early == 0,
        "order {order}, early {early}"
    );

    // An earlier timer scheduled after a later one preempts it.
    FINISHED.store(0, Ordering::Relaxed);
    let base = Instant::now();
    spawner.spawn(sleeper(1, base + Duration::from_secs(3600 * 3)).unwrap());
    yield_now().await;
    Timer::after_millis(5).await;
    let took = base.elapsed().as_micros();
    check!(
        r,
        "preempt-far-deadline",
        took < 5_000 + SLACK_US && FINISHED.load(Ordering::Relaxed) == 0,
        "{took} us"
    );

    // Timeouts and cancellation.
    let start = Instant::now();
    let timed_out = with_timeout(Duration::from_millis(10), pending::<()>())
        .await
        .is_err();
    let took = start.elapsed().as_micros();
    check!(
        r,
        "timeout",
        timed_out && (10_000..10_000 + SLACK_US).contains(&took),
        "{took} us"
    );

    let start = Instant::now();
    select(Timer::after_millis(50), Timer::after_millis(5)).await;
    Timer::after_millis(100).await;
    let took = start.elapsed().as_micros();
    check!(
        r,
        "cancel",
        (105_000..105_000 + 2 * SLACK_US).contains(&took),
        "{took} us"
    );

    // Periodic ticks do not drift.
    let start = Instant::now();
    let mut ticker = Ticker::every(Duration::from_millis(2));
    for _ in 0..100 {
        ticker.next().await;
    }
    let took = start.elapsed().as_micros();
    check!(
        r,
        "ticker",
        (200_000..200_000 + SLACK_US).contains(&took),
        "{took} us"
    );

    // An alarm that expires while interrupts are masked fires on unmask.
    let at = Instant::now() + Duration::from_millis(2);
    FINISHED.store(0, Ordering::Relaxed);
    spawner.spawn(sleeper(1, at).unwrap());
    yield_now().await;
    critical_section::with(|_| {
        let t0 = reference.micros();
        while reference.micros().wrapping_sub(t0) < 5_000 {}
    });
    Timer::after_millis(1).await;
    check!(
        r,
        "masked",
        FINISHED.load(Ordering::Relaxed) == 1,
        "woke after unmask"
    );

    disarm_watchdog();
    println!("DONE {} failed", r.failed);

    let period = if r.failed == 0 { 500 } else { 80 };
    loop {
        board.led.toggle();
        Timer::after_millis(period).await;
    }
}
