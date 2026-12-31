# imxrt-embassy-time

An [`embassy-time`](https://docs.rs/embassy-time) driver for NXP i.MX RT
microcontrollers, built for use with [`teensy4-bsp`](https://github.com/mciantyre/teensy4-rs)
and [`imxrt-hal`](https://github.com/imxrt-rs/imxrt-hal).

It takes one of the chip's General Purpose Timers (GPT1 or GPT2) and
provides the global clock behind `embassy_time::Instant`, `Timer`, and
`Ticker`.

## Usage

```toml
[dependencies]
imxrt-embassy-time = { path = "../imxrt-embassy-time" }
teensy4-bsp = { version = "0.6", features = ["rt"] }
teensy4-panic = "0.3"
cortex-m-rt = "0.7" # needed by #[embassy_executor::main]
embassy-executor = { version = "0.10", features = ["platform-cortex-m", "executor-thread"] }
embassy-time = "0.5"
```

```rust
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use embassy_time::Timer;
use teensy4_bsp::board;
use teensy4_panic as _;

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let mut r = board::t41(board::instances());
    imxrt_embassy_time::init(r.gpt1, board::PERCLK_FREQUENCY);

    let led = board::led(&mut r.gpio2, r.pins.p13);
    loop {
        led.toggle();
        Timer::after_millis(500).await;
    }
}
```

`.cargo/config.toml`:

```toml
[build]
target = "thumbv7em-none-eabihf"

[target.thumbv7em-none-eabihf]
rustflags = ["-C", "link-arg=-Tt4link.x"]
```

### Without `teensy4-bsp`

Enable your chip and `rt` on `imxrt-ral`, turn on the GPT bus and serial
clock gates, and pass `imxrt_ral::gpt::GPT1` or `GPT2` along with the
frequency of its peripheral clock input. Disable default features to drop
the `imxrt-hal` dependency.

The driver is written for i.MX RT10xx. It also builds for RT11xx, where the
GPT has the same registers, but that combination is untested.

## Configuration

**Tick rate.** Defaults to 1 MHz. Pick another with a `tick-hz-*` feature on
`embassy-time`. The input clock divided by the tick rate must be a whole
number from 1 to 4096.

**Timer queue.** By default the queue lives inside `embassy-executor` tasks.
For any other executor, enable a `generic-queue-*` feature on `embassy-time`.

| Feature | Default | Effect |
|---|---|---|
| `hal` | on | Accept `imxrt_hal::gpt::Gpt` |
| `custom-interrupt` | off | Don't define the `GPT1` and `GPT2` handlers. Call `imxrt_embassy_time::on_interrupt()` from your own handler. |

Enable `custom-interrupt` if you need the other GPT's interrupt for
something else.

## How it works

The GPT counts freely in 32 bits. Interrupts at the halfway point and at
rollover advance a software count of half periods, which extends the
counter to 64 bits. Reading the time takes no lock. A second compare
channel fires at the next deadline. Deadlines more than half a period away
(about 35 minutes at 1 MHz) are re-evaluated at each half-period interrupt.

## Testing

Host tests run the timekeeping logic against a simulated counter, including
rollover:

```sh
cargo test
```

On-target tests need a Teensy 4.1, `teensy_loader_cli`, `llvm-objcopy`, and
Python 3 on Linux. Install the udev rules once:

```sh
sudo cp scripts/00-teensy.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger
```

Then:

```sh
cd examples/teensy4
cargo selftest                      # GPT1 at 1 MHz
cargo selftest -F gpt2,slow-tick    # GPT2 at 100 kHz
cargo blinky
```

Press the Teensy's button for the first flash. After that the runner reboots
the board into the bootloader over USB. `scripts/teensy.py drift 30`
compares the board clock against the host clock.

A hardware rollover takes 71 minutes at 1 MHz, so rollover handling is
covered by the host tests only.

## License

Licensed under either of [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT)
at your option.
