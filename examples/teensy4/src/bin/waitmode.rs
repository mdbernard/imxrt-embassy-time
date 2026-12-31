//! Tests that the driver keeps time and wakes the core while the chip is
//! in its low-power wait mode.
//!
//! `teensy4-bsp` normally keeps the chip in run mode, and the executor
//! idles with WFE, so this test enters wait mode itself with WFI. The
//! 32 kHz real-time clock serves as the reference, because it does not
//! depend on PERCLK. The spare GPT, running from that same 32 kHz clock,
//! wakes the core if the driver fails to.

#![no_std]
#![no_main]

use core::future::{Future, poll_fn};
use core::pin::pin;
use core::task::Poll;

use cortex_m::asm;
use cortex_m::peripheral::NVIC;
use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use teensy4_bsp::hal::ccm::clock_gate;
use teensy4_bsp::hal::gpt::{ClockSource, Gpt, Mode, OutputCompareRegister::OCR1};
use teensy4_bsp::hal::snvs::srtc::Srtc;
use teensy4_bsp::ral::{self, Interrupt, ccm, gpc, gpt, iomuxc_gpr};
use teensy4_examples::harness::{
    Lateness, Reference, Report, SLACK_US, TICK_US, announce, now, ticks_ms, us,
};
use teensy4_examples::{Extras, GPT_IRQ, arm_watchdog, check, gpt_regs, println};

const BACKUP_IRQ: Interrupt = if cfg!(feature = "gpt2") {
    Interrupt::GPT1
} else {
    Interrupt::GPT2
};

/// How long after the deadline the backup timer wakes the core.
const BACKUP_MS: u64 = 200;

/// Allowed disagreement with the real-time clock, in microseconds.
const RTC_SLACK_US: u64 = 2_000 + TICK_US;

/// Allowed lateness when waking from wait mode, in microseconds.
const WAKE_SLACK_US: u64 = SLACK_US + 1_000;

fn rtc_us(rtc: &Srtc) -> u64 {
    let (secs, micros) = rtc.get_with_micros();
    secs as u64 * 1_000_000 + micros as u64
}

fn gpc_masks(gpc: &gpc::RegisterBlock) -> [&ral::RWRegister<u32>; 5] {
    [&gpc.IMR1, &gpc.IMR2, &gpc.IMR3, &gpc.IMR4, &gpc.IMR5]
}

/// Allow or forbid `irq` to wake the chip from a low-power mode.
fn set_wakeup(gpc: &gpc::RegisterBlock, irq: Interrupt, allow: bool) {
    let n = irq as usize;
    let reg = gpc_masks(gpc)[n / 32];
    let bit = 1 << (n % 32);
    // A set bit masks the interrupt.
    reg.write(if allow {
        reg.read() & !bit
    } else {
        reg.read() | bit
    });
}

struct Sleeper {
    ccm: ccm::CCM,
    gpc: gpc::GPC,
    gpr: iomuxc_gpr::IOMUXC_GPR,
    backup: Gpt,
    rtc: Srtc,
    pit: Reference,
}

/// What happened during one sleep.
struct Nap {
    /// Driver time on waking.
    woke: u64,
    driver_us: u64,
    rtc_us: u64,
    pit_us: u64,
    /// Whether the driver's interrupt ended the sleep.
    by_driver: bool,
}

impl Sleeper {
    fn new(extras: Extras, pit: Reference) -> Self {
        let Extras {
            spare_gpt: mut backup,
            ccm,
            srtc,
            mut snvs_lp_core,
        } = extras;
        // SAFETY: nothing else in this program uses these peripherals.
        let (gpc, gpr) = unsafe { (gpc::GPC::instance(), iomuxc_gpr::IOMUXC_GPR::instance()) };

        // Keep the core's memory clocks on if an interrupt arrives while
        // entering a low-power mode.
        ccm.CGPR
            .write(ccm.CGPR.read() | ccm::CGPR::INT_MEM_CLK_LPM::mask);
        // Part of the ERR050143 workaround: hold GPR_IRQ asserted.
        gpr.GPR1
            .write(gpr.GPR1.read() | iomuxc_gpr::GPR1::GINT::mask);
        NVIC::mask(Interrupt::GPR_IRQ);
        // SAFETY: only the sleep configuration bit changes.
        unsafe { cortex_m::Peripherals::steal().SCB.clear_sleepdeep() };

        backup.disable();
        backup.set_clock_source(ClockSource::LowFrequencyReferenceClock);
        backup.set_divider(1);
        backup.set_mode(Mode::Restart);
        backup.set_reset_on_enable(true);
        backup.set_wait_mode_enable(true);
        backup.set_output_interrupt_on_compare(OCR1, true);

        Self {
            ccm,
            gpc,
            gpr,
            backup,
            rtc: srtc.enable(&mut snvs_lp_core),
            pit,
        }
    }

    /// Sleep until the driver or the backup timer raises an interrupt.
    /// With `wait` false, the core sleeps and the chip stays in run mode.
    fn nap(&mut self, wait: bool, limit_ms: u64) -> Nap {
        use ccm::CLPCR;

        self.backup.disable();
        self.backup
            .set_output_compare_count(OCR1, (limit_ms * 32_768 / 1000) as u32);
        self.backup.clear_elapsed(OCR1);

        cortex_m::interrupt::disable();
        // The console's 1 kHz interrupt would end the sleep at once.
        NVIC::mask(Interrupt::USB_OTG1);
        self.backup.enable();
        NVIC::unpend(BACKUP_IRQ);
        // SAFETY: interrupts are disabled here, and this one is masked
        // again before they are re-enabled.
        unsafe { NVIC::unmask(BACKUP_IRQ) };

        let saved = gpc_masks(&self.gpc).map(|reg| reg.read());
        let run_mode = self.ccm.CLPCR.read();
        gpc_masks(&self.gpc)
            .iter()
            .for_each(|reg| reg.write(u32::MAX));
        set_wakeup(&self.gpc, GPT_IRQ, true);
        set_wakeup(&self.gpc, BACKUP_IRQ, true);

        let (t0, rtc0, pit0) = (now(), rtc_us(&self.rtc), self.pit.micros());
        if wait {
            // ERR050143: let a pending interrupt through the GPC while
            // selecting wait mode, or the chip may enter it before WFI.
            set_wakeup(&self.gpc, Interrupt::GPR_IRQ, true);
            self.ccm.CLPCR.write(
                (run_mode & !CLPCR::LPM::mask)
                    | (CLPCR::LPM::RW::LPM_1 << CLPCR::LPM::offset)
                    | CLPCR::ARM_CLK_DIS_ON_LPM::mask
                    | CLPCR::STBY_COUNT::mask
                    | CLPCR::BYPASS_LPM_HS0::mask
                    | CLPCR::BYPASS_LPM_HS1::mask
                    | CLPCR::MASK_SCU_IDLE::mask
                    | CLPCR::MASK_L2CC_IDLE::mask,
            );
            set_wakeup(&self.gpc, Interrupt::GPR_IRQ, false);
        }

        // With interrupts disabled, WFI still returns once one is pending.
        while !NVIC::is_pending(GPT_IRQ) && !NVIC::is_pending(BACKUP_IRQ) {
            asm::dsb();
            asm::isb();
            asm::wfi();
        }
        self.ccm.CLPCR.write(run_mode);
        let by_driver = NVIC::is_pending(GPT_IRQ);
        let (woke, rtc1, pit1) = (now(), rtc_us(&self.rtc), self.pit.micros());

        for (reg, mask) in gpc_masks(&self.gpc).iter().zip(saved) {
            reg.write(mask);
        }
        NVIC::mask(BACKUP_IRQ);
        self.backup.disable();
        self.backup.clear_elapsed(OCR1);
        NVIC::unpend(BACKUP_IRQ);
        // SAFETY: both were enabled on entry.
        unsafe {
            NVIC::unmask(Interrupt::USB_OTG1);
            cortex_m::interrupt::enable();
        }
        asm::isb();

        Nap {
            woke,
            driver_us: us(woke - t0),
            rtc_us: rtc1 - rtc0,
            pit_us: pit1 - pit0,
            by_driver,
        }
    }

    /// Arm a driver timer `ms` ahead and sleep through it.
    async fn nap_on_timer(&mut self, wait: bool, ms: u64) -> (u64, Nap) {
        arm_watchdog(5_000);
        let at = now() + ticks_ms(ms);
        let mut timer = pin!(Timer::at(Instant::from_ticks(at)));
        let _ = poll_fn(|cx| Poll::Ready(timer.as_mut().poll(cx))).await;
        let nap = self.nap(wait, ms + BACKUP_MS);
        if nap.by_driver {
            timer.await;
        }
        (at, nap)
    }

    fn set_gpt_override(&mut self, on: bool) {
        let bit = ccm::CMEOR::MOD_EN_OV_GPT::mask;
        let value = self.ccm.CMEOR.read() & !bit;
        self.ccm.CMEOR.write(if on { value | bit } else { value });
    }

    fn restore(&mut self) {
        self.gpr
            .GPR1
            .write(self.gpr.GPR1.read() & !iomuxc_gpr::GPR1::GINT::mask);
    }
}

/// Sleep repeatedly and check that the driver woke the core on time and
/// kept pace with the real-time clock.
async fn wakeups(r: &mut Report, s: &mut Sleeper, name: &str, lengths: &[u64]) {
    let mut timing = Lateness::new();
    let mut missed = 0;
    let (mut driver, mut rtc) = (0, 0);
    for &ms in lengths {
        let (at, nap) = s.nap_on_timer(true, ms).await;
        if !nap.by_driver {
            missed += 1;
            break;
        }
        timing.record(at, nap.woke);
        driver += nap.driver_us;
        rtc += nap.rtc_us;
    }
    let tolerance = RTC_SLACK_US + rtc / 500;
    check!(
        r,
        name,
        missed == 0
            && timing.early == 0
            && timing.worst_us() < WAKE_SLACK_US
            && driver.abs_diff(rtc) <= tolerance,
        "{timing}, missed {missed}, driver {driver} us, rtc {rtc} us"
    );
}

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let mut prepared = teensy4_examples::prepare();
    let extras = prepared.extras.take().unwrap();
    let mut board = prepared.start();
    announce("waitmode", 40);
    arm_watchdog(5_000);
    let pit = Reference::start(&mut board.pit);
    let mut s = Sleeper::new(extras, pit);
    let mut r = Report::default();

    let control = gpt_regs().CR.read();
    check!(
        r,
        "waiten-set",
        control & gpt::CR::WAITEN::mask != 0,
        "CR {control:#x}"
    );

    // Give the host time to attach before the console goes quiet.
    Timer::after_secs(2).await;
    println!("entering wait mode");
    Timer::after_millis(50).await;

    // Without a working backup, a missed wakeup would hang the board.
    let backup = s.nap(false, 50);
    let backup_ok = !backup.by_driver && backup.rtc_us.abs_diff(50_000) < 10_000;
    check!(r, "backup-timer", backup_ok, "{} us", backup.rtc_us);
    if !backup_ok {
        s.restore();
        r.finish(board.led).await
    }

    // The PIT's clock now stops in wait mode, which shows whether the
    // chip really entered it.
    clock_gate::pit().set(&mut s.ccm, clock_gate::Setting::OnlyRun);
    let (_, awake) = s.nap_on_timer(false, 100).await;
    check!(
        r,
        "run-mode-baseline",
        awake.by_driver && awake.pit_us.abs_diff(awake.rtc_us) <= RTC_SLACK_US,
        "pit {} us, rtc {} us",
        awake.pit_us,
        awake.rtc_us
    );
    let (_, asleep) = s.nap_on_timer(true, 100).await;
    check!(
        r,
        "entered-wait-mode",
        asleep.rtc_us >= 90_000 && asleep.pit_us < asleep.rtc_us / 2,
        "pit {} us, rtc {} us",
        asleep.pit_us,
        asleep.rtc_us
    );
    clock_gate::pit().set(&mut s.ccm, clock_gate::ON);

    wakeups(&mut r, &mut s, "short-sleeps", &[10; 20]).await;
    wakeups(&mut r, &mut s, "medium-sleeps", &[50, 100, 150, 200]).await;
    wakeups(&mut r, &mut s, "long-sleep", &[2_000]).await;

    // Out of reset the clock controller ignores the GPT's request to gate
    // its clock. Honor it, so that only WAITEN keeps the counter going.
    let cmeor = s.ccm.CMEOR.read();
    s.set_gpt_override(false);
    wakeups(&mut r, &mut s, "without-clock-override", &[100, 200, 300]).await;
    s.ccm.CMEOR.write(cmeor);

    // The backup path works, and the clock runs on with no alarm armed.
    arm_watchdog(5_000);
    let idle = s.nap(true, 300);
    check!(
        r,
        "idle-in-wait-mode",
        !idle.by_driver && idle.driver_us.abs_diff(idle.rtc_us) <= RTC_SLACK_US,
        "driver {} us, rtc {} us",
        idle.driver_us,
        idle.rtc_us
    );

    s.restore();
    let start = now();
    Timer::after_millis(10).await;
    let took = us(now() - start);
    check!(
        r,
        "after-wait-mode",
        (10_000..10_000 + SLACK_US).contains(&took),
        "{took} us"
    );

    r.finish(board.led).await
}
