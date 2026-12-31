//! Tests the driver across real half-period and rollover boundaries.
//!
//! The run spans six boundaries. Build with `fast-tick` to finish in about
//! four and a half minutes; at 1 MHz it takes over three hours. Build with
//! `custom-interrupt` to also check how many interrupts were handled.

#![no_std]
#![no_main]

use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};

use cortex_m::peripheral::NVIC;
use critical_section::Mutex;
use embassy_executor::Spawner;
use embassy_time::TICK_HZ;
use teensy4_bsp::hal::pit::{Channel, Pit};
use teensy4_bsp::ral::{self, Interrupt, interrupt};
use teensy4_examples::harness::{
    HALF, Lateness, Reference, Report, SLACK_US, alarm_armed, all_awake, announce,
    boundary_pending, guard, now, set_status, sleep_until, spawn_sleepers, ticks_ms, ticks_us,
    wait_for_sleepers, woken,
};
use teensy4_examples::{GPT_IRQ, PERCLK_HZ, check, gpt_interrupts, println};

/// Time to get ready before a boundary.
const LEAD: u64 = ticks_ms(20);

async fn wait_until(at: u64) -> u64 {
    guard(at);
    sleep_until(at).await
}

fn handled_since(before: Option<u32>) -> Option<u32> {
    Some(gpt_interrupts()? - before?)
}

/// The first boundary at least `LEAD` away.
fn next_boundary() -> u64 {
    ((now() + 2 * LEAD) / HALF + 1) * HALF
}

fn check_reference(r: &mut Report, reference: &Reference) {
    let skew = reference.skew_us();
    check!(r, "reference-agrees", reference.agrees(), "skew {skew} us");
}

/// Deadlines on and around a boundary, all armed in advance.
async fn edges(r: &mut Report, spawner: Spawner, reference: &Reference, name: &str) {
    let b = next_boundary();
    wait_until(b - LEAD).await;
    let deadlines = [
        b - ticks_us(1000),
        b - 3,
        b - 1,
        b,
        b + 1,
        b + 3,
        b + ticks_us(1000),
    ];
    spawn_sleepers(spawner, &deadlines);
    guard(b);
    // Sleep alongside them, so the wakeups come from interrupts.
    sleep_until(b + ticks_ms(5)).await;
    let awake = wait_for_sleepers(reference, b + ticks_ms(100)).await;
    let timing = woken(&deadlines);
    // Several tasks waking together queue up behind each other.
    check!(
        r,
        name,
        awake && timing.early == 0 && timing.worst_us() < 2 * SLACK_US,
        "{timing}"
    );
    check!(r, "boundary-serviced", !boundary_pending(), "at {b:#x}");
}

/// One task idles across more than a full wrap of the counter. Nothing
/// else touches the driver, so only its own interrupts can carry on.
async fn idle(r: &mut Report, reference: &Reference) {
    let start = now();
    let at = start + 2 * HALF + TICK_HZ;
    let crossings = (at / HALF - start / HALF) as u32;
    let before = gpt_interrupts();
    let mut timer = core::pin::pin!(wait_until(at));
    // Poll once to arm, then inspect the hardware.
    let _ = core::future::poll_fn(|cx| {
        let _ = timer.as_mut().poll(cx);
        core::task::Poll::Ready(())
    })
    .await;
    let deferred = !alarm_armed();
    let woke = timer.await;
    let handled = handled_since(before);
    let mut timing = Lateness::new();
    timing.record(at, woke);
    // One interrupt per boundary and one for the deadline. Allow a stray.
    let counted = handled.is_none_or(|n| (crossings..=crossings + 3).contains(&n));
    check!(
        r,
        "idle-across-wrap",
        deferred && counted && timing.ok(),
        "{timing}, {crossings} boundaries, {} interrupts",
        handled.map_or(-1, i64::from)
    );
    check_reference(r, reference);
}

/// Hold off the GPT interrupt across a boundary.
async fn delayed(r: &mut Report, spawner: Spawner, reference: &Reference) {
    let b = next_boundary();
    wait_until(b - LEAD).await;
    guard(b);
    let deadlines = [b + ticks_ms(2)];
    spawn_sleepers(spawner, &deadlines);
    embassy_futures::yield_now().await;

    // Masking only this interrupt keeps the console alive.
    NVIC::mask(GPT_IRQ);
    cortex_m::asm::dsb();
    cortex_m::asm::isb();
    let mut last = now();
    let mut monotonic = true;
    let mut agreed = true;
    while reference.now() < b + ticks_ms(20) {
        let t = now();
        monotonic &= t >= last;
        last = t;
        agreed &= reference.agrees();
    }
    let held = boundary_pending() && !all_awake();
    // SAFETY: the driver owns this interrupt and had it enabled.
    unsafe { NVIC::unmask(GPT_IRQ) };
    cortex_m::asm::dsb();
    cortex_m::asm::isb();

    let awake = wait_for_sleepers(reference, b + ticks_ms(200)).await;
    check!(
        r,
        "delayed-interrupt",
        monotonic && agreed && held && awake && !boundary_pending(),
        "monotonic {monotonic}, agreed {agreed}, held {held}, woke {awake}"
    );
}

static OBSERVED: Mutex<Cell<(u64, u32, u32)>> = Mutex::new(Cell::new((0, 0, 0)));
static PREEMPTIONS: AtomicU32 = AtomicU32::new(0);

#[cortex_m_rt::interrupt]
fn PIT() {
    // SAFETY: only this handler touches channel 2's flag while it runs.
    unsafe { (*ral::pit::PIT).TIMER[2].TFLG.write(1) };
    let t = now();
    critical_section::with(|cs| {
        let cell = OBSERVED.borrow(cs);
        let (last, backwards, jumps) = cell.get();
        let backwards = backwards + (t < last) as u32;
        let jumps = jumps + (last != 0 && t > last + HALF / 2) as u32;
        cell.set((t, backwards, jumps));
    });
    PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
    cortex_m::asm::dsb();
}

/// Read the clock in a loop while a higher-priority interrupt does too.
async fn preempted(r: &mut Report, reference: &Reference, pit: &mut Pit) {
    let b = next_boundary();
    wait_until(b - LEAD).await;
    guard(b);

    // SAFETY: critical sections mask every interrupt, so priorities do
    // not affect them.
    unsafe {
        let mut nvic = cortex_m::Peripherals::steal().NVIC;
        nvic.set_priority(GPT_IRQ, 0x80);
        nvic.set_priority(Interrupt::PIT, 0x40);
    }
    // An odd period, so samples drift across the boundary.
    pit.set_load_timer_value(Channel::Chan2, PERCLK_HZ / 100_000 * 3 + 7);
    pit.clear_elapsed(Channel::Chan2);
    pit.set_interrupt_enable(Channel::Chan2, true);
    pit.enable(Channel::Chan2);
    // SAFETY: the handler shares state only through critical sections.
    unsafe { NVIC::unmask(Interrupt::PIT) };

    let mut last = now();
    let mut errors = 0u32;
    let mut reads = 0u32;
    while last < b + LEAD {
        let seen = critical_section::with(|cs| OBSERVED.borrow(cs).get().0);
        let t = now();
        if t < last || t < seen || t > last + HALF / 2 {
            errors += 1;
        }
        last = t;
        reads += 1;
    }

    NVIC::mask(Interrupt::PIT);
    pit.disable(Channel::Chan2);
    pit.clear_elapsed(Channel::Chan2);
    // SAFETY: as above.
    unsafe { cortex_m::Peripherals::steal().NVIC.set_priority(GPT_IRQ, 0) };

    let (_, backwards, jumps) = critical_section::with(|cs| OBSERVED.borrow(cs).get());
    let samples = PREEMPTIONS.load(Ordering::Relaxed);
    check!(
        r,
        "preempted-reads",
        errors == 0 && backwards == 0 && jumps == 0 && samples > 100,
        "{reads} reads, {samples} preemptions, {} errors",
        errors + backwards + jumps
    );
    check_reference(r, reference);
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut board = teensy4_examples::setup();
    let reference = Reference::start(&mut board.pit);
    let mut r = Report::default();
    let spacing = HALF / TICK_HZ;
    announce("rollover", 7 * spacing + 60);
    println!("one boundary every {spacing} s, six in total");

    set_status(0, 1);
    edges(&mut r, spawner, &reference, "half-period-edges").await;
    set_status(0, 2);
    edges(&mut r, spawner, &reference, "rollover-edges").await;
    check_reference(&mut r, &reference);
    set_status(0, 3);
    idle(&mut r, &reference).await;
    set_status(0, 4);
    delayed(&mut r, spawner, &reference).await;
    set_status(0, 5);
    preempted(&mut r, &reference, &mut board.pit).await;
    set_status(0, 6);

    r.finish(board.led).await
}
