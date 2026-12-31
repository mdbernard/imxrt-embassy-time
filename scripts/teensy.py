#!/usr/bin/env python3
"""Flash Teensy 4 example firmware and talk to its USB console (Linux).

  teensy.py run ELF        flash, then show output (used as the cargo runner)
  teensy.py flash ELF      flash only
  teensy.py monitor        replay and follow console output
  teensy.py drift [SECS]   compare the board clock with the host clock
  teensy.py bootloader     reboot the board into the bootloader
"""

import glob
import os
import select
import shutil
import subprocess
import sys
import tempfile
import termios
import time
import tty

PRODUCT = "imxrt-embassy-time"


def find_port():
    for path in glob.glob("/sys/class/tty/ttyACM*"):
        # .../<usb device>/<interface>/tty/ttyACMn
        product = os.path.join(os.path.realpath(path), "..", "..", "..", "product")
        try:
            with open(product) as f:
                if f.read().strip() == PRODUCT:
                    return "/dev/" + os.path.basename(path)
        except OSError:
            pass
    return None


def wait_for(predicate, timeout):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        result = predicate()
        if result:
            return result
        time.sleep(0.1)
    return None


def open_port(timeout=10):
    port = wait_for(find_port, timeout)
    if not port:
        sys.exit(f"no '{PRODUCT}' serial device found")
    # udev may take a moment to grant access.
    if not wait_for(lambda: os.access(port, os.R_OK | os.W_OK), 3):
        sys.exit(f"no permission to open {port}; install the udev rules from the README")
    fd = os.open(port, os.O_RDWR | os.O_NOCTTY)
    tty.setraw(fd)
    attrs = termios.tcgetattr(fd)
    attrs[2] |= termios.HUPCL | termios.CLOCAL
    termios.tcsetattr(fd, termios.TCSANOW, attrs)
    return fd


def read_lines(fd, timeout=None):
    buf = b""
    end = None if timeout is None else time.monotonic() + timeout
    while True:
        left = None if end is None else max(0, end - time.monotonic())
        ready, _, _ = select.select([fd], [], [], left)
        if not ready:
            return
        try:
            chunk = os.read(fd, 4096)
        except OSError:
            return
        if not chunk:
            return
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            yield line.decode(errors="replace").rstrip("\r")


def bootloader():
    if not find_port():
        return False
    fd = open_port()
    os.write(fd, b"b")
    wait_for(lambda: not find_port(), 5)
    os.close(fd)
    return True


def flash(elf):
    objcopy = shutil.which("llvm-objcopy") or shutil.which("rust-objcopy") or shutil.which("arm-none-eabi-objcopy")
    loader = shutil.which("teensy_loader_cli")
    if not objcopy or not loader:
        sys.exit("need llvm-objcopy (or rust-objcopy) and teensy_loader_cli on PATH")
    with tempfile.TemporaryDirectory() as tmp:
        hexfile = os.path.join(tmp, "firmware.hex")
        subprocess.run([objcopy, "-O", "ihex", elf, hexfile], check=True)
        if not bootloader():
            print("Waiting for the bootloader. Press the button on the Teensy.", flush=True)
        subprocess.run([loader, "--mcu=TEENSY41", "-w", hexfile], check=True)


def monitor(until_done=False):
    fd = open_port()
    # Opening the port raises DTR, which replays the log. Ask again in case
    # DTR was already high.
    time.sleep(0.2)
    termios.tcflush(fd, termios.TCIFLUSH)
    os.write(fd, b"r")
    for line in read_lines(fd, 30 if until_done else None):
        print(line, flush=True)
        if until_done and line.startswith("DONE"):
            return 0 if line == "DONE 0 failed" else 1
    if until_done:
        print("timed out waiting for results", file=sys.stderr)
        return 1
    return 0


def sample(fd):
    termios.tcflush(fd, termios.TCIFLUSH)
    before = time.monotonic()
    os.write(fd, b"t")
    for line in read_lines(fd, 2):
        if line.startswith("TIME "):
            after = time.monotonic()
            return (before + after) / 2, int(line.split()[1]) / 1e6
    sys.exit("no reply to time query")


def drift(seconds):
    fd = open_port()
    time.sleep(0.3)
    h0, b0 = sample(fd)
    time.sleep(seconds)
    h1, b1 = sample(fd)
    host, board = h1 - h0, b1 - b0
    print(f"host {host:.4f} s, board {board:.4f} s, {(board - host) / host * 1e6:+.0f} ppm")


def main(argv):
    cmd, args = (argv[1], argv[2:]) if len(argv) > 1 else ("", [])
    if cmd == "run" and args:
        flash(args[0])
        return monitor(until_done=os.path.basename(args[0]) == "selftest")
    if cmd == "flash" and args:
        flash(args[0])
    elif cmd == "monitor":
        return monitor()
    elif cmd == "drift":
        drift(float(args[0]) if args else 10)
    elif cmd == "bootloader":
        if not bootloader():
            sys.exit(f"no '{PRODUCT}' serial device found")
    else:
        sys.exit(__doc__)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except KeyboardInterrupt:
        pass
