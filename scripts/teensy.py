#!/usr/bin/env python3
"""Flash Teensy 4 example firmware and talk to its USB console (Linux).

  teensy.py run ELF        flash, then show output (used as the cargo runner)
  teensy.py test ELF [SECS]  flash, then wait for a test result
  teensy.py watch [SECS]   follow output and poll the board clock and status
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
PREFIX = b"\x02"
TESTS = {"selftest", "waitmode", "rollover", "stress", "soak"}
QUICK = {"selftest", "waitmode"}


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


class Disconnected(Exception):
    pass


class Console:
    def __init__(self, fd):
        self.fd = fd
        self.buf = b""

    def line(self, timeout=None):
        """Return the next line, or None if `timeout` passes first."""
        end = None if timeout is None else time.monotonic() + timeout
        while b"\n" not in self.buf:
            left = None if end is None else max(0, end - time.monotonic())
            ready, _, _ = select.select([self.fd], [], [], left)
            if not ready:
                return None
            try:
                chunk = os.read(self.fd, 4096)
            except OSError as e:
                raise Disconnected from e
            if not chunk:
                raise Disconnected
            self.buf += chunk
        line, self.buf = self.buf.split(b"\n", 1)
        return line.decode(errors="replace").rstrip("\r")

    def send(self, command):
        os.write(self.fd, PREFIX + command)


def read_lines(fd, timeout=None):
    console = Console(fd)
    end = None if timeout is None else time.monotonic() + timeout
    try:
        while True:
            left = None if end is None else max(0, end - time.monotonic())
            line = console.line(left)
            if line is None:
                return
            yield line
    except Disconnected:
        return


def bootloader():
    if not find_port():
        return False
    fd = open_port()
    os.write(fd, PREFIX + b"b")
    wait_for(lambda: not find_port(), 5)
    os.close(fd)
    return True


def flash(elf, timeout=None):
    objcopy = shutil.which("llvm-objcopy") or shutil.which("rust-objcopy") or shutil.which("arm-none-eabi-objcopy")
    loader = shutil.which("teensy_loader_cli")
    if not objcopy or not loader:
        sys.exit("need llvm-objcopy (or rust-objcopy) and teensy_loader_cli on PATH")
    with tempfile.TemporaryDirectory() as tmp:
        hexfile = os.path.join(tmp, "firmware.hex")
        subprocess.run([objcopy, "-O", "ihex", elf, hexfile], check=True)
        if not bootloader():
            print("Waiting for the bootloader. Press the button on the Teensy.", flush=True)
        try:
            subprocess.run([loader, "--mcu=TEENSY41", "-w", hexfile], check=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            sys.exit("timed out waiting for the bootloader")


def open_console():
    fd = open_port()
    # Opening the port raises DTR, which replays the log. Ask again in case
    # DTR was already high.
    time.sleep(0.2)
    try:
        termios.tcflush(fd, termios.TCIFLUSH)
        os.write(fd, PREFIX + b"r")
    except (termios.error, OSError):
        sys.exit("lost the connection to the board")
    return fd


def monitor(until_done=False):
    fd = open_console()
    if until_done:
        return watch(fd, poll=None)
    for line in read_lines(fd):
        print(line, flush=True)
    return 0


def watch(fd, limit=30, poll=5, fixed_limit=False, max_ppm=200):
    """Follow a test until it reports DONE.

    The firmware announces how long it may take with a `LIMIT` line. With
    `poll` set, also compare the board clock with the host clock every
    `poll` seconds and print the board's status counters.
    """
    console = Console(fd)
    start = time.monotonic()
    end = start + limit
    next_poll = start + (poll or 0)
    next_report = start
    first = last = None
    worst = 0.0
    asked = None
    status = ""

    def ppm():
        host = last[0] - first[0]
        return ((last[1] - first[1]) - host) / host * 1e6 if host > 0 else 0.0

    try:
        while True:
            now = time.monotonic()
            if now >= end:
                print("timed out waiting for results", file=sys.stderr)
                return 1
            if poll and now >= next_poll:
                asked = now
                console.send(b"t")
                next_poll = now + poll
            wake = min(end, next_poll) if poll else end
            line = console.line(max(0, wake - now))
            if line is None:
                continue
            if line.startswith("LIMIT "):
                if not fixed_limit:
                    end = start + float(line.split()[1])
            elif line.startswith("TIME ") and asked is not None:
                sample = ((asked + time.monotonic()) / 2, int(line.split()[1]) / 1e6)
                asked = None
                if last and sample[1] < last[1]:
                    print("FAIL host-clock: board clock went backwards", flush=True)
                    return 1
                first = first or sample
                last = sample
                worst = max(worst, abs((last[1] - first[1]) - (last[0] - first[0])))
                console.send(b"s")
            elif line.startswith("STATUS "):
                status = line[7:]
                if now >= next_report:
                    next_report = now + max(poll, 60)
                    print(f"HOST {last[0] - first[0]:.0f} s, {ppm():+.0f} ppm, status {status}", flush=True)
            else:
                print(line, flush=True)
                if line.startswith("DONE"):
                    ok = line == "DONE 0 failed"
                    if first and last[0] - first[0] >= 60:
                        # Allow for USB latency on top of crystal tolerance.
                        allowed = 0.02 + (last[0] - first[0]) * max_ppm / 1e6
                        good = worst <= allowed
                        ok = ok and good
                        print(f"{'PASS' if good else 'FAIL'} host-clock: {ppm():+.0f} ppm, "
                              f"worst {worst * 1000:.1f} ms off", flush=True)
                    return 0 if ok else 1
    except (Disconnected, OSError):
        print("lost the connection to the board", file=sys.stderr)
        return 1


def sample(fd):
    termios.tcflush(fd, termios.TCIFLUSH)
    before = time.monotonic()
    os.write(fd, PREFIX + b"t")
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
        name = os.path.basename(args[0])
        if name in TESTS:
            return watch(open_console(), poll=None if name in QUICK else 5)
        return monitor()
    if cmd == "test" and args:
        flash(args[0], timeout=60)
        poll = None if os.path.basename(args[0]) in QUICK else 5
        if len(args) > 1:
            return watch(open_console(), limit=float(args[1]), poll=poll, fixed_limit=True)
        return watch(open_console(), poll=poll)
    if cmd == "watch":
        return watch(open_console(), poll=float(args[0]) if args else 5)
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
