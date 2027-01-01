#!/usr/bin/env python3
"""Run the extended test suite and save the output to a log directory.

  suite.py [STAGE ...] [--quick] [--soak-hours H] [--keep-going] [--list]

Stages:
  host      host tests, mutation testing if installed, package check
  matrix    selftest across build configurations, and the wait-mode test
  stress    alarm stress test at 1 kHz, 1 MHz, and 50 MHz
  rollover  rollover test at 50 MHz on GPT1 and GPT2
  soak      long randomized run at 1 MHz
  hardware  every stage except host

With no stage named, all of them run. Host tests come first, then the
hardware tests from shortest to longest. --quick shortens the long tests.
"""

import argparse
import datetime
import json
import os
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXAMPLES = os.path.join(ROOT, "examples", "teensy4")
TEENSY = os.path.join(ROOT, "scripts", "teensy.py")
TARGET = "thumbv7em-none-eabihf"
CRATE = "imxrt-embassy-time"
HARDWARE = ["matrix", "stress", "rollover", "soak"]
STAGES = ["host", *HARDWARE]

# Time to build and flash one test, in seconds.
OVERHEAD = 2

# Stress runs: (features, full count, quick count, microseconds per deadline).
# The full counts match the defaults in stress.rs.
STRESS = [
    ("khz-tick", 10_000, 500, 5000),
    ("", 2_000_000, 50_000, 90),
    ("fast-tick", 2_000_000, 50_000, 20),
]
LTO = {"CARGO_PROFILE_RELEASE_LTO": "fat", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "1"}

# (features, profile)
MATRIX = [
    *[(",".join(f for f in (gpt, tick) if f), "release")
      for gpt in ("", "gpt2") for tick in ("", "slow-tick", "khz-tick")],
    ("fast-tick", "release"),
    ("generic-queue", "release"),
    ("custom-interrupt", "release"),
    ("gpt2,custom-interrupt", "release"),
    ("raw-gpt", "release"),
    ("gpt2,raw-gpt", "release"),
    ("dirty-gpt", "release"),
    ("", "debug"),
    ("", "lto"),
]


def duration(secs):
    if secs < 90:
        return f"{secs:.0f} s"
    if secs < 5400:
        return f"{secs / 60:.0f} min"
    return f"{secs / 3600:.1f} h"


def find_package(meta):
    return next(p for p in meta["packages"] if p["name"] == CRATE)


class Suite:
    def __init__(self, args):
        self.args = args
        self.results = []
        self.plan = []
        stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
        self.dir = os.path.join(ROOT, "target", "suite", stamp)

    def step(self, name, action, estimate=None):
        eta = f" (~{duration(estimate)})" if estimate else ""
        if self.args.list:
            print(f"{name}{eta}")
            return
        print(f"\n=== {name}{eta}", flush=True)
        os.makedirs(self.dir, exist_ok=True)
        safe = "".join(c if c.isalnum() or c in "-_" else "_" for c in name)
        self.log = open(os.path.join(self.dir, f"{len(self.results):02}-{safe}.log"), "w")
        start = time.monotonic()
        try:
            ok = action()
        except Exception as e:  # Keep going to the summary.
            self.say(f"error: {e}")
            ok = False
        finally:
            self.log.close()
        self.results.append((name, ok, time.monotonic() - start))
        if not ok and not self.args.keep_going:
            self.finish()

    def say(self, line):
        print(line, flush=True)
        self.log.write(line + "\n")
        self.log.flush()

    def run(self, cmd, cwd=ROOT, env=None, timeout=None):
        self.say("$ " + " ".join(cmd))
        with subprocess.Popen(cmd, cwd=cwd, env={**os.environ, **(env or {})}, text=True,
                              errors="replace", stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, start_new_session=True) as proc:
            def kill():
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

            expired = threading.Event()

            def expire():
                expired.set()
                kill()

            timer = threading.Timer(timeout, expire) if timeout else None
            if timer:
                timer.start()
            try:
                for line in proc.stdout:
                    self.say(line.rstrip("\n"))
                code = proc.wait()
            except BaseException:
                kill()
                raise
            finally:
                if timer:
                    timer.cancel()
            if expired.is_set():
                self.say(f"gave up after {timeout} s")
                return False
            return code == 0

    def finish(self):
        if self.args.list:
            sys.exit(0)
        print("\n=== Summary")
        for name, ok, took in self.results:
            print(f"{'PASS' if ok else 'FAIL'}  {took:8.0f} s  {name}")
        print(f"Logs in {self.dir}")
        sys.exit(0 if all(ok for _, ok, _ in self.results) else 1)

    # Hardware-in-the-loop tests

    def build(self, binary, features, profile, env):
        cmd = ["cargo", "build", "--bin", binary, "--message-format=json-render-diagnostics"]
        if profile != "debug":
            cmd.append("--release")
        if features:
            cmd += ["-F", features]
        env = {**os.environ, **env, **(LTO if profile == "lto" else {})}
        proc = subprocess.run(cmd, cwd=EXAMPLES, env=env, text=True, capture_output=True)
        if proc.returncode:
            self.say(proc.stderr)
            return None
        for line in proc.stdout.splitlines():
            msg = json.loads(line)
            if msg.get("reason") == "compiler-artifact" and msg.get("executable"):
                return msg["executable"]
        return None

    def target(self, binary, secs, features="", profile="release", env=None, timeout=None):
        name = " ".join(x for x in (binary, features, profile) if x)

        def action():
            elf = self.build(binary, features, profile, env or {})
            if not elf:
                return False
            return self.run([TEENSY, "test", elf] + ([str(timeout)] if timeout else []))

        self.plan.append((secs + OVERHEAD, name, action))

    def run_plan(self):
        self.plan.sort(key=lambda item: item[0])
        for secs, name, action in self.plan:
            self.step(name, action, secs)
        if self.args.list and self.plan:
            print(f"Total hardware time ~{duration(sum(item[0] for item in self.plan))}")

    def matrix(self):
        for features, profile in MATRIX:
            secs = 3 if "khz-tick" in features else 2
            self.target("selftest", secs, features, profile, timeout=30)
        self.target("waitmode", 8, timeout=40)
        self.target("waitmode", 8, "gpt2", timeout=40)

    def rollover(self):
        self.target("rollover", 260, "fast-tick,custom-interrupt")
        if not self.args.quick:
            self.target("rollover", 260, "gpt2,fast-tick,custom-interrupt")

    def stress(self):
        for features, full, quick, cost in STRESS:
            count = quick if self.args.quick else full
            self.target("stress", count * cost / 1e6, features,
                        env={"STRESS_COUNT": str(count)})

    def soak(self):
        secs = 240 if self.args.quick else int(self.args.soak_hours * 3600)
        # A quick soak runs fast enough to cross a full wrap.
        features = "fast-tick" if self.args.quick else ""
        self.target("soak", secs, features, env={"SOAK_SECS": str(secs)})

    # Host tests

    def host(self):
        cases = "512" if self.args.quick else "5000"
        self.step("host tests", lambda: self.run(["cargo", "test", "--workspace"], env={"PROPTEST_CASES": cases}))
        if shutil.which("cargo-mutants") and not self.args.quick:
            self.step("mutation tests", lambda: self.run(
                ["cargo", "mutants", "-p", CRATE, "--no-shuffle", "-f", f"crates/{CRATE}/src/driver.rs"]))
        elif not self.args.quick:
            print("\nskipping mutation tests: cargo install cargo-mutants")
        self.step("package check", self.package)
        self.step("minimum versions", self.minimal)

    def package(self):
        """Build the README example against the packaged crate."""
        if not self.run(["cargo", "package", "-p", CRATE, "--allow-dirty", "--no-verify"]):
            return False
        meta = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version=1"], cwd=ROOT))
        pkg = find_package(meta)
        stem = f"{pkg['name']}-{pkg['version']}"
        with tempfile.TemporaryDirectory() as tmp:
            with tarfile.open(os.path.join(meta["target_directory"], "package", stem + ".crate")) as tar:
                tar.extractall(tmp, filter="data")
            with open(os.path.join(tmp, stem, "README.md")) as f:
                blocks = f.read().split("```")[1::2]
            deps, code, config = (b.split("\n", 1)[1] for b in blocks[:3])
            deps = deps.replace(f'{pkg["name"]} = "', f'{pkg["name"]} = {{ path = "../{stem}" }} # ')
            app = os.path.join(tmp, "app")
            os.makedirs(os.path.join(app, "src"))
            os.makedirs(os.path.join(app, ".cargo"))
            files = {
                "Cargo.toml": '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2024"\n'
                              "[workspace]\n" + deps,
                "src/main.rs": code,
                ".cargo/config.toml": config,
            }
            for path, text in files.items():
                with open(os.path.join(app, path), "w") as f:
                    f.write(text)
            return self.run(["cargo", "build", "--release"], cwd=app)

    def minimal(self):
        """Build against the oldest direct dependencies the manifest allows."""
        with tempfile.TemporaryDirectory() as tmp:
            for item in ("Cargo.toml", "Cargo.lock"):
                shutil.copy(os.path.join(ROOT, item), tmp)
            shutil.copytree(os.path.join(ROOT, "crates"), os.path.join(tmp, "crates"))
            meta = json.loads(subprocess.check_output(
                ["cargo", "metadata", "--no-deps", "--format-version=1"], cwd=tmp))
            for dep in find_package(meta)["dependencies"]:
                if dep["kind"] is not None:
                    continue
                version = dep["req"].lstrip("^")
                version += ".0" * (2 - version.count("."))
                cmd = ["cargo", "update", "-p", dep["name"], "--precise", version]
                if not self.run(cmd, cwd=tmp):  # Another crate may need a newer one.
                    self.say(f"could not pin {dep['name']} to {version}")
            return self.run(["cargo", "check", "-p", CRATE, "--target", TARGET, "-F", "imxrt-ral/imxrt1062"], cwd=tmp)


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("stages", nargs="*", metavar="STAGE")
    parser.add_argument("--quick", action="store_true", help="shorten the long tests")
    parser.add_argument("--soak-hours", type=float, default=10)
    parser.add_argument("--keep-going", action="store_true", help="continue after a failure")
    parser.add_argument("--list", action="store_true", help="show the steps without running them")
    args = parser.parse_args()
    stages = []
    for stage in args.stages or STAGES:
        if stage == "hardware":
            stages += HARDWARE
        elif stage in STAGES:
            stages.append(stage)
        else:
            parser.error(f"unknown stage {stage!r}")
    suite = Suite(args)
    try:
        for stage in STAGES:
            if stage in stages:
                getattr(suite, stage)()
        suite.run_plan()
    except KeyboardInterrupt:
        suite.results.append(("interrupted", False, 0))
    suite.finish()


if __name__ == "__main__":
    main()
