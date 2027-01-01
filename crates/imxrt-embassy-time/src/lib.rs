//! An [`embassy-time`] driver for NXP i.MX RT microcontrollers.
//!
//! The driver runs one of the chip's General Purpose Timers (GPT1 or GPT2)
//! as a free-running counter, extends it to 64 bits, and uses one compare
//! channel to wake tasks.
//!
//! # Usage
//!
//! With `teensy4-bsp`:
//!
//! ```ignore
//! use teensy4_bsp::board;
//!
//! let resources = board::t41(board::instances());
//! imxrt_embassy_time::init(resources.gpt1, board::PERCLK_FREQUENCY);
//! // `embassy_time::Instant` and `Timer` work from here on.
//! ```
//!
//! Without a BSP, enable your chip's `imxrt-ral` feature (and `rt`), turn
//! on the GPT clock gates, and pass an `imxrt_ral::gpt::GPT1` or `GPT2`.
//! You also need to provide a `critical-section` implementation, which
//! `teensy4-bsp` normally does. On a single-core chip, enable the
//! `critical-section-single-core` feature of `cortex-m`.
//!
//! # Tick rate
//!
//! The tick rate is whatever `embassy-time` is configured for. It defaults
//! to 1 MHz. To change it, enable a `tick-hz-*` feature on `embassy-time`
//! in your application. The input clock must be an integer multiple of the
//! tick rate, at most 4096 times faster.
//!
//! `teensy4-bsp` runs the input clock at 1 MHz, which allows these rates:
//! 1, 2, 4, 8, 10, 20, 40, and 100 kHz, and 1 MHz.
//!
//! # Timer queue
//!
//! By default the timer queue lives inside `embassy-executor` tasks. To
//! await timers from any other executor, enable a `generic-queue-*`
//! feature on `embassy-time`.
//!
//! # Interrupts
//!
//! By default this crate defines the `GPT1` and `GPT2` interrupt handlers,
//! so either timer works without configuration. [`init`] unmasks the
//! interrupt of the timer it is given, even with `custom-interrupt`.
//! Interrupts must be globally enabled.
//!
//! The timer raises an interrupt every 2<sup>31</sup> ticks (about 35
//! minutes at 1 MHz) to extend the counter. Each one must be serviced
//! before the next is due to keep the clock accurate.
//!
//! To use the other GPT's interrupt yourself, or to run under a framework
//! that owns the vector table, enable the `custom-interrupt` feature and
//! call [`on_interrupt`] from your handler.
//!
//! # Before `init`
//!
//! `embassy_time::Instant::now()` reads zero until [`init`]
//! runs. Wakeups scheduled earlier are kept and armed by [`init`].
//!
//! # Cargo features
//!
//! - `hal` (default): accept `imxrt_hal::gpt::Gpt`.
//! - `custom-interrupt`: leave the interrupt handlers to the application.
//!
//! [`embassy-time`]: https://docs.rs/embassy-time

#![no_std]
#![warn(missing_docs, clippy::undocumented_unsafe_blocks)]

#[cfg(any(test, all(target_arch = "arm", target_os = "none")))]
mod driver;

#[cfg(all(target_arch = "arm", target_os = "none"))]
mod gpt;

#[cfg(all(target_arch = "arm", target_os = "none"))]
pub use gpt::{Instance, init, on_interrupt};
