//! Stresses the race between arming an alarm and the counter passing it.
//!
//! Set `STRESS_COUNT` at build time to change the number of deadlines.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_time::{Instant, TICK_HZ, Timer};
use teensy4_bsp::board::ARM_FREQUENCY;
use teensy4_examples::harness::{
    Lateness, MISSED_US, Reference, Report, Rng, announce, build_param, now, set_status,
    sleep_until, ticks_us, us,
};
use teensy4_examples::{arm_watchdog, check, println};

const SLOW: bool = TICK_HZ < 10_000;
const COUNT: u64 = build_param(
    option_env!("STRESS_COUNT"),
    if SLOW { 10_000 } else { 2_000_000 },
);

/// Deadlines fall this many ticks ahead at most. At fast rates, reach past
/// the time it takes to arm an alarm.
const SPAN: u64 = if SLOW {
    8
} else if TICK_HZ > 1_000_000 {
    ticks_us(10)
} else {
    100
};

/// Core cycles in one tick, capped so that slow ticks stay quick to test.
const PHASE: u64 = {
    let cycles = ARM_FREQUENCY as u64 / TICK_HZ;
    if cycles > 60_000 { 60_000 } else { cycles }
};

const BATCH: u64 = if SLOW { 50 } else { 2_000 };

static STOP: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Keeps a second, slightly later deadline pending, so that arming has to
/// replace an alarm that is already set.
#[embassy_executor::task]
async fn background() {
    let mut rng = Rng::new(7);
    while !STOP.load(Ordering::Relaxed) {
        let at = now() + ticks_us(200) + rng.below(ticks_us(2000));
        Timer::at(Instant::from_ticks(at)).await;
    }
    STOPPED.store(true, Ordering::Relaxed);
}

/// Returns false if a wakeup was missed.
async fn phase(r: &mut Report, name: &str, rng: &mut Rng, count: u64, done: &mut u64) -> bool {
    let mut timing = Lateness::new();
    let mut histogram = [0u64; 5];
    for i in 0..count {
        if i % BATCH == 0 {
            arm_watchdog(2_000);
            set_status(0, *done);
            set_status(1, timing.worst_us());
        }
        let ahead = rng.below(SPAN + 1);
        let spin = rng.below(PHASE) as u32;
        let at = now() + ahead;
        cortex_m::asm::delay(spin);
        let woke = sleep_until(at).await;
        let late_ticks = timing.record(at, woke);
        let late = us(late_ticks);
        *done += 1;
        let bucket = if SLOW {
            late_ticks.min(4) as usize
        } else {
            [25, 50, 100, 500]
                .iter()
                .filter(|&&edge| late >= edge)
                .count()
        };
        histogram[bucket] += 1;
        if late >= MISSED_US {
            check!(
                r,
                name,
                false,
                "missed wakeup {ahead} ticks ahead: {timing}"
            );
            return false;
        }
    }
    // At slow tick rates, most wakeups should land on the requested tick.
    let prompt = !SLOW || count == 0 || histogram[0] > count / 2;
    check!(r, name, timing.early == 0 && prompt, "{timing}");
    let [a, b, c, d, e] = histogram;
    if SLOW {
        println!("  late 0 ticks {a}, 1 {b}, 2 {c}, 3 {d}, more {e}");
    } else {
        println!("  late <25us {a}, <50us {b}, <100us {c}, <500us {d}, more {e}");
    }
    true
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut board = teensy4_examples::setup();
    let reference = Reference::start(&mut board.pit);
    let mut r = Report::default();
    // Generous: the average wait plus 200 us of overhead per deadline.
    let per_deadline = us(SPAN / 2) + 150;
    announce("stress", COUNT * per_deadline / 1_000_000 + 60);
    println!("{COUNT} deadlines, 0 to {SPAN} ticks ahead");

    let mut rng = Rng::new(0x5eed);
    let mut done = 0;
    let half = COUNT / 2;
    if phase(&mut r, "alone", &mut rng, half, &mut done).await {
        spawner.spawn(background().unwrap());
        phase(&mut r, "contended", &mut rng, COUNT - half, &mut done).await;
        STOP.store(true, Ordering::Relaxed);
        while !STOPPED.load(Ordering::Relaxed) {
            Timer::after_millis(1).await;
        }
    }
    set_status(0, done);

    let skew = reference.skew_us();
    check!(r, "reference-agrees", reference.agrees(), "skew {skew} us");
    r.finish(board.led).await
}
