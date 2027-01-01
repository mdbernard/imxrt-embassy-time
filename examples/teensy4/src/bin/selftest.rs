//! Hardware-in-the-loop tests for `imxrt-embassy-time`. Results go to USB serial.
//! The LED blinks slowly on success and quickly on failure.

#![no_std]
#![no_main]

use core::future::pending;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::select;
use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, TICK_HZ, Ticker, Timer, with_timeout};
use teensy4_bsp::ral::gpt;
use teensy4_examples::harness::{
    HALF, Reference, Report, SLACK_US, TICK_US, alarm_armed, announce, now, sleep_until,
    spawn_sleepers, ticks_ms, ticks_us, us, wait_for_sleepers, woken,
};
use teensy4_examples::{arm_watchdog, check, gpt_interrupts, gpt_regs};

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
    let prepared = teensy4_examples::prepare();
    arm_watchdog(15_000);
    announce("selftest", 30);

    // Queue a wakeup before the driver starts.
    let early_deadline = [ticks_ms(5)];
    spawn_sleepers(spawner, &early_deadline);
    yield_now().await;

    let mut board = prepared.start();
    let reference = Reference::start(&mut board.pit);
    let mut r = Report::default();

    check!(
        r,
        "zero-before-init",
        board.ticks_before_init == 0,
        "{}",
        board.ticks_before_init
    );

    let control = gpt_regs().CR.read();
    let wanted = gpt::CR::EN::mask | gpt::CR::FRR::mask | gpt::CR::WAITEN::mask;
    let source = (control & gpt::CR::CLKSRC::mask) >> gpt::CR::CLKSRC::offset;
    let prescaler = gpt_regs().PR.read();
    check!(
        r,
        "configured",
        control & wanted == wanted
            && source == gpt::CR::CLKSRC::RW::CLKSRC_1
            && prescaler as u64 == teensy4_examples::PERCLK_HZ as u64 / TICK_HZ - 1,
        "CR {control:#x}, PR {prescaler:#x}"
    );

    let awake = wait_for_sleepers(&reference, early_deadline[0] + ticks_ms(100)).await;
    let timing = woken(&early_deadline);
    check!(
        r,
        "queued-before-init",
        awake && timing.early == 0 && timing.worst_us() < 5 * SLACK_US,
        "{timing}"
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
        monotonic && (19_900 - TICK_US.min(19_900)..20_200 + TICK_US).contains(&elapsed),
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
        (1_000_000..1_000_000 + SLACK_US).contains(&elapsed)
            && measured.abs_diff(elapsed) < 100 + TICK_US,
        "driver {elapsed} us, pit {measured} us"
    );

    // Short deadlines, where arming races the counter.
    let (mut early, mut worst) = (0u32, 0u64);
    // Keep this phase near a second or two at slow tick rates.
    let (rounds, span) = if TICK_HZ < 10_000 {
        (400, 8)
    } else {
        (5000, 40)
    };
    for i in 0..rounds {
        let at = Instant::now() + Duration::from_ticks(i % span);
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

    // With a slow tick, check against the PIT that the wakeup lands on the
    // requested tick edge. The best of several tries filters out noise.
    if TICK_US >= 100 {
        let mut best = u64::MAX;
        for ahead in 1..=5 {
            let before = now();
            while now() == before {}
            let edge = reference.micros();
            let at = now() + ahead;
            sleep_until(at).await;
            let took = reference.micros() - edge;
            best = best.min(took.saturating_sub(us(ahead)));
        }
        check!(
            r,
            "on-tick-edge",
            best < TICK_US / 2,
            "{best} us after the edge"
        );
    }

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
    spawner.spawn(sleeper(1, base + Duration::from_ticks(3 * HALF)).unwrap());
    yield_now().await;
    let deferred = !alarm_armed();
    Timer::after_millis(5).await;
    let took = base.elapsed().as_micros();
    check!(
        r,
        "preempt-far-deadline",
        deferred && took < 5_000 + SLACK_US && FINISHED.load(Ordering::Relaxed) == 0,
        "{took} us, deferred {deferred}"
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
    critical_section::with(|_| reference.busy_wait_us(5_000));
    // Scheduling another timer here would also wake the sleeper and hide
    // a lost interrupt, so only yield.
    let limit = reference.now() + ticks_ms(20);
    while FINISHED.load(Ordering::Relaxed) == 0 && reference.now() < limit {
        yield_now().await;
    }
    let woke = FINISHED.load(Ordering::Relaxed) == 1;
    check!(r, "masked", woke, "woke after unmask: {woke}");

    // More waiting tasks than the smallest generic queue holds.
    let base = now();
    let deadlines: [u64; 14] = core::array::from_fn(|i| base + ticks_ms(5 + (i as u64 * 5) % 14));
    spawn_sleepers(spawner, &deadlines);
    let awake = wait_for_sleepers(&reference, base + ticks_ms(200)).await;
    let timing = woken(&deadlines);
    check!(
        r,
        "many-sleepers",
        awake && timing.early == 0 && timing.worst_us() < 4 * SLACK_US,
        "{timing}"
    );

    // Several timers awaited by one task.
    let base = Instant::now();
    let at = |ms| Timer::at(base + Duration::from_millis(ms));
    embassy_futures::join::join3(at(9), at(3), at(6)).await;
    let took = base.elapsed().as_micros();
    check!(
        r,
        "joined",
        (9_000..9_000 + SLACK_US).contains(&took),
        "{took} us"
    );

    if let Some(count) = gpt_interrupts() {
        let before = count;
        Timer::after_ticks(ticks_us(2_000)).await;
        let after = gpt_interrupts().unwrap_or(0);
        check!(r, "custom-interrupt", after > before, "{after} handled");
    }

    #[cfg(feature = "generic-queue")]
    {
        // Only the generic queue accepts wakers from outside the executor.
        let start = Instant::now();
        embassy_futures::block_on(Timer::after_millis(5));
        let took = start.elapsed().as_micros();
        check!(
            r,
            "foreign-waker",
            (5_000..5_000 + SLACK_US).contains(&took),
            "{took} us"
        );
    }

    let skew = reference.skew_us();
    check!(r, "reference-agrees", reference.agrees(), "skew {skew} us");

    r.finish(board.led).await
}
