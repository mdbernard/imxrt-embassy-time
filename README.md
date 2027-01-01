# imxrt-async

Async support for NXP i.MX RT microcontrollers, built on
[`imxrt-hal`](https://github.com/imxrt-rs/imxrt-hal) and tested on the
Teensy 4.1.

| Crate | Description |
|---|---|
| [`imxrt-embassy-time`](crates/imxrt-embassy-time) | `embassy-time` driver using a GPT peripheral |

## Layout

```text
crates/            published crates, each versioned separately
examples/teensy4/  examples and hardware-in-the-loop tests for the Teensy 4
scripts/           flashing, console, and test suite tools
```

`examples/teensy4` is its own Cargo workspace because it builds only for
the microcontroller.

## Host testing

```sh
cargo test --workspace
```

## Hardware-in-the-loop testing

You need a Teensy 4.1, `teensy_loader_cli`, `llvm-objcopy`, and Python 3 on
Linux. Install the udev rules once:

```sh
sudo cp scripts/00-teensy.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger
```

Then run a test:

```sh
cd examples/teensy4
cargo selftest
```

Press the Teensy's button for the first flash. After that the runner reboots
the board into the bootloader over USB. Each crate's README lists its tests.
`scripts/suite.py --list` shows the full suite.

## Releasing

Publish each crate on its own and tag the release with the crate name:

```sh
cargo publish -p imxrt-embassy-time
git tag imxrt-embassy-time-v0.1.0
```

## License

Licensed under either of [Apache 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT)
at your option.
