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
imxrt-embassy-time = "0.1"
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

The driver also needs a [`critical-section`](https://docs.rs/critical-section)
implementation, which `teensy4-bsp` normally provides. Without one, linking
fails with an undefined `_critical_section_1_0_acquire` symbol. On a
single-core chip, `cortex-m` can supply it:

```toml
cortex-m = { version = "0.7", features = ["critical-section-single-core"] }
```

The driver is written for i.MX RT10xx. It also builds for RT11xx, where the
GPT has the same registers, but that combination is untested.

## Configuration

**Tick rate.** Defaults to 1 MHz. Pick another with a `tick-hz-*` feature on
`embassy-time`. The input clock divided by the tick rate must be a whole
number from 1 to 4096. Any other combination panics in `init()`.

`teensy4-bsp` runs that clock at 1 MHz, which allows these rates: 1, 2, 4,
8, 10, 20, 40, and 100 kHz, and 1 MHz. For example, `tick-hz-10_000` works
and `tick-hz-32_768` does not.

Keep the input clock at the same frequency after `init()`. On i.MX RT10xx
the PIT shares this clock, so changing it for the PIT also changes the
speed of `embassy-time`.

**Timer queue.** By default the queue lives inside `embassy-executor` tasks.
For any other executor, enable a `generic-queue-*` feature on `embassy-time`.

| Feature | Default | Effect |
|---|---|---|
| `hal` | on | Accept `imxrt_hal::gpt::Gpt` |
| `custom-interrupt` | off | Don't define the `GPT1` and `GPT2` handlers. Call `imxrt_embassy_time::on_interrupt()` from your own handler. |

Enable `custom-interrupt` if you need the other GPT's interrupt for
something else. `init()` still unmasks the interrupt of the GPT it uses.

## How it works

The GPT counts freely in 32 bits. Interrupts at the halfway point and at
rollover advance a software count of half periods, which extends the
counter to 64 bits. Reading the time takes no lock. Each of these
interrupts must be serviced within half a period (about 35 minutes at
1 MHz) to keep the clock accurate. A second compare channel fires at the
next deadline. Deadlines more than half a period away are re-evaluated at
each half-period interrupt.

## Testing

Host tests run the timekeeping logic against a simulated counter, including
rollover and randomized workloads. Set `PROPTEST_CASES` to run more cases.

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
cargo blinky                        # runs until you press Ctrl-C
```

Press the Teensy's button for the first flash. After that the runner reboots
the board into the bootloader over USB. To compare the board clock against
the host clock for 30 seconds, run this from `examples/teensy4`:

```sh
../../scripts/teensy.py drift 30
```

More tests, from the same directory:

```sh
cargo waitmode                      # keep time in the chip's wait mode, ~10 s
cargo rollover                      # six counter boundaries at 50 MHz, ~4.5 min
cargo stress                        # millions of short deadlines
cargo soak                          # ten hours of randomized load
```

If the board ever fails to wake during `waitmode`, press its button to
recover.

Set `STRESS_COUNT` or `SOAK_SECS` when building to change their length.
`examples/teensy4/Cargo.toml` lists the other build options.

To run everything in sequence and save the logs under `target/suite`, use
this from the repository root. Hardware tests run from shortest to longest.

```sh
scripts/suite.py                    # about 11 hours, mostly the soak
scripts/suite.py --quick            # about 15 minutes
scripts/suite.py hardware           # skip the host tests
scripts/suite.py matrix stress      # only some stages
```

## License

Licensed under either of [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT)
at your option.
