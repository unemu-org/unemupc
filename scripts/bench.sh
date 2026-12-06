#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail
# Do not inherit tracing: private test commands read a product key.
set +x
exec python3 - "$@" <<'PY'
import argparse
import contextlib
import csv
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import statistics
import subprocess
import sys
import tarfile
import tempfile
import tomllib

REPO = "https://github.com/unemu-org/x86jit"


def positive(value):
    if not re.fullmatch(r"[1-9][0-9]*", value):
        raise argparse.ArgumentTypeError("expected a positive integer")
    return int(value)


def choices(value, allowed):
    result = value.split(",")
    if not result or any(item not in allowed for item in result) or len(set(result)) != len(result):
        raise argparse.ArgumentTypeError("expected comma-separated " + ",".join(allowed))
    return result


def arguments(argv):
    parser = argparse.ArgumentParser(prog="bench.sh", description="Compare x86jit pins by host instructions per guest instruction.")
    parser.add_argument("--a", required=True, help="x86jit full SHA, branch or tag")
    parser.add_argument("--b", required=True, help="x86jit full SHA, branch or tag")
    parser.add_argument("--ref", default="HEAD", help="local unemupc ref (default HEAD; clean archived source)")
    parser.add_argument("--workloads", help="open,win95-boot,win95-game (default all available)", default="open,win95-boot,win95-game", type=lambda v: choices(v, ["open", "win95-boot", "win95-game"]))
    parser.add_argument("--engines", help="jit,interpreter (default jit)", default="jit", type=lambda v: choices(v, ["jit", "interpreter"]))
    parser.add_argument("--profile", default="", type=lambda v: list(WORKLOAD_MACHINES) if v == "all" else (choices(v, list(WORKLOAD_MACHINES)) if v else []), help="one extra Linux instructions:u sample pass for selected workloads, or all (default off)")
    parser.add_argument("--profile-a", action="store_true", help="profile A as well as B (default B only)")
    parser.add_argument("--jit-background-tier-up", action="store_true", help="keep background JIT compilation for wall-time studies (default synchronous, compile time included)")
    parser.add_argument("--repeats", default=3, type=positive, help="interleaved pairs (default 3; use >=2 for a noise estimate)")
    parser.add_argument("--stop-after-step", default=6, type=positive, help="last demo step, 1-based (default 6)")
    parser.add_argument("--out", required=True, type=Path, help="new private output directory; contains raw logs, never publish it")
    parser.add_argument("--media", type=Path, default=Path("/bench-media"), help="read-only media root (default /bench-media)")
    parser.add_argument("--offline", action="store_true", help="use cached Cargo dependencies; full SHAs avoid revision lookup")
    parser.epilog = "Requires Python 3.12+, Cargo, git; Linux perf and GNU time, or macOS /usr/bin/time. BENCH_CARGO can name a Cargo wrapper. Summary covers whole processes including all open cases, warmup and harness."
    return parser.parse_args(argv)


def resolve(rev, lookup=None):
    if re.fullmatch(r"[0-9a-fA-F]{40}", rev):
        return rev.lower()
    if rev.startswith("-") or not re.fullmatch(r"[A-Za-z0-9_./-]+", rev):
        raise ValueError("invalid x86jit revision")
    lookup = lookup or (lambda args: subprocess.check_output(args, text=True))
    lines = lookup(["git", "ls-remote", REPO, rev, "refs/heads/" + rev,
                    "refs/tags/" + rev, "refs/tags/" + rev + "^{}"]).splitlines()
    refs = dict(line.split()[::-1] for line in lines if len(line.split()) == 2)
    values = {refs.get(name + "^{}", sha) for name, sha in refs.items()}
    if len(values) != 1 or not re.fullmatch(r"[0-9a-f]{40}", next(iter(values), "")):
        raise ValueError("x86jit revision is missing or ambiguous; use a full SHA")
    return values.pop()


def identity(expected, actual):
    if expected != actual:
        raise ValueError("guest retired identity failed: A/baseline=" + json.dumps(expected) + " B/run=" + json.dumps(actual))


def extract(text, workload, step):
    if workload == "win95-boot":
        found = []
        for name in ["paging", "640x480 graphics", "settled desktop"]:
            matches = re.findall(r"Win95SecondBoot " + re.escape(name) + r": retired=(\d+)", text)
            if len(matches) != 1:
                raise ValueError("missing or duplicate boot milestone: " + name)
            found.append((name, int(matches[0])))
        # The test continues through shutdown; include that work in the denominator.
        endings = re.findall(r"^FINDINGS: [^\n]*; retired=(\d+);", text, re.M)
        if not endings:
            raise ValueError("missing boot final retired count")
        return found + [("end", int(endings[-1]))]
    if workload == "win95-game":
        matches = re.findall(r"FINDINGS step " + str(step) + r" \([^\n]*?\):[^\n]*?retired=(\d+)", text)
        if len(matches) != 1:
            raise ValueError("missing or duplicate demo step retired count")
        # Earlier steps must match too, since the host counter includes them.
        all_steps = re.findall(r"FINDINGS step (\d+) \([^\n]*?\):[^\n]*?retired=(\d+)", text)
        desktop = re.findall(r"Win95Demos desktop settled: retired=(\d+)", text)
        if not desktop or [int(n) for n, _ in all_steps] != list(range(1, step + 1)):
            raise ValueError("incomplete demo retired milestones")
        return [("desktop", int(desktop[-1]))] + [("step " + n, int(v)) for n, v in all_steps]
    matches = re.findall(r"^([^\n]+?) sample=(\d+): retired=(\d+)", text, re.M)
    if matches:
        starts = re.findall(r"^BENCH_START retired=(\d+)$", text, re.M)
        if not starts:
            raise ValueError("missing open startup retired counts")
        if any(not re.fullmatch(r"[a-z0-9][a-z0-9/_ -]*", name) for name, _, _ in matches):
            raise ValueError("unexpected open case label")
        samples = [(name + " sample " + number, int(v)) for name, number, v in matches]
        return [("startup " + str(i + 1), int(v)) for i, v in enumerate(starts)] + samples
    matches = re.findall(r"\bretired=(\d+)", text)
    if not matches:
        raise ValueError("missing open workload retired counts")
    return [("case " + str(i + 1), int(v)) for i, v in enumerate(matches)]


def counters(system, text):
    if system == "Darwin":
        def field(label):
            match = re.search(r"^\s*([0-9.]+)\s+" + label + r"\s*$", text, re.M)
            if not match:
                raise ValueError("counter unavailable: " + label)
            return float(match[1])
        return dict(instructions=field("instructions retired"), cycles=field("cycles elapsed"),
                    wall=float(re.search(r"([0-9.]+) real", text)[1]), rss=field("maximum resident set size") / 1024)
    values = {}
    for row in csv.reader(io.StringIO(text)):
        if len(row) >= 3 and row[2] in ("instructions:u", "cycles:u"):
            if not row[0].strip().isdigit():
                raise ValueError("perf user-space counter unavailable")
            # Reject multiplexing: scaled counters are not an exact instruction total.
            if len(row) > 4 and row[4].strip() and float(row[4]) < 99.9:
                raise ValueError("perf counters multiplexed; rerun with dedicated counters")
            values[row[2].split(":")[0]] = int(row[0])
    match = re.search(r"BENCH_TIME ([0-9.]+) (\d+)", text)
    if set(values) != {"instructions", "cycles"} or not match:
        raise ValueError("missing host counters or resource usage")
    return dict(values, wall=float(match[1]), rss=int(match[2]))


def render(rows, pins, ref, jit_background_tier_up=False):
    output = ["# Speed A/B", "", f"unemupc `{ref}`; A `{pins['A']}`; B `{pins['B']}`.", "",
              "Counters cover the whole process. Guest counts and milestones match every run.", "",
              "| workload | engine | variant | status | guest retired | host instructions mean [min, max] | host/guest | A→B | pair spread | cycles mean | wall s mean | peak RSS KiB max |",
              "|---|---|---|---|---|---|---|---|---|---|---|---|"]
    details = []
    for (workload, engine), variants in rows.items():
        a, b = variants["A"], variants["B"]
        av = [r["instructions"] for r in a]
        bv = [r["instructions"] for r in b]
        mean_a, mean_b = statistics.mean(av), statistics.mean(bv)
        change = (mean_b / mean_a - 1) * 100
        spread = (max(av) - min(av)) / mean_a * 100 if len(av) > 1 else None
        paired = [(y / x - 1) * 100 for x, y in zip(av, bv)]
        pair_spread = max(paired) - min(paired)
        for label, samples in variants.items():
            instructions = [r["instructions"] for r in samples]
            guest = samples[0]["guest"]
            output.append(f"| {workload} | {engine} | {label} | pass | {guest} | {statistics.mean(instructions):.0f} [{min(instructions):.0f}, {max(instructions):.0f}] | {statistics.mean(instructions)/guest:.4f} | {change:+.3f}% | {pair_spread:.3f} pp | {statistics.mean(r['cycles'] for r in samples):.0f} | {statistics.mean(r['wall'] for r in samples):.3f} | {max(r['rss'] for r in samples):.0f} |")
        milestones = ", ".join(f"{name}={value}" for name, value in a[0]["identity"])
        details.append("")
        details.append(f"{workload} / {engine}: {milestones}.")
        if engine == "jit":
            mode = "background" if jit_background_tier_up else "synchronous (compile time included)"
            details.append(f"{workload} / jit / A and B: tier-up {mode}.")
        verdict = "insufficient repeats for A/A spread" if spread is None else (
            "change bigger than 3× the A/A spread" if abs(change) > 3 * spread else "within noise")
        details.append(f"{workload} / {engine}: {verdict}" + (f" (A/A range/mean {spread:.3f}%)." if spread is not None else "."))
    return "\n".join(output + details) + "\n"


class BenchInterrupted(BaseException):
    def __init__(self, number):
        self.number = number


def interrupted(number, frame):
    # A second signal must not interrupt child reaping or private-file removal.
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, signal.SIG_IGN)
    raise BenchInterrupted(number)


@contextlib.contextmanager
def interrupt_signals():
    if signal.getsignal(signal.SIGTERM) is interrupted:
        yield
        return
    previous = {sig: signal.signal(sig, interrupted) for sig in (signal.SIGINT, signal.SIGTERM)}
    try:
        yield
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def quiet(command, log, stderr_log=None, **kwargs):
    def run(output, errors):
        with subprocess.Popen(command, stdout=output, stderr=errors, start_new_session=True, **kwargs) as child:
            try:
                return child.wait()
            except BaseException:
                # perf and the workload share this group; stop both before removing
                # files, including descendants left behind by a failed parent.
                for sig in (signal.SIGTERM, signal.SIGKILL):
                    try:
                        os.killpg(child.pid, sig)
                    except ProcessLookupError:
                        pass
                    if sig == signal.SIGTERM:
                        try:
                            child.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            pass
                child.wait()
                raise
    with log.open("w") as output:
        if stderr_log is None:
            status = run(output, subprocess.STDOUT)
        else:
            with stderr_log.open("w") as errors:
                status = run(output, errors)
    if status:
        raise ValueError("command failed; private log retained (never publish raw logs)")


def verify_cpu_sources(packages, sha):
    expected = f"git+{REPO}?rev={sha}#{sha}"
    cpu = [p for p in packages if p["name"].startswith("x86jit-")]
    if not any(p["name"] == "x86jit-core" for p in cpu):
        raise ValueError("resolved dependencies lack x86jit-core")
    for package in cpu:
        if package.get("source") != expected:
            raise ValueError("CPU source mismatch for " + package["name"] +
                             "; expected exact git pin (path and patch overrides are forbidden)")


def verify_lock(source, sha):
    with (source / "Cargo.lock").open("rb") as lock:
        verify_cpu_sources(tomllib.load(lock).get("package", []), sha)


# Machine files each workload loads; their images must exist before a build.
WORKLOAD_MACHINES = {
    "open": [],
    "win95-boot": ["machines/generic-486-ide.toml"],
    "win95-game": ["machines/generic-486-ide.toml", "machines/generic-486-seabios-vbe.toml"],
}


def copy_fixtures(root, source):
    # git archive omits the ignored, locally built fixtures under vendor/.
    listed = subprocess.check_output(["git", "ls-files", "-z", "--others", "--ignored",
                                      "--exclude-standard", "--", "vendor/"], cwd=root, text=True)
    for name in filter(None, listed.split("\0")):
        relative = Path(name)
        # The user-ROM folder is private media that no benchmark machine reads.
        if relative.parts[:2] == ("vendor", "user-roms"):
            continue
        if (root / relative).is_file():
            (source / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(root / relative, source / relative)


def machine_images(machine):
    images, seen = [], set()
    while machine is not None and machine not in seen:
        seen.add(machine)
        with machine.open("rb") as file:
            data = tomllib.load(file)
        def walk(value):
            if isinstance(value, dict):
                for key, item in value.items():
                    if key == "image" and isinstance(item, str):
                        images.append((machine.parent / item).resolve())
                    else:
                        walk(item)
            elif isinstance(value, list):
                for item in value:
                    walk(item)
        walk(data)
        machine = (machine.parent / data["extends"]).resolve() if "extends" in data else None
    return images


def check_fixtures(source, workloads):
    for workload in workloads:
        for machine in WORKLOAD_MACHINES[workload]:
            for image in machine_images((source / machine).resolve()):
                if not image.is_file():
                    raise ValueError(f"{workload}: missing fixture {image.relative_to(source)}; build it in this checkout first")


def verify_codegen_units(text):
    # Cargo's status colors can insert resets between Running and its command.
    text = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", text)
    # A sibling crate's flags cannot prove how the CPU core was compiled.
    commands = [line for line in text.splitlines()
                if "Running `" in line and re.search(r"--crate-name\s+x86jit_core\s", line)]
    return bool(commands) and all(
        re.findall(r"(?:^|\s)(?:-C\s*|--codegen(?:=|\s+))codegen-units=(\d+)(?=\s|`|$)", line)[-1:] == ["1"]
        for line in commands)


def verify_core_features(text):
    artifacts = []
    for line in text.splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "x86jit_core":
            artifacts.append(msg)
    # Fresh artifacts still describe the features of the linked core. Require
    # evidence from every build so a different feature set cannot slip through.
    return bool(artifacts) and all(
        isinstance(msg.get("features"), list) and "test-hooks" not in msg["features"]
        for msg in artifacts)


def build(source, target, sha, args, label):
    manifest = source / "Cargo.toml"
    old = re.search(r'x86jit-core\s*=.*?rev\s*=\s*"([0-9a-f]{40})"', manifest.read_text())[1]
    if old != sha:
        for file in [manifest, *source.glob("crates/**/*")]:
            if file.is_file():
                data = file.read_bytes()
                if old.encode() in data:
                    file.write_bytes(data.replace(old.encode(), sha.encode()))
    if "win95-game" in args.workloads and b"UNEMUPC_BENCH_STOP_AFTER_STEP" not in (source / "crates/machine-file/tests/support/windows_demos.rs").read_bytes():
        raise ValueError("selected unemupc ref lacks the opt-in demo stop hook")
    example = source / "crates/pc-harness/examples/cpu_speed_ceiling.rs"
    if not all(hook in example.read_text() for hook in ["UNEMUPC_PROBE_ENGINE", "BENCH_START"]):
        raise ValueError("selected unemupc ref lacks the open probe engine/startup hooks")
    if "jit" in args.engines and not args.jit_background_tier_up:
        backend = source / "crates/cpu/src/x86jit_backend.rs"
        if not backend.is_file() or "UNEMUPC_JIT_SYNC_TIER_UP" not in backend.read_text():
            raise ValueError("selected unemupc ref lacks the synchronous JIT tier-up hook; use --jit-background-tier-up or a newer ref")
    cargo = shlex.split(os.environ.get("BENCH_CARGO", "cargo"))
    if args.offline:
        cargo += ["--offline"]
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), TMPDIR=str(args.out / "scratch"))
    compile_logs = []
    def run(params, name):
        log = args.out / (label + "-" + name + ".log")
        if params[0] in ("build", "test"):
            params = [*params, "--color=never"]
        quiet(cargo + params, log, cwd=source, env=env)
        text = log.read_text()
        if params[0] in ("build", "test"):
            compile_logs.append(text)
            verified = verify_core_features(text)
            print(f"{label}: {name}: x86jit-core without test-hooks: {'yes' if verified else 'no'}", file=sys.stderr, flush=True)
            if not verified:
                raise ValueError(f"{name}: x86jit-core artifacts did not prove test-hooks is disabled; build the measured targets without jit-counters")
        artifacts = []
        for line in text.splitlines():
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("reason") == "compiler-artifact" and msg.get("executable"):
                artifacts.append((msg["target"]["name"], msg["executable"]))
        return dict(artifacts)
    if old != sha:
        run(["update", "-p", "x86jit-core"], "update")
    # Check the lock even for an unchanged pin, then check Cargo's effective
    # resolution so a Cargo-home patch cannot masquerade as the requested CPU.
    verify_lock(source, sha)
    metadata = args.out / (label + "-metadata.log")
    # Wrapper diagnostics and Cargo warnings must not corrupt metadata JSON.
    quiet(cargo + ["metadata", "--format-version", "1", "--locked"], metadata,
          stderr_log=args.out / (label + "-metadata-stderr.log"), cwd=source, env=env)
    verify_cpu_sources(json.loads(metadata.read_text())["packages"], sha)
    bins = run(["test", "--verbose", "--locked", "--release", "-p", "machine-file", "--test", "user_media_win95", "--no-run", "--message-format=json"], "media-build")
    bins.update(run(["build", "--verbose", "--locked", "--release", "-p", "pc-harness", "--example", "cpu_speed_ceiling", "--message-format=json"], "open-build"))
    if (source / "crates/pc-harness/examples/served_vga_stores.rs").exists():
        bins.update(run(["build", "--verbose", "--locked", "--release", "-p", "pc-harness", "--example", "served_vga_stores", "--message-format=json"], "vga-build"))
    if "win95-boot" in args.workloads:
        bins.update(run(["build", "--verbose", "--locked", "--release", "-p", "unemupc", "--message-format=json"], "cli-build"))
    verified = verify_codegen_units("\n".join(compile_logs))
    print(f"{label}: x86jit-core codegen-units=1: {'yes' if verified else 'no'}", file=sys.stderr, flush=True)
    if not verified:
        raise ValueError("x86jit-core compile did not prove -C codegen-units=1; check the workspace release profile override and use a fresh target directory")
    return bins


DSO_CATEGORIES = ("main binary", "libc", "loader", "vdso", "compiled guest code", "other")


def profile_symbols(text, engine, binary=""):
    counts = {}
    categories = {name: [0, 0] for name in DSO_CATEGORIES}
    total = compiled = anonymous = mapped = injected = 0
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        match = re.fullmatch(r"\s*([0-9a-fA-F]+)\s+(.+?)\s+\((.*)\)\s*", line)
        if not match:
            raise ValueError("unsupported sample format")
        _, symbol, dso = match.groups()
        total += 1
        basename = Path(dso.removesuffix(" (deleted)")).name
        unnamed = engine == "jit" and (dso in ("[unknown]", "//anon", "[JIT]") or dso.startswith("[anon"))
        memfd = engine == "jit" and basename == "memfd:x86jit-code"
        named = bool(re.match(r"(?:real|bigreal|v86|pm16|pm32) r[0-3] ", symbol)
                     or re.fullmatch(r"jitted?-.*\.so", basename))
        anonymous += int(unnamed)
        mapped += int(memfd)
        injected += int(named)
        unresolved = False
        if named or memfd or unnamed:
            symbol = category = "compiled guest code"
            compiled += 1
        else:
            if basename == Path(binary).name and binary:
                category = "main binary"
            elif re.fullmatch(r"libc(?:-[0-9.]+)?\.so(?:\.[0-9]+)*", basename):
                category = "libc"
            elif re.fullmatch(r"(?:ld-linux[^/]*\.so(?:\.[0-9]+)*|ld-[0-9.]+\.so|ld-musl[^/]*\.so(?:\.[0-9]+)*)", basename):
                category = "loader"
            elif basename in ("[vdso]", "linux-vdso.so.1"):
                category = "vdso"
            else:
                category = "other"
            # Rust closures and const generics contain braces, hashes and semicolons.
            # Paths and numeric addresses still never leave the reducer.
            if (symbol == "[unknown]" or not re.fullmatch(r"[A-Za-z_~][A-Za-z0-9_$.:<>~*+,\[\](){};# &!?=@%'-]*", symbol)
                    or re.search(r"0x[0-9a-fA-F]+|(?<![A-Za-z0-9_])[0-9a-fA-F]{8,}(?![A-Za-z0-9_])", symbol)):
                symbol = "unresolved host code"
                unresolved = True
        categories[category][0] += 1
        categories[category][1] += int(unresolved)
        counts[symbol] = counts.get(symbol, 0) + 1
    if not total:
        raise ValueError("no samples")
    return counts, total, compiled, anonymous, mapped, injected, categories


def profile_pass(args, media, bins, sources, name, workload, engine, label, instructions, system):
    heading = f"profile {name} / {engine} / {label}"
    if system != "Linux":
        return heading + ": skipped (Linux perf record required).\n"
    # No profiler diagnostics reach public logs, including errors and guest output.
    # Keep inject's generated ELF files and build-id cache in the same disposable tree.
    with interrupt_signals(), tempfile.TemporaryDirectory(prefix="profile-", dir=args.out / "scratch") as temporary:
        run_dir = Path(temporary).resolve()
        try:
            command, env = prepare_run(args, media, bins, sources, name, workload, engine, label, run_dir, run_dir / "prepare")
            env["PERF_BUILDID_DIR"] = str(run_dir / "buildid")
            if engine == "jit":
                dumps = run_dir / "jitdump"
                dumps.mkdir()
                env["UNEMUPC_JITDUMP_DIR"] = str(dumps)
            data, injected = run_dir / "perf.data", run_dir / "injected.data"
            period = max(1, round(instructions / 10000))
            quiet(["perf", "record", "--buildid-all", "--no-buildid-cache", "-e", "instructions:u", "-c", str(period),
                   "-o", str(data), "--", *command], run_dir / "record.log", cwd=sources[label], env=env)
            fallback = False
            if engine == "jit":
                try:
                    quiet(["perf", "inject", "--jit", "-i", str(data), "-o", str(injected)],
                          run_dir / "inject.log", cwd=run_dir, env=env)
                    data = injected
                except (ValueError, OSError, subprocess.SubprocessError):
                    fallback = True
            report = run_dir / "samples.log"
            quiet(["perf", "script", "-i", str(data), "-F", "ip,sym,dso"], report, stderr_log=run_dir / "script-errors.log", cwd=run_dir, env=env)
            binary = bins[label]["user_media_win95"] if workload != "open" else command[0]
            counts, total, compiled, anonymous, mapped, named, categories = profile_symbols(report.read_text(errors="replace"), engine, binary)
            output = [heading + f": total samples {total}; compiled-code share {100 * compiled / total:.2f}%."]
            if fallback:
                output.append(heading + ": note: JIT injection unavailable; compiled-code mapping fallback used.")
            elif engine == "jit" and not named:
                output.append(heading + ": note: JIT injection produced no named samples; compiled-code mapping fallback used.")
            if anonymous:
                output.append(heading + ": note: anonymous executable samples grouped as compiled guest code (estimated).")
            output.append(heading + ": DSO shares (unresolved shares of all samples in parentheses): "
                          + "; ".join(f"{category} {100 * count / total:.2f}% ({100 * unresolved / total:.2f}%)"
                                      for category, (count, unresolved) in categories.items()) + ".")
            for symbol, count in sorted(counts.items(), key=lambda item: (-item[1], item[0]))[:25]:
                output.append(f"{100 * count / total:6.2f}%  {symbol}")
            return "\n".join(output) + "\n"
        except (ValueError, OSError, subprocess.SubprocessError):
            return heading + ": skipped (perf record/report or workload unavailable; private data removed).\n"


def prepare_run(args, media, bins, sources, name, workload, engine, label, run_dir, prefix):
    env = dict(os.environ, LC_ALL="C", UNEMUPC_PROBE_ENGINE=engine, TMPDIR=str(run_dir))
    # Keep inherited private-probe options from changing the workload.
    for key in list(env):
        if key.startswith("UNEMUPC_USER_") or key.startswith("UNEMUPC_BENCH_") or key.startswith("UNEMUPC_PRIVATE_") or key == "UNEMUPC_JITDUMP_DIR":
            env.pop(key)
    env.pop("UNEMUPC_JIT_SYNC_TIER_UP", None)
    if engine == "jit" and not args.jit_background_tier_up:
        env["UNEMUPC_JIT_SYNC_TIER_UP"] = "1"
    if workload == "open":
        command = [bins[label][name]]
        # This probe takes its engine as an argument, not from the environment.
        if name == "served_vga_stores":
            command.append(engine)
    else:
        env.update(UNEMUPC_USER_WIN95_DIR=str(media / "win95/osr2-cd/windows95b.iso"),
                   UNEMUPC_USER_DOS_FLOPPY=str(media / "win95/osr2-floppy/Boot.img"))
        # Retained boot stages only check that this variable is set;
        # they accept the ISO path without rebuilding setup media.
        if workload == "win95-boot":
            copy = run_dir / "stage3"
            shutil.copytree(media / "win95-stage4", copy)
            quiet([bins[label]["unemupc"], "media", "rollback", "--base", str(copy / "data.img"),
                   "--journal", str(copy / "ide.journal"), "--to", "2", "--backup", str(run_dir / "rollback.backup")],
                  prefix.with_suffix(".prepare.log"), cwd=sources[label], env=env)
            env["UNEMUPC_USER_WIN95_STAGE3_DIR"] = str(copy)
            test = "user_media_win95_stage4"
        else:
            # The demos disk builder rejects a symlinked source directory.
            env.update(UNEMUPC_USER_WIN95_STAGE4_DIR=str((media / "win95-stage4").resolve()),
                       UNEMUPC_USER_WIN95_STAGE5_DIR=str((media / "win95-stage5").resolve()),
                       UNEMUPC_USER_VMDISP9X_DIR=str((media / "vmdisp9x/2d").resolve()),
                       UNEMUPC_USER_WIN95_DEMOS_DIR=str((media / "win95-demos/src").resolve()),
                       UNEMUPC_BENCH_STOP_AFTER_STEP=str(args.stop_after_step))
            test = "user_media_win95_stage6_demos"
        command = ["bash", "-c", 'set +x; UNEMUPC_USER_WIN95_KEY="$(cat "$1/win95/key.txt")" "$2" "$3" --exact --ignored --nocapture --test-threads 1',
                   "bench", str(media), bins[label]["user_media_win95"], test]
    return command, env


def main(argv):
    args = arguments(argv)
    os.umask(0o077)
    args.out = args.out.resolve()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    root = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
    ref = subprocess.check_output(["git", "rev-parse", "--verify", args.ref + "^{commit}"], cwd=root, text=True).strip()
    pins = {"A": resolve(args.a), "B": resolve(args.b)}
    system = os.uname().sysname
    if system not in ("Darwin", "Linux"):
        raise ValueError("supported counter hosts: Linux and macOS")
    if system == "Linux":
        quiet(["perf", "stat", "-e", "instructions:u,cycles:u", "true"], args.out / "counter-check.log")
    else:
        probe = args.out / "counter-check.log"
        quiet(["/usr/bin/time", "-l", "-o", str(probe), "true"], args.out / "counter-command.log")
        counters(system, probe.read_text())
    media = args.media.resolve()
    common = [media / "win95/key.txt", media / "win95/osr2-floppy/Boot.img", media / "win95/osr2-cd/windows95b.iso"]
    for workload, extra in [("win95-boot", ["win95-stage4/data.img", "win95-stage4/ide.journal"]),
                            ("win95-game", ["win95-stage4/data.img", "win95-stage4/ide.journal", "win95-stage5/data.img", "win95-stage5/ide.journal", "vmdisp9x/2d", "win95-demos/src"])]:
        if workload in args.workloads and not all(p.exists() for p in common + [media / p for p in extra]):
            print("skip " + workload + ": required local media inputs are absent", flush=True)
            args.workloads.remove(workload)
    if not args.workloads:
        raise ValueError("no workloads available")
    scratch = args.out / "scratch"
    scratch.mkdir()
    try:
        # Cargo discovers config in the working directory's ancestors. Keep
        # archives outside this checkout even when --out is inside it.
        with tempfile.TemporaryDirectory(prefix="unemupc-bench-") as temporary:
            source_root = Path(temporary).resolve()
            if source_root.is_relative_to(root):
                raise ValueError("source temporary directory must be outside the worktree")
            bins, sources = {}, {}
            for label, sha in pins.items():
                source = source_root / label
                source.mkdir()
                archive = args.out / (label + ".tar")
                with archive.open("wb") as output:
                    subprocess.run(["git", "archive", ref], cwd=root, stdout=output, check=True)
                with tarfile.open(archive) as tar:
                    tar.extractall(source, filter="data")
                archive.unlink()
                copy_fixtures(root, source)
                check_fixtures(source, args.workloads)
                sources[label] = source
                bins[label] = build(source, args.out / (label + "-target"), sha, args, label)
            workloads = []
            if "open" in args.workloads:
                workloads.append(("cpu_speed_ceiling", "open"))
                if all("served_vga_stores" in b for b in bins.values()):
                    workloads.append(("served_vga_stores", "open"))
            workloads += [(name, name) for name in args.workloads if name != "open"]
            rows = {}
            for name, workload in workloads:
                for engine in args.engines:
                    variants = {"A": [], "B": []}
                    baseline = None
                    for pair in range(args.repeats):
                        for label in (["A", "B"] if pair % 2 == 0 else ["B", "A"]):
                            prefix = args.out / f"{name}-{engine}-{pair}-{label}"
                            run_dir = scratch / prefix.name
                            run_dir.mkdir()
                            command, env = prepare_run(args, media, bins, sources, name, workload, engine, label, run_dir, prefix)
                            raw, counter = prefix.with_suffix(".raw.log"), prefix.with_suffix(".counter.log")
                            if system == "Darwin":
                                measured = ["/usr/bin/time", "-l", "-o", str(counter), *command]
                            else:
                                measured = ["/usr/bin/time", "-f", "BENCH_TIME %e %M", "-o", str(counter),
                                            "perf", "stat", "-x,", "-e", "instructions:u,cycles:u", "-o", str(prefix) + ".perf.log", "--", *command]
                            try:
                                quiet(measured, raw, cwd=sources[label], env=env)
                            except ValueError:
                                failure = ("| workload | engine | variant | status |\n"
                                           "|---|---|---|---|\n"
                                           f"| {name} | {engine} | {label} | fail |\n")
                                (args.out / "summary.md").write_text(failure)
                                print(failure, end="", flush=True)
                                raise
                            text = raw.read_text(errors="replace")
                            if workload != "open" and not re.search(r"test result: ok\. 1 passed; 0 failed", text):
                                raise ValueError("user-media test did not pass")
                            counts = extract(text, workload, args.stop_after_step)
                            if baseline is None:
                                baseline = counts
                            else:
                                identity(baseline, counts)
                            data = counter.read_text()
                            if system == "Linux":
                                data += Path(str(prefix) + ".perf.log").read_text()
                            sample = counters(system, data)
                            # The demo denominator is the requested step's FINDINGS
                            # delta; host counts still include boot and earlier steps.
                            guest = sum(value for _, value in counts) if workload == "open" else counts[-1][1]
                            sample.update(guest=guest, identity=counts)
                            variants[label].append(sample)
                            shutil.rmtree(run_dir)
                    rows[name, engine] = variants
            summary = render(rows, pins, ref, args.jit_background_tier_up)
            for name, workload in workloads:
                if workload in args.profile:
                    for engine in args.engines:
                        for label in (["A", "B"] if args.profile_a else ["B"]):
                            instructions = statistics.mean(r["instructions"] for r in rows[name, engine][label])
                            summary += profile_pass(args, media, bins, sources, name, workload, engine, label, instructions, system)
            (args.out / "summary.md").write_text(summary)
            print(summary, end="")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def selftest():
    import unittest
    class Pure(unittest.TestCase):
        def test_arguments(self):
            args = arguments(["--a", "main", "--b", "main", "--out", "result"])
            self.assertEqual(args.repeats, 3)
            self.assertEqual(args.engines, ["jit"])
            for invalid in ["0", "-1", "x"]:
                with self.assertRaises(argparse.ArgumentTypeError):
                    positive(invalid)
            with self.assertRaises(argparse.ArgumentTypeError):
                choices("open,private", ["open"])
        def test_revision(self):
            sha = "a" * 40
            self.assertEqual(resolve(sha, lambda _: self.fail("network used")), sha)
            self.assertEqual(resolve("main", lambda _: sha + "\trefs/heads/main\n"), sha)
            self.assertEqual(resolve("v1", lambda _: "b" * 40 + "\trefs/tags/v1\n" + sha + "\trefs/tags/v1^{}\n"), sha)
            with self.assertRaises(ValueError):
                resolve("missing", lambda _: "")
            with self.assertRaises(ValueError):
                resolve("shared", lambda _: sha + "\trefs/heads/shared\n" + "b" * 40 + "\trefs/tags/shared\n")
        def test_lock_sources(self):
            sha = "a" * 40
            expected = f"git+{REPO}?rev={sha}#{sha}"
            with tempfile.TemporaryDirectory() as temporary:
                source = Path(temporary)
                def write(source_value):
                    # A valid core entry must not hide an overridden sibling.
                    lock = f'[[package]]\nname = "x86jit-core"\nsource = "{expected}"\n'
                    lock += '[[package]]\nname = "x86jit-cranelift"\n'
                    if source_value is not None:
                        lock += f'source = "{source_value}"\n'
                    (source / "Cargo.lock").write_text(lock)
                write(expected)
                verify_lock(source, sha)
                for invalid in [expected.replace("rev=" + sha, "rev=" + "b" * 40),
                                expected.replace("#" + sha, "#" + "b" * 40),
                                None, "path+file:///example", expected + "0"]:
                    with self.subTest(source=invalid):
                        write(invalid)
                        with self.assertRaisesRegex(ValueError, "x86jit-cranelift"):
                            verify_lock(source, sha)
                with self.assertRaisesRegex(ValueError, "lack x86jit-core"):
                    verify_cpu_sources([], sha)

        def test_build_rejects_overrides_before_compiling(self):
            from unittest.mock import patch
            with tempfile.TemporaryDirectory() as temporary:
                source = Path(temporary)
                sha = "a" * 40
                expected = f"git+{REPO}?rev={sha}#{sha}"
                (source / "Cargo.toml").write_text(f'x86jit-core = {{ rev = "{sha}" }}')
                example = source / "crates/pc-harness/examples/cpu_speed_ceiling.rs"
                example.parent.mkdir(parents=True)
                example.write_text("UNEMUPC_PROBE_ENGINE BENCH_START")
                backend = source / "crates/cpu/src/x86jit_backend.rs"
                backend.parent.mkdir(parents=True)
                backend.write_text("UNEMUPC_JIT_SYNC_TIER_UP")
                args = arguments(["--a", sha, "--b", sha, "--out", temporary, "--workloads", "open", "--offline"])
                for lock_source, metadata_source in [(None, expected),
                                                     (expected.replace(sha, "b" * 40), expected),
                                                     (expected, None)]:
                    with self.subTest(lock=lock_source, metadata=metadata_source):
                        lock = '[[package]]\nname = "x86jit-core"\n'
                        if lock_source:
                            lock += f'source = "{lock_source}"\n'
                        (source / "Cargo.lock").write_text(lock)
                        commands = []
                        def fake_quiet(command, log, **kwargs):
                            commands.append(command)
                            self.assertIn("metadata", command)
                            self.assertIn("--locked", command)
                            log.write_text(json.dumps({"packages": [{"name": "x86jit-core", "source": metadata_source}]}))
                        with patch("__main__.quiet", side_effect=fake_quiet), patch.dict(os.environ, {"BENCH_CARGO": "cargo"}):
                            with self.assertRaisesRegex(ValueError, "CPU source mismatch"):
                                build(source, source / "target", sha, args, "A")
                        self.assertEqual(len(commands), int(lock_source == expected))

        def test_repin_rejects_stale_update(self):
            from unittest.mock import patch
            with tempfile.TemporaryDirectory() as temporary:
                source = Path(temporary)
                old, sha = "a" * 40, "b" * 40
                (source / "Cargo.toml").write_text(f'x86jit-core = {{ rev = "{old}" }}')
                (source / "Cargo.lock").write_text(
                    f'[[package]]\nname = "x86jit-core"\nsource = "git+{REPO}?rev={old}#{old}"\n')
                example = source / "crates/pc-harness/examples/cpu_speed_ceiling.rs"
                example.parent.mkdir(parents=True)
                example.write_text("UNEMUPC_PROBE_ENGINE BENCH_START")
                backend = source / "crates/cpu/src/x86jit_backend.rs"
                backend.parent.mkdir(parents=True)
                backend.write_text("UNEMUPC_JIT_SYNC_TIER_UP")
                args = arguments(["--a", sha, "--b", sha, "--out", temporary, "--workloads", "open", "--offline"])
                def stale_update(command, log, **kwargs):
                    self.assertIn("update", command)
                    log.write_text("")
                with patch("__main__.quiet", side_effect=stale_update) as run, patch.dict(os.environ, {"BENCH_CARGO": "cargo"}):
                    with self.assertRaisesRegex(ValueError, "CPU source mismatch"):
                        build(source, source / "target", sha, args, "B")
                self.assertEqual(run.call_count, 1)
                self.assertIn(sha, (source / "Cargo.toml").read_text())

        def test_metadata_keeps_stderr_separate(self):
            with tempfile.TemporaryDirectory() as temporary:
                log, errors = Path(temporary) / "metadata.log", Path(temporary) / "errors.log"
                quiet([sys.executable, "-c", "import json,sys; print(json.dumps(dict(packages=[]))); print('wrapper diagnostic', file=sys.stderr)"],
                      log, stderr_log=errors)
                self.assertEqual(json.loads(log.read_text()), {"packages": []})
                self.assertEqual(errors.read_text(), "wrapper diagnostic\n")

        def test_fixture_check(self):
            with tempfile.TemporaryDirectory() as temporary:
                source = Path(temporary).resolve()
                (source / "machines").mkdir()
                (source / "machines/generic-486-ide.toml").write_text('extends = "base.toml"\n')
                (source / "machines/base.toml").write_text('[[card]]\n[[card.drives]]\nimage = "../vendor/disk.img"\n')
                with self.assertRaisesRegex(ValueError, "win95-boot: missing fixture vendor/disk.img"):
                    check_fixtures(source, ["open", "win95-boot"])
                (source / "vendor").mkdir()
                (source / "vendor/disk.img").write_bytes(b"")
                check_fixtures(source, ["open", "win95-boot"])
        def test_identity(self):
            identity([("paging", 1)], [("paging", 1)])
            with self.assertRaisesRegex(ValueError, "A/baseline=.*B/run="):
                identity([("paging", 1)], [("paging", 2)])
        def test_privacy_and_counts(self):
            text = "Win95SecondBoot paging: retired=1; secret\nWin95SecondBoot 640x480 graphics: retired=2\nWin95SecondBoot settled desktop: retired=3\nFINDINGS: halt; mode=real; retired=4; wall=0\nFINDINGS private bytes"
            self.assertEqual(extract(text, "win95-boot", 6), [("paging", 1), ("640x480 graphics", 2), ("settled desktop", 3), ("end", 4)])
            with self.assertRaises(ValueError):
                extract("FINDINGS private bytes", "win95-boot", 6)
        def test_demo_and_open_extraction(self):
            demo = "Win95Demos desktop settled: retired=100; private\n"
            demo += "FINDINGS step 1 (welcome): frame=private; retired=20; virtual=20\n"
            demo += "FINDINGS step 2 (run): frame=private; retired=30; virtual=30\n"
            self.assertEqual(extract(demo, "win95-game", 2), [("desktop", 100), ("step 1", 20), ("step 2", 30)])
            with self.assertRaises(ValueError):
                extract(demo, "win95-game", 3)
            probe = "BENCH_START retired=100\ngeneric-486-isa real16 sample=1: retired=1000 seconds=1\n"
            self.assertEqual(extract(probe, "open", 6), [("startup 1", 100), ("generic-486-isa real16 sample 1", 1000)])
        def test_spread_verdict(self):
            def sample(instructions):
                return dict(instructions=instructions, guest=10, cycles=200, wall=1, rss=42, identity=[("end", 10)])
            def table(a, b):
                return render({("open", "jit"): {"A": list(map(sample, a)), "B": list(map(sample, b))}}, {"A": "a" * 40, "B": "b" * 40}, "c" * 40)
            self.assertIn("change bigger than 3×", table([100, 100], [90, 90]))
            self.assertIn("within noise", table([99, 101], [100, 102]))
            self.assertIn("insufficient repeats", table([100], [100]))
        def test_offline_orchestration(self):
            import contextlib
            import tempfile
            from unittest.mock import patch
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve() / "fixture"
                root.mkdir()
                sha = "a" * 40
                (root / "Cargo.toml").write_text('x86jit-core = { rev = "' + sha + '" }')
                packages = [{"name": name, "source": f"git+{REPO}?rev={sha}#{sha}"}
                            for name in ["x86jit-core", "x86jit-cranelift", "x86jit-ir"]]
                (root / "Cargo.lock").write_text("".join(
                    f'[[package]]\nname = "{p["name"]}"\nsource = "{p["source"]}"\n' for p in packages))
                example = root / "crates/pc-harness/examples/cpu_speed_ceiling.rs"
                example.parent.mkdir(parents=True)
                example.write_text("UNEMUPC_PROBE_ENGINE BENCH_START")
                backend = root / "crates/cpu/src/x86jit_backend.rs"
                backend.parent.mkdir(parents=True)
                backend.write_text("UNEMUPC_JIT_SYNC_TIER_UP")
                # Output inside the checkout must still build outside its ancestry.
                out = root / "output"
                order, targets, commands = [], [], []
                def git_output(command, **_):
                    return str(root) + "\n" if "--show-toplevel" in command else "c" * 40 + "\n"
                def archive(command, stdout, **_):
                    self.assertEqual(command[:2], ["git", "archive"])
                    with tarfile.open(fileobj=stdout, mode="w") as tar:
                        for file in root.rglob("*"):
                            if file.is_file():
                                tar.add(file, arcname=str(file.relative_to(root)))
                def fake_quiet(command, log, **kwargs):
                    commands.append(command)
                    log.write_text("")
                    if command[0] == "cargo":
                        self.assertIn("--offline", command)
                        self.assertNotIn("update", command)
                        self.assertFalse(kwargs["cwd"].is_relative_to(root))
                        self.assertEqual(kwargs["env"]["TMPDIR"], str(out / "scratch"))
                        self.assertIn("--locked", command)
                        if "metadata" in command:
                            log.write_text(json.dumps({"packages": packages}))
                            return
                        self.assertIn("--verbose", command)
                        log.write_text("     Running `rustc --crate-name x86jit_core --crate-type lib -C codegen-units=1 source.rs`\n")
                        targets.append(kwargs["env"]["CARGO_TARGET_DIR"])
                        name = "cpu_speed_ceiling" if "--example" in command else "user_media_win95"
                        with log.open("a") as output:
                            output.write(json.dumps(dict(reason="compiler-artifact", target=dict(name="x86jit_core"), features=[])) + "\n")
                            output.write(json.dumps(dict(reason="compiler-artifact", target=dict(name=name), executable=str(kwargs["cwd"] / name))) + "\n")
                    elif command[0] == "/usr/bin/time":
                        self.assertEqual(sum("metadata" in c for c in commands), 2)
                        self.assertTrue(Path(kwargs["env"]["TMPDIR"]).is_relative_to(out / "scratch"))
                        self.assertEqual(kwargs["env"]["PATH"], os.environ["PATH"])
                        self.assertEqual(kwargs["env"]["UNEMUPC_PROBE_ENGINE"], "jit")
                        self.assertNotIn("UNEMUPC_PRIVATE_FRAMES", kwargs["env"])
                        order.append(kwargs["cwd"].name)
                        Path(command[command.index("-o") + 1]).write_text("BENCH_TIME 1 42\n")
                        perf_output = command[command.index("perf"):]
                        Path(perf_output[perf_output.index("-o") + 1]).write_text("100,,instructions:u,1,100.00,,\n200,,cycles:u,1,100.00,,\n")
                        log.write_text("BENCH_START retired=10\ngeneric-486-isa real16 sample=1: retired=90 seconds=1\nPRIVATE_SENTINEL\n")
                old_mask = os.umask(0o077)
                try:
                    with patch("__main__.quiet", side_effect=fake_quiet), patch("subprocess.check_output", side_effect=git_output), patch("subprocess.run", side_effect=archive), patch("os.uname") as uname, patch.dict(os.environ, {"BENCH_CARGO": "cargo", "UNEMUPC_PRIVATE_FRAMES": "1"}), contextlib.redirect_stdout(io.StringIO()) as output:
                        uname.return_value.sysname = "Linux"
                        main(["--a", sha, "--b", sha, "--workloads", "open", "--repeats", "2", "--offline", "--out", str(out)])
                    self.assertEqual(order, ["A", "B", "B", "A"])
                    self.assertEqual(set(targets), {str(out / "A-target"), str(out / "B-target")})
                    self.assertNotIn("PRIVATE_SENTINEL", output.getvalue())
                    self.assertEqual(output.getvalue(), (out / "summary.md").read_text())
                    self.assertFalse((out / "scratch").exists())
                    self.assertTrue(all(not Path(command[-1]).exists() for command in commands
                                        if command[0] == "/usr/bin/time"))
                    for log in out.glob("*.log"):
                        self.assertEqual(log.stat().st_mode & 0o777, 0o600)
                finally:
                    os.umask(old_mask)
        def test_counters_and_table(self):
            sample = counters("Linux", "100,,instructions:u,1,100.00,,\n200,,cycles:u,1,100.00,,\nBENCH_TIME 1.2 42\n")
            sample.update(guest=10, identity=[("step 6", 10)])
            text = render({("open", "jit"): {"A": [sample, sample], "B": [sample, sample]}}, {"A": "a" * 40, "B": "b" * 40}, "c" * 40)
            for wanted in ["within noise", "10.0000", "pass", "step 6=10"]:
                self.assertIn(wanted, text)
            with self.assertRaises(ValueError):
                counters("Linux", "<not supported>,,instructions:u\n")
            with self.assertRaisesRegex(ValueError, "multiplexed"):
                counters("Linux", "100,,instructions:u,1,50.00,,\n")
            darwin = counters("Darwin", " 1.25 real 0.1 user 0.2 sys\n 1024 maximum resident set size\n 123 instructions retired\n 456 cycles elapsed\n")
            self.assertEqual(darwin, dict(instructions=123, cycles=456, wall=1.25, rss=1))
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(Pure)
    if not unittest.TextTestRunner().run(suite).wasSuccessful():
        sys.exit(1)


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["--self-test"]:
            selftest()
        else:
            with interrupt_signals():
                main(sys.argv[1:])
    except BenchInterrupted as error:
        print("bench: interrupted; private profile data removed", file=sys.stderr)
        sys.exit(128 + error.number)
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        # Subprocess diagnostics can contain media bytes; publish only our own errors.
        print("bench: " + (str(error) if isinstance(error, ValueError) else "operation failed; inspect private local logs"), file=sys.stderr)
        sys.exit(1)
PY
