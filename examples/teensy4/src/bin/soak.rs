//! Runs a randomized workload for hours.
//!
//! Set `SOAK_SECS` at build time to change the length, which defaults to
//! ten hours. If that leaves room, the run opens by idling across a full
//! wrap of the counter. The host follows progress through the status
//! counters: wakeups, errors, worst lateness in microseconds, and
//! boundaries crossed.

#![no_std]
#![no_main]

use core::cell::Cell;
use core::future::pending;

use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_futures::select::select;
use embassy_time::{Duration, Instant, TICK_HZ, Ticker, Timer, with_timeout};
use teensy4_examples::harness::{
    HALF, Lateness, MISSED_US, Reference, Report, Rng, SKEW_US, announce, build_param, guard, now,
    set_status, sleep_until, ticks_ms, ticks_us, us,
};
use teensy4_examples::{arm_watchdog, check, println};

const SECS: u64 = build_param(option_env!("SOAK_SECS"), 10 * 3600);
const WORKERS: u32 = 6;
/// Longest single sleep of a worker.
const LONGEST: u64 = 2 * TICK_HZ;
/// Lateness tolerated while several workers compete for the core.
const TOLERATED_US: u64 = 5 * MISSED_US;

#[derive(Clone, Copy)]
struct Shared {
    timing: Lateness,
    errors: u64,
    running: u32,
}

static SHARED: Mutex<Cell<Shared>> = Mutex::new(Cell::new(Shared {
    timing: Lateness::new(),
    errors: 0,
    running: 0,
}));

fn shared() -> Shared {
    critical_section::with(|cs| SHARED.borrow(cs).get())
}

fn update(f: impl FnOnce(&mut Shared)) {
    critical_section::with(|cs| {
        let cell = SHARED.borrow(cs);
        let mut s = cell.get();
        f(&mut s);
        cell.set(s);
    });
}

fn error(what: &str, detail: u64) {
    // Keep the log from filling up.
    if shared().errors < 20 {
        println!("FAIL {what}: {detail} at tick {}", now());
    }
    update(|s| s.errors += 1);
}

fn record(at: u64) {
    let woke = now();
    update(|s| {
        s.timing.record(at, woke);
    });
    if woke < at {
        error("early-wakeup", at - woke);
    } else if us(woke - at) > TOLERATED_US {
        error("late-wakeup-us", us(woke - at));
    }
}

/// Mostly short delays, sometimes long ones.
fn delay(rng: &mut Rng) -> u64 {
    match rng.below(10) {
        0..4 => rng.below(50),
        4..7 => rng.below(ticks_ms(5)),
        7..9 => rng.below(ticks_ms(100)),
        _ => rng.below(LONGEST),
    }
}

#[embassy_executor::task(pool_size = 6)]
async fn worker(id: u32, end: u64, reference: Reference) {
    let mut rng = Rng::new(id + 1);
    let mut last = now();
    while now() < end {
        let wait = delay(&mut rng);
        let at = now() + wait;
        match rng.below(8) {
            0 => {
                // Cancel a longer timer.
                let long = Timer::at(Instant::from_ticks(at + 1 + rng.below(3 * HALF)));
                select(Timer::at(Instant::from_ticks(at)), long).await;
                record(at);
            }
            1 => {
                let d = Duration::from_ticks(wait);
                let before = now();
                if with_timeout(d, pending::<()>()).await.is_ok() {
                    error("timeout-missing", wait);
                }
                record(before + wait);
            }
            2 => {
                let period = wait.clamp(ticks_us(500), LONGEST / 4);
                let before = now();
                let mut ticker = Ticker::every(Duration::from_ticks(period));
                for n in 1..=4 {
                    ticker.next().await;
                    record(before + n * period);
                }
            }
            3 => {
                // Hold off interrupts across the deadline now and then.
                let at = now() + ticks_us(100);
                let mut timer = core::pin::pin!(Timer::at(Instant::from_ticks(at)));
                let _ = core::future::poll_fn(|cx| {
                    let _ = timer.as_mut().poll(cx);
                    core::task::Poll::Ready(())
                })
                .await;
                critical_section::with(|_| reference.busy_wait_us(300));
                timer.await;
                record(at);
            }
            _ => {
                sleep_until(at).await;
                record(at);
            }
        }
        let t = now();
        if t < last {
            error("clock-went-backwards", last - t);
        }
        last = t;
    }
    update(|s| s.running -= 1);
}

fn publish() {
    let s = shared();
    set_status(0, s.timing.count);
    set_status(1, s.errors);
    set_status(2, s.timing.worst_us());
    set_status(3, now() / HALF);
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut board = teensy4_examples::setup();
    let reference = Reference::start(&mut board.pit);
    let mut r = Report::default();
    announce("soak", SECS + 120);
    println!("soaking for {SECS} s");

    let end = now() + SECS * TICK_HZ;
    let idle_until = now() + 2 * HALF + TICK_HZ;
    if idle_until + 60 * TICK_HZ < end {
        guard(idle_until);
        let mut timing = Lateness::new();
        timing.record(idle_until, sleep_until(idle_until).await);
        check!(r, "idle-across-wrap", timing.ok(), "{timing}");
        let skew = reference.skew_us();
        check!(r, "reference-agrees", reference.agrees(), "skew {skew} us");
    } else {
        println!("too short to idle across a full wrap");
    }

    update(|s| s.running = WORKERS);
    for id in 0..WORKERS {
        spawner.spawn(worker(id, end, reference).unwrap());
    }

    let mut crossed = now() / HALF;
    let mut worst_skew = 0;
    // A worker may start one more long operation just before the end.
    let give_up = end + LONGEST + 5 * TICK_HZ;
    while shared().running > 0 {
        arm_watchdog(10_000);
        Timer::after_secs(1).await;
        board.led.toggle();
        publish();

        worst_skew = worst_skew.max(reference.skew_us());
        if !reference.agrees() {
            error("skew-us", reference.skew_us());
        }
        if now() / HALF > crossed {
            crossed = now() / HALF;
            // Bound the output for fast tick rates.
            if crossed <= 40 {
                println!("crossed boundary {crossed}, {}", shared().timing);
            }
        }
        if now() > give_up {
            error("workers-stuck", shared().running as u64);
            break;
        }
    }
    publish();

    let s = shared();
    check!(
        r,
        "workload",
        s.errors == 0 && s.timing.count > 0,
        "{}, {} errors",
        s.timing,
        s.errors
    );
    check!(
        r,
        "reference-agrees",
        worst_skew <= SKEW_US,
        "worst skew {worst_skew} us"
    );
    r.finish(board.led).await
}
