//! Helpers shared by the hardware-in-the-loop tests.

use core::cell::RefCell;
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};

use critical_section::Mutex;
use embassy_futures::yield_now;
use embassy_time::{Duration, Instant, TICK_HZ, Timer};
use teensy4_bsp::board::Led;
use teensy4_bsp::hal::pit::{Channel, Pit};
use teensy4_bsp::ral::{self, gpt};

use crate::{PERCLK_HZ, STATUS, arm_watchdog, disarm_watchdog, gpt_regs, println};

/// Ticks between the driver's housekeeping interrupts.
pub const HALF: u64 = 1 << 31;

/// PERCLK cycles per driver tick.
const DIVIDER: u64 = PERCLK_HZ as u64 / TICK_HZ;

/// Length of one tick in microseconds, rounded up.
pub const TICK_US: u64 = 1_000_000u64.div_ceil(TICK_HZ);

/// Allowed lateness for a wakeup, in microseconds.
pub const SLACK_US: u64 = if cfg!(debug_assertions) { 2000 } else { 500 } + TICK_US;

/// Lateness that means an interrupt was missed, in microseconds.
pub const MISSED_US: u64 = 10_000 + 2 * TICK_US;

/// Allowed disagreement with the reference clock, in microseconds.
pub const SKEW_US: u64 = 100 + TICK_US;

pub fn now() -> u64 {
    Instant::now().as_ticks()
}

pub const fn us(ticks: u64) -> u64 {
    Duration::from_ticks(ticks).as_micros()
}

pub const fn ticks_us(micros: u64) -> u64 {
    Duration::from_micros(micros).as_ticks()
}

pub const fn ticks_ms(millis: u64) -> u64 {
    Duration::from_millis(millis).as_ticks()
}

/// Parse a decimal number given at build time through an environment
/// variable.
pub const fn build_param(value: Option<&str>, default: u64) -> u64 {
    let Some(value) = value else {
        return default;
    };
    let bytes = value.as_bytes();
    assert!(!bytes.is_empty(), "empty build parameter");
    let mut n = 0;
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i].is_ascii_digit(), "build parameter is not a number");
        n = n * 10 + (bytes[i] - b'0') as u64;
        i += 1;
    }
    n
}

pub fn set_status(index: usize, value: u64) {
    STATUS[index].store(value.min(u32::MAX as u64) as u32, Ordering::Relaxed);
}

#[derive(Default)]
pub struct Report {
    pub failed: u32,
}

impl Report {
    pub fn check(&mut self, name: &str, ok: bool, detail: fmt::Arguments) {
        if !ok {
            self.failed += 1;
        }
        let status = if ok { "PASS" } else { "FAIL" };
        println!("{status} {name}: {detail}");
    }

    /// Report the outcome and blink the LED: slowly on success, quickly on
    /// failure.
    pub async fn finish(self, led: Led) -> ! {
        disarm_watchdog();
        println!("DONE {} failed", self.failed);
        let period = if self.failed == 0 { 500 } else { 80 };
        loop {
            led.toggle();
            Timer::after_millis(period).await;
        }
    }
}

#[macro_export]
macro_rules! check {
    ($r:expr, $name:expr, $ok:expr, $($arg:tt)*) => {
        $r.check($name, $ok, format_args!($($arg)*))
    };
}

/// Announce a test run. `limit_secs` tells the host how long to wait for
/// the result.
pub fn announce(name: &str, limit_secs: u64) {
    println!(
        "imxrt-embassy-time {name} on {} at {TICK_HZ} Hz",
        crate::GPT_NAME
    );
    println!("LIMIT {limit_secs}");
}

/// Fail the run if the watchdog is not re-armed before `deadline` plus a
/// margin.
pub fn guard(deadline: u64) {
    let wait = Duration::from_ticks(deadline.saturating_sub(now())).as_millis();
    arm_watchdog((wait + 2000).min(u32::MAX as u64 / 2) as u32);
}

/// A 64-bit reference clock made from two chained PIT channels. It shares
/// PERCLK with the GPT, so the two should advance in lockstep.
#[derive(Clone, Copy)]
pub struct Reference {
    offset: u64,
}

fn pit_cycles() -> u64 {
    // SAFETY: `Reference::start` configured these channels and nothing
    // reconfigures them afterward.
    let pit = unsafe { &*ral::pit::PIT };
    critical_section::with(|_| {
        // Reading the high half latches the low half.
        let mut high = pit.LTMR64H.read();
        let mut low = pit.LTMR64L.read();
        // ERR050130: the high half lags by one cycle after a reload.
        if low == u32::MAX {
            high = pit.LTMR64H.read();
            low = pit.LTMR64L.read();
        }
        !((high as u64) << 32 | low as u64)
    })
}

fn cycles_to_us(cycles: u64) -> u64 {
    const HZ: u64 = PERCLK_HZ as u64;
    cycles / HZ * 1_000_000 + cycles % HZ * 1_000_000 / HZ
}

impl Reference {
    /// Start the reference, aligned with the driver's clock.
    pub fn start(pit: &mut Pit) -> Self {
        // SAFETY: the caller holds the PIT, and this sets the full 32-bit
        // period that the HAL's setter cannot express.
        let regs = unsafe { &*ral::pit::PIT };
        regs.TIMER[0].LDVAL.write(u32::MAX);
        regs.TIMER[1].LDVAL.write(u32::MAX);
        pit.enable_chaining(Channel::Chan1).unwrap();
        pit.enable(Channel::Chan1);
        pit.enable(Channel::Chan0);
        // The counters load on the next PERCLK cycle.
        cortex_m::asm::delay(10_000);
        critical_section::with(|_| Self {
            offset: now().wrapping_sub(pit_cycles() / DIVIDER),
        })
    }

    /// Reference time in driver ticks.
    pub fn now(&self) -> u64 {
        (pit_cycles() / DIVIDER).wrapping_add(self.offset)
    }

    /// Reference time in microseconds.
    pub fn micros(&self) -> u64 {
        cycles_to_us(pit_cycles())
    }

    /// How far the driver's clock is from the reference, in microseconds.
    pub fn skew_us(&self) -> u64 {
        critical_section::with(|_| {
            let before = pit_cycles();
            let driver = now().wrapping_sub(self.offset).wrapping_mul(DIVIDER);
            let after = pit_cycles();
            let skew = if driver < before {
                before - driver
            } else {
                driver.saturating_sub(after)
            };
            cycles_to_us(skew)
        })
    }

    /// Whether the driver's clock agrees with the reference.
    pub fn agrees(&self) -> bool {
        self.skew_us() <= SKEW_US
    }

    pub fn busy_wait_us(&self, micros: u64) {
        let end = self.micros() + micros;
        while self.micros() < end {}
    }
}

/// xorshift32.
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9) | 1)
    }

    pub fn next_u32(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    /// A value in `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        ((self.next_u32() as u64) << 32 | self.next_u32() as u64) % n.max(1)
    }
}

/// Whether the driver has its alarm interrupt enabled.
pub fn alarm_armed() -> bool {
    gpt_regs().IR.read() & gpt::IR::OF1IE::mask != 0
}

/// Whether a half-period or rollover event is waiting to be serviced.
pub fn boundary_pending() -> bool {
    gpt_regs().SR.read() & (gpt::SR::OF2::mask | gpt::SR::ROV::mask) != 0
}

/// Accumulated wakeup timing.
#[derive(Clone, Copy, Default)]
pub struct Lateness {
    pub count: u64,
    pub early: u64,
    pub worst: u64,
}

impl Lateness {
    pub const fn new() -> Self {
        Self {
            count: 0,
            early: 0,
            worst: 0,
        }
    }

    /// Record a wakeup for `at` observed at `woke`. Returns the lateness.
    pub fn record(&mut self, at: u64, woke: u64) -> u64 {
        self.count += 1;
        if woke < at {
            self.early += 1;
        }
        let late = woke.saturating_sub(at);
        self.worst = self.worst.max(late);
        late
    }

    pub fn worst_us(&self) -> u64 {
        us(self.worst)
    }

    pub fn ok(&self) -> bool {
        self.early == 0 && self.worst_us() < SLACK_US
    }
}

impl fmt::Display for Lateness {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} wakeups, early {}, worst {} us late",
            self.count,
            self.early,
            self.worst_us()
        )
    }
}

/// Sleep until `at` and return the time of waking.
pub async fn sleep_until(at: u64) -> u64 {
    Timer::at(Instant::from_ticks(at)).await;
    now()
}

const SLEEPERS: usize = 16;
static WOKE: Mutex<RefCell<[u64; SLEEPERS]>> = Mutex::new(RefCell::new([0; SLEEPERS]));
static SLEEPING: AtomicU32 = AtomicU32::new(0);

#[embassy_executor::task(pool_size = 16)]
async fn sleeper(id: usize, at: u64) {
    let woke = sleep_until(at).await;
    critical_section::with(|cs| WOKE.borrow_ref_mut(cs)[id] = woke);
    SLEEPING.fetch_sub(1, Ordering::Relaxed);
}

/// Start one task per deadline, up to 16. Collect results with [`woken`].
pub fn spawn_sleepers(spawner: embassy_executor::Spawner, deadlines: &[u64]) {
    assert!(deadlines.len() <= SLEEPERS);
    SLEEPING.store(deadlines.len() as u32, Ordering::Relaxed);
    for (id, &at) in deadlines.iter().enumerate() {
        spawner.spawn(sleeper(id, at).unwrap());
    }
}

pub fn all_awake() -> bool {
    SLEEPING.load(Ordering::Relaxed) == 0
}

/// Wait for every sleeper without scheduling another timer, which could
/// hide a lost interrupt. Gives up at `limit` on the reference clock.
pub async fn wait_for_sleepers(reference: &Reference, limit: u64) -> bool {
    while !all_awake() {
        if reference.now() > limit {
            return false;
        }
        yield_now().await;
    }
    true
}

/// Timing of the sleepers started with `deadlines`.
pub fn woken(deadlines: &[u64]) -> Lateness {
    let woke = critical_section::with(|cs| *WOKE.borrow_ref(cs));
    let mut lateness = Lateness::new();
    for (&at, &woke) in deadlines.iter().zip(&woke) {
        lateness.record(at, woke);
    }
    lateness
}
