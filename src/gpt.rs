//! General Purpose Timer (GPT) register access and the global driver
//! instance.

use core::cell::RefCell;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};
use core::task::Waker;

use cortex_m::peripheral::NVIC;
use critical_section::Mutex;
use embassy_time_driver::TICK_HZ;
use embassy_time_queue_utils::Queue;
use imxrt_ral::{Interrupt, gpt};

use crate::driver::{self, Alarms, Clock, HALF_PERIOD, Hardware};

const ALARM: usize = 0;
const HALF: usize = 1;
const ALARM_BIT: u32 = gpt::SR::OF1::mask;
const HALF_BIT: u32 = gpt::SR::OF2::mask;
const ROLLOVER_BIT: u32 = gpt::SR::ROV::mask;
const ALL_STATUS: u32 = 0x3f;
const BASE_INTERRUPTS: u32 = HALF_BIT | ROLLOVER_BIT;

/// Compare register value that raises an interrupt as the counter reaches
/// `count`. The GPT signals a match on the tick after the counter equals
/// the compare value.
const fn compare_for(count: u32) -> u32 {
    count.wrapping_sub(1)
}

struct Gpt(&'static gpt::RegisterBlock);

impl Hardware for Gpt {
    #[inline]
    fn counter(&self) -> u32 {
        self.0.CNT.read()
    }

    fn clear_status(&self) {
        // Status bits are write-one-to-clear.
        self.0.SR.write(ALL_STATUS);
    }

    fn arm(&self, compare: u32) {
        self.0.OCR[ALARM].write(compare_for(compare));
        self.0.SR.write(ALARM_BIT);
        self.0.IR.write(BASE_INTERRUPTS | ALARM_BIT);
    }

    fn disarm(&self) {
        self.0.IR.write(BASE_INTERRUPTS);
    }
}

struct Driver {
    /// Null until `init` has started the counter.
    regs: AtomicPtr<gpt::RegisterBlock>,
    clock: Clock,
    alarms: Mutex<RefCell<Alarms<Queue>>>,
}

embassy_time_driver::time_driver_impl!(
    static DRIVER: Driver = Driver {
        regs: AtomicPtr::new(ptr::null_mut()),
        clock: Clock::new(),
        alarms: Mutex::new(RefCell::new(Alarms::new(Queue::new()))),
    }
);

impl Driver {
    #[inline]
    fn gpt(&self) -> Option<Gpt> {
        // SAFETY: `init` only stores the address of a GPT it has taken
        // ownership of for the rest of the program.
        unsafe { self.regs.load(Ordering::Acquire).as_ref() }.map(Gpt)
    }
}

impl embassy_time_driver::Driver for Driver {
    fn now(&self) -> u64 {
        match self.gpt() {
            Some(gpt) => self.clock.now(&gpt),
            None => 0,
        }
    }

    fn schedule_wake(&self, at: u64, waker: &Waker) {
        critical_section::with(|cs| {
            let gpt = self.gpt();
            self.alarms
                .borrow_ref_mut(cs)
                .schedule(&self.clock, gpt.as_ref(), at, waker);
        });
    }
}

mod sealed {
    pub trait Sealed {
        fn into_regs(self) -> *const imxrt_ral::gpt::RegisterBlock;
    }
}

/// A General Purpose Timer (GPT) peripheral that can drive the clock:
/// GPT1 or GPT2.
///
/// Implemented for `imxrt_ral::gpt::GPT1` and `GPT2`, and with the `hal`
/// feature for `imxrt_hal::gpt::Gpt`.
#[allow(private_bounds)]
pub trait Instance: sealed::Sealed {}

macro_rules! ral_instance {
    ($($ty:ty),*) => {$(
        impl sealed::Sealed for $ty {
            fn into_regs(self) -> *const gpt::RegisterBlock {
                &*self
            }
        }
        impl Instance for $ty {}
    )*};
}
ral_instance!(gpt::GPT1, gpt::GPT2);

#[cfg(feature = "hal")]
impl sealed::Sealed for imxrt_hal::gpt::Gpt {
    fn into_regs(self) -> *const gpt::RegisterBlock {
        use imxrt_hal::gpt::Gpt as HalGpt;

        // `Gpt` hides which peripheral it wraps. Its only field is the
        // register block address, so read that back. `init` accepts the
        // result only if it equals the address of GPT1 or GPT2, and then
        // uses its own pointer. Probing registers instead would touch a
        // GPT the caller did not hand over, which may be unclocked.
        const { assert!(size_of::<HalGpt>() == size_of::<usize>()) };
        const { assert!(align_of::<HalGpt>() == align_of::<usize>()) };
        // SAFETY: `Gpt` is one pointer-sized, initialized word.
        let addr = unsafe { ptr::from_ref(&self).cast::<usize>().read() };
        ptr::without_provenance(addr)
    }
}

#[cfg(feature = "hal")]
impl Instance for imxrt_hal::gpt::Gpt {}

/// Start the global `embassy-time` clock on `gpt`.
///
/// `perclk_hz` is the frequency of the General Purpose Timer (GPT)
/// peripheral clock input. On i.MX RT10xx this is the CCM `PERCLK` root;
/// with `teensy4-bsp` pass `board::PERCLK_FREQUENCY`. The driver divides
/// it down to the `embassy-time` tick rate, which defaults to 1 MHz.
///
/// The GPT's clock gates must already be enabled. `teensy4-bsp` does this.
/// Keep the input clock at `perclk_hz` afterward, or time will run at the
/// wrong speed. On i.MX RT10xx the PIT shares `PERCLK` with the GPT.
///
/// This resets the GPT, discarding any configuration applied to it
/// earlier. It then unmasks the GPT's interrupt in the NVIC, even when the
/// `custom-interrupt` feature is enabled.
///
/// # Panics
///
/// - If called more than once.
/// - If `perclk_hz` is not an integer multiple of the tick rate between 1
///   and 4096.
/// - If `gpt` is neither GPT1 nor GPT2.
pub fn init(gpt: impl Instance, perclk_hz: u32) {
    let Some(divider) = driver::divider(perclk_hz, TICK_HZ) else {
        panic!("cannot divide a {perclk_hz} Hz clock to {TICK_HZ} Hz");
    };
    let addr = gpt.into_regs().addr();
    let (regs, irq) = if addr == gpt::GPT1.addr() {
        (gpt::GPT1, Interrupt::GPT1)
    } else if addr == gpt::GPT2.addr() {
        (gpt::GPT2, Interrupt::GPT2)
    } else {
        panic!("imxrt-embassy-time supports only GPT1 and GPT2");
    };

    critical_section::with(|cs| {
        assert!(
            DRIVER.regs.load(Ordering::Relaxed).is_null(),
            "imxrt-embassy-time::init called twice"
        );
        // SAFETY: `regs` is a valid GPT block and the caller gave up
        // ownership of it.
        let block = unsafe { &*regs };
        start(block, divider);
        DRIVER.regs.store(regs.cast_mut(), Ordering::Release);
        DRIVER
            .alarms
            .borrow_ref_mut(cs)
            .update(&DRIVER.clock, &Gpt(block));

        #[cfg(not(feature = "custom-interrupt"))]
        handlers::keep_linked();

        NVIC::unpend(irq);
        // SAFETY: the driver owns this GPT and all state its handler uses.
        unsafe { NVIC::unmask(irq) };
    });
}

fn start(regs: &gpt::RegisterBlock, divider: u32) {
    use gpt::CR;

    regs.CR.write(0);
    regs.CR.write(CR::SWR::mask);
    while regs.CR.read() & CR::SWR::mask != 0 {}
    regs.IR.write(0);

    // Keep counting while the core waits for interrupts.
    let config = (CR::CLKSRC::RW::CLKSRC_1 << CR::CLKSRC::offset)
        | CR::FRR::mask
        | CR::ENMOD::mask
        | CR::WAITEN::mask
        | CR::STOPEN::mask;
    regs.CR.write(config);
    regs.PR.write(divider - 1);
    regs.OCR[ALARM].write(u32::MAX);
    regs.OCR[HALF].write(compare_for(HALF_PERIOD));
    regs.SR.write(ALL_STATUS);
    regs.IR.write(BASE_INTERRUPTS);
    regs.CR.write(config | CR::EN::mask);
}

/// Service the General Purpose Timer (GPT) interrupt.
///
/// The built-in handlers call this. With the `custom-interrupt` feature,
/// call it from the interrupt handler of the GPT passed to [`init`].
pub fn on_interrupt() {
    critical_section::with(|cs| {
        if let Some(gpt) = DRIVER.gpt() {
            DRIVER
                .alarms
                .borrow_ref_mut(cs)
                .on_interrupt(&DRIVER.clock, &gpt);
            // Make sure the cleared status has reached the peripheral
            // before returning, or the interrupt can fire again.
            let _ = gpt.0.SR.read();
            cortex_m::asm::dsb();
        }
    });
}

#[cfg(not(feature = "custom-interrupt"))]
mod handlers {
    #[unsafe(no_mangle)]
    extern "C" fn GPT1() {
        super::on_interrupt();
    }

    #[unsafe(no_mangle)]
    extern "C" fn GPT2() {
        super::on_interrupt();
    }

    /// The vector table refers to handlers weakly, which does not pull
    /// them out of a library archive. A strong reference from `init` does.
    #[inline(always)]
    pub(super) fn keep_linked() {
        core::hint::black_box([GPT1 as extern "C" fn(), GPT2 as extern "C" fn()]);
    }
}
