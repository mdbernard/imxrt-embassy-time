//! Shared support for the Teensy 4 examples: board setup and a USB serial
//! console.
//!
//! The console runs entirely from the USB interrupt, so it keeps working
//! even if the time driver under test never fires. Output is retained and
//! replayed whenever a host opens the port.
//!
//! Commands, each prefixed with the byte 0x02:
//! - `r`: replay all output
//! - `t`: print the current time in microseconds
//! - `s`: print the status counters set by the running test
//! - `b`: reboot into the bootloader
//!
//! The prefix matters because a freshly opened Linux tty echoes output
//! back to the board until the host turns echo off.

#![no_std]

pub mod harness;

use core::cell::RefCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cortex_m::peripheral::NVIC;
use critical_section::Mutex;
use static_cell::StaticCell;
use teensy4_bsp::board::{self, T41Resources};
use teensy4_bsp::hal::ccm::{clock_gate, perclk_clk};
use teensy4_bsp::hal::{gpt::Gpt, pit::Pit};
use teensy4_bsp::ral::{self, Interrupt, interrupt};
use teensy4_bsp::usbd::{
    BusAdapter, EndpointMemory, EndpointState, Instances, Speed,
    gpt::{Instance::Gpt0, Mode},
};
use usb_device::LangID;
use usb_device::bus::UsbBusAllocator;
use usb_device::device::{
    StringDescriptors, UsbDevice, UsbDeviceBuilder, UsbDeviceState, UsbVidPid,
};
use usbd_serial::SerialPort;

/// pid.codes test VID/PID.
const VID_PID: UsbVidPid = UsbVidPid(0x1209, 0x0001);
pub const PRODUCT: &str = "imxrt-embassy-time";

/// Which General Purpose Timer (GPT) the driver uses in this build.
pub const GPT_NAME: &str = if cfg!(feature = "gpt2") {
    "GPT2"
} else {
    "GPT1"
};

/// Interrupt of the GPT the driver uses.
pub const GPT_IRQ: Interrupt = if cfg!(feature = "gpt2") {
    Interrupt::GPT2
} else {
    Interrupt::GPT1
};

/// Frequency of the clock feeding the GPT and the PIT in this build.
pub const PERCLK_HZ: u32 = if cfg!(feature = "fast-tick") {
    board::IPG_FREQUENCY / 3
} else {
    board::PERCLK_FREQUENCY
};

pub struct Board {
    pub led: board::Led,
    pub pit: Pit,
    /// `embassy-time` reading taken before the driver started.
    pub ticks_before_init: u64,
}

/// A board whose console is up and whose time driver has yet to start.
pub struct Prepared {
    led: board::Led,
    pit: Pit,
    gpt: Gpt,
    pub extras: Option<Extras>,
}

/// Peripherals that only some tests use.
pub struct Extras {
    /// The GPT the driver leaves alone.
    pub spare_gpt: Gpt,
    pub ccm: ral::ccm::CCM,
    pub srtc: teensy4_bsp::hal::snvs::srtc::Disabled,
    pub snvs_lp_core: teensy4_bsp::hal::snvs::LpCore,
}

/// Bring up the board, the USB console, and the time driver.
pub fn setup() -> Board {
    prepare().start()
}

/// Bring up the board and the USB console, leaving the time driver off.
pub fn prepare() -> Prepared {
    let T41Resources {
        mut gpio2,
        pins,
        usb,
        gpt1,
        gpt2,
        pit,
        mut ccm,
        srtc,
        snvs_lp_core,
        ..
    } = board::t41(board::instances());

    if cfg!(feature = "fast-tick") {
        let gates = clock_gate::PERCLK_CLOCK_GATES;
        gates.iter().for_each(|g| g.set(&mut ccm, clock_gate::OFF));
        perclk_clk::set_divider(&mut ccm, 3);
        perclk_clk::set_selection(&mut ccm, perclk_clk::Selection::Ipg);
        gates.iter().for_each(|g| g.set(&mut ccm, clock_gate::ON));
    }

    console_start(usb);

    let (gpt, spare_gpt) = if cfg!(feature = "gpt2") {
        (gpt2, gpt1)
    } else {
        (gpt1, gpt2)
    };
    Prepared {
        led: board::led(&mut gpio2, pins.p13),
        pit,
        gpt,
        extras: Some(Extras {
            spare_gpt,
            ccm,
            srtc,
            snvs_lp_core,
        }),
    }
}

impl Prepared {
    /// Start the time driver.
    pub fn start(self) -> Board {
        #[allow(unused_mut)]
        let Prepared {
            led, pit, mut gpt, ..
        } = self;
        let ticks_before_init = embassy_time::Instant::now().as_ticks();

        if cfg!(feature = "dirty-gpt") {
            use teensy4_bsp::hal::gpt::{ClockSource, Mode, OutputCompareRegister::*};
            // Restart mode with a short period, every interrupt enabled,
            // and flags already raised.
            gpt.set_clock_source(ClockSource::HighFrequencyReferenceClock);
            gpt.set_divider(7);
            gpt.set_mode(Mode::Restart);
            gpt.set_wait_mode_enable(false);
            for ocr in [OCR1, OCR2, OCR3] {
                gpt.set_output_compare_count(ocr, 20);
                gpt.set_output_interrupt_on_compare(ocr, true);
            }
            gpt.set_rollover_interrupt_enable(true);
            gpt.enable();
            let mut spins = 0u32;
            while !gpt.is_elapsed(OCR1) {
                spins += 1;
                assert!(spins < 10_000_000, "stale GPT setup never fired");
            }
        }

        #[cfg(feature = "raw-gpt")]
        {
            let _ = gpt;
            // SAFETY: the only other handle to this GPT is never used again.
            unsafe {
                if cfg!(feature = "gpt2") {
                    imxrt_embassy_time::init(ral::gpt::GPT2::instance(), PERCLK_HZ);
                } else {
                    imxrt_embassy_time::init(ral::gpt::GPT1::instance(), PERCLK_HZ);
                }
            }
        }
        #[cfg(not(feature = "raw-gpt"))]
        imxrt_embassy_time::init(gpt, PERCLK_HZ);

        Board {
            led,
            pit,
            ticks_before_init,
        }
    }
}

/// Registers of the GPT the driver uses, for inspecting its state.
pub fn gpt_regs() -> &'static ral::gpt::RegisterBlock {
    let regs = if cfg!(feature = "gpt2") {
        ral::gpt::GPT2
    } else {
        ral::gpt::GPT1
    };
    // SAFETY: both constants are valid GPT register blocks.
    unsafe { &*regs }
}

static GPT_INTERRUPTS: AtomicU32 = AtomicU32::new(0);

/// Number of GPT interrupts handled so far. Only counted with the
/// `custom-interrupt` feature.
pub fn gpt_interrupts() -> Option<u32> {
    cfg!(feature = "custom-interrupt").then(|| GPT_INTERRUPTS.load(Ordering::Relaxed))
}

#[cfg(feature = "custom-interrupt")]
mod handlers {
    use super::*;

    fn handle() {
        GPT_INTERRUPTS.fetch_add(1, Ordering::Relaxed);
        imxrt_embassy_time::on_interrupt();
    }

    #[cfg(not(feature = "gpt2"))]
    #[cortex_m_rt::interrupt]
    fn GPT1() {
        handle();
    }

    #[cfg(feature = "gpt2")]
    #[cortex_m_rt::interrupt]
    fn GPT2() {
        handle();
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => { $crate::print_line(format_args!($($arg)*)) };
}

const LOG_SIZE: usize = 8192;
const COMMAND_PREFIX: u8 = 0x02;

struct Log {
    buf: [u8; LOG_SIZE],
    len: usize,
    sent: usize,
}

impl Log {
    fn push(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(LOG_SIZE - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
    }
}

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

static LOG: Mutex<RefCell<Log>> = Mutex::new(RefCell::new(Log {
    buf: [0; LOG_SIZE],
    len: 0,
    sent: 0,
}));

pub fn print_line(args: fmt::Arguments) {
    critical_section::with(|cs| {
        let mut log = LOG.borrow_ref_mut(cs);
        let _ = log.write_fmt(args);
        log.push(b"\r\n");
    });
}

/// Milliseconds since the console started, counted by the USB controller.
static UPTIME_MS: AtomicU32 = AtomicU32::new(0);
static DEADLINE_MS: AtomicU32 = AtomicU32::new(0);
static CONSOLE_UP: AtomicBool = AtomicBool::new(false);

/// Report a failure if [`disarm_watchdog`] is not called within `ms`.
pub fn arm_watchdog(ms: u32) {
    DEADLINE_MS.store(UPTIME_MS.load(Ordering::Relaxed) + ms, Ordering::Relaxed);
}

/// Counters reported by the `s` command. Long tests update these to show
/// progress without filling the log.
pub static STATUS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

pub fn disarm_watchdog() {
    DEADLINE_MS.store(0, Ordering::Relaxed);
}

struct Console {
    device: UsbDevice<'static, BusAdapter>,
    serial: SerialPort<'static, BusAdapter>,
    configured: bool,
    dtr: bool,
    streaming: bool,
    prefixed: bool,
}

// SAFETY: the console is only touched inside critical sections, and after
// setup only from the USB interrupt or the panic handler.
unsafe impl Send for Console {}

static CONSOLE: Mutex<RefCell<Option<Console>>> = Mutex::new(RefCell::new(None));

fn console_start(usb: Instances<1>) {
    static MEMORY: EndpointMemory<1024> = EndpointMemory::new();
    static STATE: EndpointState = EndpointState::max_endpoints();
    static BUS: StaticCell<UsbBusAllocator<BusAdapter>> = StaticCell::new();

    let adapter = BusAdapter::with_speed(usb, &MEMORY, &STATE, Speed::LowFull);
    adapter.set_interrupts(true);
    adapter.gpt_mut(Gpt0, |gpt| {
        gpt.stop();
        gpt.clear_elapsed();
        gpt.set_interrupt_enabled(true);
        gpt.set_mode(Mode::Repeat);
        gpt.set_load(1000);
        gpt.reset();
        gpt.run();
    });
    let bus = BUS.init(UsbBusAllocator::new(adapter));
    let serial = SerialPort::new(bus);
    let device = UsbDeviceBuilder::new(bus, VID_PID)
        .strings(&[StringDescriptors::new(LangID::EN_US).product(PRODUCT)])
        .unwrap()
        .device_class(usbd_serial::USB_CLASS_CDC)
        .max_packet_size_0(64)
        .unwrap()
        .build();

    critical_section::with(|cs| {
        CONSOLE.borrow_ref_mut(cs).replace(Console {
            device,
            serial,
            configured: false,
            dtr: false,
            streaming: false,
            prefixed: false,
        });
    });
    CONSOLE_UP.store(true, Ordering::Relaxed);
    // SAFETY: the handler only touches state behind critical sections.
    unsafe { NVIC::unmask(Interrupt::USB_OTG1) };
}

#[cortex_m_rt::interrupt]
fn USB_OTG1() {
    console_poll();
    cortex_m::asm::dsb();
}

fn console_poll() {
    critical_section::with(|cs| {
        if let Ok(mut console) = CONSOLE.borrow(cs).try_borrow_mut()
            && let Some(console) = console.as_mut()
        {
            console.poll();
        }
    });
}

impl Console {
    fn poll(&mut self) {
        let tick = self.device.bus().gpt_mut(Gpt0, |gpt| {
            let elapsed = gpt.is_elapsed();
            if elapsed {
                gpt.clear_elapsed();
            }
            elapsed
        });
        if tick {
            let now = UPTIME_MS.fetch_add(1, Ordering::Relaxed) + 1;
            let deadline = DEADLINE_MS.load(Ordering::Relaxed);
            if deadline != 0 && now >= deadline {
                disarm_watchdog();
                println!("FAIL timeout: a timer never fired");
                println!("DONE 1 failed");
            }
        }

        if self.device.poll(&mut [&mut self.serial]) {
            let configured = self.device.state() == UsbDeviceState::Configured;
            if configured && !self.configured {
                self.device.bus().configure();
            }
            self.configured = configured;
        }
        if !self.configured {
            return;
        }

        let dtr = self.serial.dtr();
        if dtr != self.dtr {
            self.streaming = dtr;
            self.prefixed = false;
            replay();
        }
        self.dtr = dtr;

        let mut input = [0u8; 16];
        if let Ok(n) = self.serial.read(&mut input) {
            for &byte in &input[..n] {
                if !core::mem::replace(&mut self.prefixed, byte == COMMAND_PREFIX) {
                    continue;
                }
                match byte {
                    b'r' => {
                        self.streaming = true;
                        replay();
                    }
                    b'b' => reboot_to_bootloader(),
                    b't' => {
                        let mut line = Line::default();
                        let _ = write!(
                            line,
                            "TIME {}\r\n",
                            embassy_time::Instant::now().as_micros()
                        );
                        let _ = self.serial.write(&line.buf[..line.len]);
                    }
                    b's' => {
                        let mut line = Line::default();
                        let [a, b, c, d] = STATUS.each_ref().map(|v| v.load(Ordering::Relaxed));
                        let _ = write!(line, "STATUS {a} {b} {c} {d}\r\n");
                        let _ = self.serial.write(&line.buf[..line.len]);
                    }
                    _ => {}
                }
            }
        }

        if self.streaming {
            critical_section::with(|cs| {
                let mut log = LOG.borrow_ref_mut(cs);
                if log.sent < log.len
                    && let Ok(n) = self.serial.write(&log.buf[log.sent..log.len])
                {
                    log.sent += n;
                }
            });
        }
        let _ = self.serial.flush();
    }
}

fn replay() {
    critical_section::with(|cs| LOG.borrow_ref_mut(cs).sent = 0);
}

struct Line {
    buf: [u8; 64],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            buf: [0; 64],
            len: 0,
        }
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        self.buf
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Hand control back to the Teensy bootloader.
pub fn reboot_to_bootloader() -> ! {
    cortex_m::interrupt::disable();
    // SAFETY: nothing else runs after this point. Stopping the controller
    // detaches from the host, and `bkpt #251` asks the Teensy's bootloader
    // chip to take over.
    unsafe {
        (*ral::usb::USB1).USBCMD.write(0);
        core::arch::asm!("bkpt #251");
    }
    loop {
        cortex_m::asm::wfi();
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    if !CONSOLE_UP.load(Ordering::Relaxed) {
        reboot_to_bootloader();
    }
    disarm_watchdog();
    println!("FAIL panic: {info}");
    println!("DONE 1 failed");
    // Keep serving USB so the message can be read and the board reflashed.
    loop {
        console_poll();
    }
}
