#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail
bash "$(dirname "$0")/bench.sh" --self-test
# Exercise the private profiler subprocess boundary without Linux perf or media.
python3 - "$(dirname "$0")/bench.sh" <<'PY'
import argparse
import contextlib
import io
import json
import os
import signal
import subprocess
import time
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

source = Path(sys.argv.pop()).read_text().split("<<'PY'\n", 1)[1].rsplit("\nPY", 1)[0]
bench = {"__name__": "bench_test"}
exec(compile(source, "bench.sh", "exec"), bench)


class TierUpAndCodegen(unittest.TestCase):
    def test_run_environment_is_explicit_for_both_engines_and_workloads(self):
        for background in [False, True]:
            for engine in ["jit", "interpreter"]:
                for workload in ["open", "win95-game"]:
                    for inherited in ["1", "0"]:
                        with self.subTest(background=background, engine=engine, workload=workload, inherited=inherited):
                            args = argparse.Namespace(jit_background_tier_up=background, stop_after_step=6)
                            with patch.dict(os.environ, {"UNEMUPC_JIT_SYNC_TIER_UP": inherited}):
                                command, env = bench["prepare_run"](args, Path("media"),
                                    {"A": {"cpu_speed_ceiling": "probe", "user_media_win95": "test"}},
                                    {"A": Path("source")}, "cpu_speed_ceiling", workload,
                                    engine, "A", Path("run"), Path("prefix"))
                            self.assertEqual(env.get("UNEMUPC_JIT_SYNC_TIER_UP"),
                                             "1" if engine == "jit" and not background else None)

    def test_codegen_check_uses_the_core_compile_and_effective_flag(self):
        check = bench["verify_codegen_units"]
        core = "     Running `rustc --crate-name x86jit_core --crate-type lib "
        self.assertTrue(check(core + "-C opt-level=3 -C codegen-units=1 core.rs`"))
        for text in ["", "Fresh x86jit-core v0.4.0", core + "core.rs`",
                     core + "-C codegen-units=16 core.rs`",
                     core + "-C codegen-units=1 -C codegen-units=16 core.rs`",
                     core + "-C codegen-units=1 -Ccodegen-units=16 core.rs`",
                     core + "-C codegen-units=1 --codegen=codegen-units=16 core.rs`",
                     core + "-C codegen-units=10 core.rs`",
                     core.replace("x86jit_core", "x86jit_cranelift") + "-C codegen-units=1 core.rs`",
                     core + "-C codegen-units=1 core.rs`\n" + core + "-C codegen-units=16 core.rs`"]:
            with self.subTest(text=text):
                self.assertFalse(check(text))

    def test_codegen_check_accepts_colored_running_status(self):
        self.assertTrue(bench["verify_codegen_units"](
            "\x1b[1m\x1b[32m     Running\x1b[0m \x1b[1m`rustc --crate-name x86jit_core "
            "--crate-type lib -C codegen-units=1 core.rs`\x1b[0m"))

    def test_core_feature_check_requires_artifacts_and_rejects_any_test_hooks(self):
        check = bench["verify_core_features"]
        def artifact(features, fresh=False, name="x86jit_core"):
            return json.dumps(dict(reason="compiler-artifact", target=dict(name=name),
                                   features=features, fresh=fresh))
        for fresh in [False, True]:
            self.assertTrue(check(artifact([], fresh)))
            self.assertTrue(check(artifact(["other-feature"], fresh)))
            self.assertFalse(check(artifact(["test-hooks"], fresh)))
        clean = artifact([])
        for text in ["", "Fresh x86jit-core v0.4.0", artifact([], name="x86jit_cranelift"),
                     artifact(None), artifact("other-feature"),
                     clean + "\n" + artifact(["test-hooks"]),
                     artifact(["test-hooks"]) + "\n" + clean]:
            with self.subTest(text=text):
                self.assertFalse(check(text))
        self.assertTrue(check("cargo diagnostic\n" + clean))

    def test_build_checks_verbose_output_without_an_extra_build(self):
        for flag, succeeds, colored in [("-C codegen-units=1", True, False),
                                        ("-C codegen-units=16", False, False),
                                        ("", False, False),
                                        ("-C codegen-units=1", True, True)]:
            with self.subTest(flag=flag, colored=colored), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                sha = "a" * 40
                expected = f"git+{bench['REPO']}?rev={sha}#{sha}"
                (root / "Cargo.toml").write_text(f'x86jit-core = {{ rev = "{sha}" }}')
                (root / "Cargo.lock").write_text(f'[[package]]\nname = "x86jit-core"\nsource = "{expected}"\n')
                example = root / "crates/pc-harness/examples/cpu_speed_ceiling.rs"
                example.parent.mkdir(parents=True)
                example.write_text("UNEMUPC_PROBE_ENGINE BENCH_START")
                backend = root / "crates/cpu/src/x86jit_backend.rs"
                backend.parent.mkdir(parents=True)
                backend.write_text("UNEMUPC_JIT_SYNC_TIER_UP")
                args = bench["arguments"](["--a", sha, "--b", sha, "--out", temporary, "--workloads", "open", "--offline"])
                commands = []
                def cargo(command, log, **kwargs):
                    commands.append(command)
                    self.assertIn("--offline", command)
                    if "metadata" in command:
                        log.write_text(json.dumps({"packages": [{"name": "x86jit-core", "source": expected}]}))
                    else:
                        self.assertIn("--verbose", command)
                        self.assertIn("--color=never", command)
                        running = "\x1b[1m\x1b[32m     Running\x1b[0m \x1b[1m" if colored else "     Running "
                        log.write_text(f"{running}`rustc --crate-name x86jit_core --crate-type lib {flag} core.rs`\n"
                                       if "test" in command else "Fresh x86jit-core v0.4.0\n")
                        with log.open("a") as output:
                            output.write(json.dumps(dict(reason="compiler-artifact", target=dict(name="x86jit_core"), features=[])) + "\n")
                errors = io.StringIO()
                with patch.dict(bench, quiet=cargo), patch.dict(os.environ, {"BENCH_CARGO": "cargo"}), contextlib.redirect_stderr(errors):
                    if succeeds:
                        bench["build"](root, root / "target", sha, args, "A")
                    else:
                        with self.assertRaisesRegex(ValueError, "x86jit-core.*codegen-units=1"):
                            bench["build"](root, root / "target", sha, args, "A")
                self.assertEqual(len(commands), 3)
                self.assertIn("x86jit-core codegen-units=1: " + ("yes" if succeeds else "no"), errors.getvalue())
                if succeeds:
                    (example.parent / "served_vga_stores.rs").touch()
                    args.workloads = ["open", "win95-boot"]
                    for target in ["user_media_win95", "cpu_speed_ceiling", "served_vga_stores", "unemupc"]:
                        for missing in [False, True]:
                            def contaminated(command, log, **kwargs):
                                cargo(command, log, **kwargs)
                                if target in command:
                                    lines = log.read_text().splitlines()
                                    lines = [line for line in lines if not line.startswith('{"reason": "compiler-artifact"')]
                                    if not missing:
                                        lines.append(json.dumps(dict(reason="compiler-artifact", target=dict(name="x86jit_core"), features=["test-hooks"], fresh=True)))
                                    log.write_text("\n".join(lines) + "\n")
                            with self.subTest(target=target, missing=missing), patch.dict(bench, quiet=contaminated), patch.dict(os.environ, {"BENCH_CARGO": "cargo"}), contextlib.redirect_stderr(io.StringIO()):
                                with self.assertRaisesRegex(ValueError, "x86jit-core.*test-hooks"):
                                    bench["build"](root, root / "target", sha, args, "A")
                backend.write_text("older backend")
                with self.assertRaisesRegex(ValueError, "lacks the synchronous JIT tier-up hook"):
                    bench["build"](root, root / "target", sha, args, "A")
                args.jit_background_tier_up = True
                with patch.dict(bench, quiet=cargo), patch.dict(os.environ, {"BENCH_CARGO": "cargo"}), contextlib.redirect_stderr(io.StringIO()):
                    if succeeds:
                        bench["build"](root, root / "target", sha, args, "A")
                    else:
                        with self.assertRaisesRegex(ValueError, "x86jit-core.*codegen-units=1"):
                            bench["build"](root, root / "target", sha, args, "A")

    def test_summary_names_each_jit_row_mode(self):
        sample = dict(instructions=100, guest=10, cycles=200, wall=1, rss=42, identity=[("end", 10)])
        rows = {(name, engine): {"A": [sample], "B": [sample]}
                for name in ["cpu_speed_ceiling", "win95-game"] for engine in ["jit", "interpreter"]}
        for background, mode in [(False, "synchronous (compile time included)"), (True, "background")]:
            text = bench["render"](rows, {"A": "a", "B": "b"}, "c", background)
            self.assertEqual(text.count("tier-up " + mode), 2)
            self.assertNotIn("interpreter / A and B: tier-up", text)


class Profiles(unittest.TestCase):
    def test_options(self):
        base = ["--a", "main", "--b", "main", "--out", "output"]
        parse = bench["arguments"]
        self.assertEqual(parse(base).profile, [])
        self.assertFalse(parse(base).profile_a)
        self.assertFalse(parse(base).jit_background_tier_up)
        self.assertTrue(parse(base + ["--jit-background-tier-up"]).jit_background_tier_up)
        self.assertEqual(parse(base + ["--profile", "all"]).profile, ["open", "win95-boot", "win95-game"])
        self.assertEqual(parse(base + ["--profile", "win95-game,open", "--profile-a"]).profile, ["win95-game", "open"])
        self.assertTrue(parse(base + ["--profile-a"]).profile_a)
        for invalid in ["open,open", "all,open", "private", "open,", " open"]:
            with self.subTest(invalid=invalid), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                parse(base + ["--profile", invalid])

    def run_profile(self, failure="", engine="jit", system="Linux"):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "scratch").mkdir()
            perf = root / "perf"
            perf.write_text(f"#!{sys.executable}\n" + '''import os
from pathlib import Path
import sys
args = sys.argv[1:]
mode = args[0]
print("PRIVATE_SENTINEL /private/media/key.txt 0xfeedface", file=sys.stderr)
if mode == "record":
    assert os.environ.get("UNEMUPC_JIT_SYNC_TIER_UP") == ("1" if os.environ["UNEMUPC_PROBE_ENGINE"] == "jit" else None)
    assert args[args.index("-e") + 1] == "instructions:u"
    assert args[args.index("-c") + 1] == "100000"
    assert "-g" not in args and "--call-graph" not in args
    assert "--buildid-all" in args and "--no-buildid-cache" in args
    assert args[args.index("--") + 1:] == ["/private/workload"]
    Path(args[args.index("-o") + 1]).write_text("private perf data")
    if "UNEMUPC_JITDUMP_DIR" in os.environ:
        Path(os.environ["UNEMUPC_JITDUMP_DIR"], "jit-42.dump").write_text("private jit names")
    else:
        assert os.environ["UNEMUPC_PROBE_ENGINE"] == "interpreter"
elif mode == "inject":
    Path("jitted-42-1.so").write_text("private ELF")
    Path(args[args.index("-o") + 1]).write_text("private injected data")
assert Path(os.environ["TMPDIR"]).name.startswith("profile-")
Path(os.environ["PERF_BUILDID_DIR"]).mkdir(exist_ok=True)
if os.environ.get("FAKE_PERF_FAIL") == mode:
    print("PRIVATE_SENTINEL raw guest bytes")
    sys.exit(1)
if mode == "script":
    if os.environ.get("FAKE_PERF_FAIL") == "malformed":
        print("PRIVATE_SENTINEL malformed data")
    else:
        print("# private perf header")
        for _ in range(10):
            if os.environ["UNEMUPC_PROBE_ENGINE"] == "interpreter":
                print("1234 [unknown] (/private/workload)")
            elif os.environ.get("FAKE_PERF_FAIL") == "noop":
                print("1234 [unknown] (/memfd:x86jit-code (deleted))")
            else:
                print("1234 pm32 r0 pg 0xfeedface (/private/jitted-42-1.so)")
            print("5678 [unknown] ([unknown])")
        for i in range(30):
            for _ in range(30 - i):
                print(f"abcdef host_function_{i:02} (/private/workload)")
''')
            perf.chmod(0o700)
            if failure == "missing":
                perf.unlink()
            args = argparse.Namespace(out=root, stop_after_step=6, jit_background_tier_up=False)
            output = io.StringIO()
            with patch.dict(os.environ, {"PATH": str(root), "FAKE_PERF_FAIL": failure,
                                         "UNEMUPC_JITDUMP_DIR": "/private/inherited"}), contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                result = bench["profile_pass"](args, root, {"B": {"cpu_speed_ceiling": "/private/workload"}},
                    {"B": root}, "cpu_speed_ceiling", "open", engine, "B", 1_000_000_000, system)
            self.assertEqual(output.getvalue(), "")
            self.assertEqual(list((root / "scratch").iterdir()), [])
            self.assertEqual(sorted(p.name for p in root.iterdir()), ["scratch"] if failure == "missing" else ["perf", "scratch"])
            for private in ["PRIVATE_SENTINEL", "feedface", "abcdef", "/private", "pm32", "jit-42", "jitted-"]:
                self.assertNotIn(private, result)
            return result

    def test_top_self_shares_and_compiled_collapse(self):
        result = self.run_profile()
        lines = result.splitlines()
        self.assertEqual(lines[0], "profile cpu_speed_ceiling / jit / B: total samples 485; compiled-code share 4.12%.")
        symbols = [line for line in lines[1:] if not line.startswith("profile ")]
        self.assertEqual(len(symbols), 25)
        self.assertEqual(symbols[0], "  6.19%  host_function_00")
        self.assertEqual(symbols.count("  4.12%  compiled guest code"), 1)
        self.assertTrue(all(__import__("re").fullmatch(r" *[0-9]+\.[0-9]{2}%  (host_function_[0-9]{2}|compiled guest code)", line) for line in symbols))
        self.assertNotIn("host_function_24", result)

    def test_inject_fallback_and_cleanup(self):
        result = self.run_profile("inject")
        self.assertIn("JIT injection unavailable", result)
        self.assertIn("compiled-code share 4.12%", result)
        self.assertEqual(result.count("%  compiled guest code"), 1)

    def test_failures_print_only_a_fixed_note_and_cleanup(self):
        for failure in ["record", "script", "malformed", "missing"]:
            with self.subTest(failure=failure):
                self.assertEqual(self.run_profile(failure), "profile cpu_speed_ceiling / jit / B: skipped (perf record/report or workload unavailable; private data removed).\n")

    def test_only_host_names_and_collapsed_guest_code_leave_the_parser(self):
        samples = """1000 real r0 0x12345678 (/private/jitted-1-0.so)
2000 bigreal r3 pg 0xabcdef00 (/private/jitted-1-1.so)
3000 v86 r0 pg 0x12345678 (/private/jitted-1-2.so)
4000 pm16 r2 0x12345678 (/private/jitted-1-3.so)
5000 /private/media/secret (/private/executable)
6000 0x12345678 (/private/executable)
7000 host_function+0x32 (/private/executable)
8000 host::function<int> (/private/executable)
9000 host_bad|table (/private/executable)
"""
        counts, total, compiled, anonymous, mapped, named, categories = bench["profile_symbols"](samples, "jit")
        self.assertEqual((total, compiled, anonymous), (9, 4, 0))
        self.assertEqual(counts, {"compiled guest code": 4, "unresolved host code": 4, "host::function<int>": 1})

    def test_memfd_is_compiled_guest_code(self):
        samples = "1000 [unknown] (/memfd:x86jit-code (deleted))\n2000 [unknown] (memfd:x86jit-code)\n"
        counts, total, compiled, anonymous, mapped, named, categories = bench["profile_symbols"](samples, "jit")
        self.assertEqual((counts, total, compiled, anonymous, mapped, named),
                         ({"compiled guest code": 2}, 2, 2, 0, 2, 0))
        counts, total, compiled, *_ = bench["profile_symbols"](samples, "interpreter")
        self.assertEqual((counts, total, compiled), ({"unresolved host code": 2}, 2, 0))

    def test_injection_success_without_named_samples_is_reported(self):
        result = self.run_profile("noop")
        self.assertIn("compiled-code share 4.12%", result)
        self.assertIn("JIT injection produced no named samples", result)
        self.assertIn("compiled-code mapping fallback used", result)

    def test_rust_host_symbols_and_unresolved_dso_categories(self):
        samples = """1000 x86jit_core::interp::run::{{closure}} (/private/executable)
2000 core::ptr::drop_in_place<[u8; 16]> (/private/executable)
3000 [unknown] (/private/executable)
4000 [unknown] (/lib/libc.so.6)
5000 [unknown] (/lib/ld-linux-x86-64.so.2)
6000 [unknown] ([vdso])
7000 /private/secret (/lib/private-name.so)
8000 memcpy (/lib/libc.so.6)
"""
        counts, total, compiled, anonymous, mapped, named, categories = bench["profile_symbols"](samples, "interpreter", "/private/executable")
        self.assertIn("x86jit_core::interp::run::{{closure}}", counts)
        self.assertIn("core::ptr::drop_in_place<[u8; 16]>", counts)
        self.assertEqual(counts["unresolved host code"], 5)
        self.assertEqual(categories, {"main binary": [3, 1], "libc": [2, 1], "loader": [1, 1],
                                     "vdso": [1, 1], "compiled guest code": [0, 0], "other": [1, 1]})
        result = self.run_profile(engine="interpreter")
        lines = [line for line in result.splitlines() if "DSO shares" in line]
        self.assertEqual(len(lines), 1)
        self.assertIn("main binary 97.94% (2.06%)", lines[0])
        self.assertIn("other 2.06% (2.06%)", lines[0])
        self.assertTrue(all(category in lines[0] for category in bench["DSO_CATEGORIES"]))
        self.assertNotIn("/", lines[0].split(": DSO shares", 1)[1])

    def test_media_profile_classifies_the_test_binary_inside_the_shell(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "scratch").mkdir()
            def quiet(command, log, **kwargs):
                log.write_text("1000 [unknown] (/private/test_binary)\n" if command[1] == "script" else "")
            with patch.dict(bench, quiet=quiet, prepare_run=lambda *a: (["bash", "-c", "private command"], {})):
                result = bench["profile_pass"](argparse.Namespace(out=root, jit_background_tier_up=False), root,
                    {"B": {"user_media_win95": "/private/test_binary"}}, {"B": root},
                    "win95-boot", "win95-boot", "interpreter", "B", 10000, "Linux")
            self.assertIn("main binary 100.00% (100.00%)", result)
            self.assertIn("other 0.00% (0.00%)", result)
            self.assertNotIn("/private", result)
            self.assertEqual(list((root / "scratch").iterdir()), [])

    def test_interrupt_recording_reaps_children_before_removing_private_files(self):
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=sig), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                (root / "scratch").mkdir()
                perf = root / "perf"
                perf.write_text(f"#!{sys.executable}\n" + r'''import os
from pathlib import Path
import signal
import subprocess
import sys
args = sys.argv[1:]
assert args[0] == "record"
data = Path(args[args.index("-o") + 1])
data.write_text("PRIVATE_SENTINEL perf data")
Path(os.environ["UNEMUPC_JITDUMP_DIR"], "jit-42.dump").write_text("private dump")
(data.parent / "jitted-42-1.so").write_text("private injected data")
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
def stop(number, frame):
    child.terminate()
    child.wait()
    assert data.exists(), "driver removed files before child exit"
    Path(os.environ["FAKE_READY"] + ".reaped").write_text("reaped")
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
Path(os.environ["FAKE_READY"]).write_text(f"{os.getpid()} {child.pid}")
while True:
    signal.pause()
''')
                perf.chmod(0o700)
                driver = root / "driver.py"
                driver.write_text("import argparse, os, sys\nfrom pathlib import Path\n" + source.split('if __name__ == "__main__":')[0] + r'''
root = Path(sys.argv[1])
try:
    profile_pass(argparse.Namespace(out=root, stop_after_step=6, jit_background_tier_up=False), root,
                 {"B": {"cpu_speed_ceiling": "/private/workload"}}, {"B": root},
                 "cpu_speed_ceiling", "open", "jit", "B", 10000, "Linux")
except BenchInterrupted as error:
    sys.exit(128 + error.number)
''')
                ready = root / "ready"
                env = dict(os.environ, PATH=str(root), FAKE_READY=str(ready))
                process = subprocess.Popen([sys.executable, str(driver), str(root)], env=env,
                                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                pids = []
                try:
                    deadline = time.monotonic() + 10
                    while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.01)
                    self.assertTrue(ready.exists(), process.communicate(timeout=1) if process.poll() is not None else "record did not start")
                    pids = [int(pid) for pid in ready.read_text().split()]
                    process.send_signal(sig)
                    stdout, stderr = process.communicate(timeout=10)
                    self.assertEqual(list((root / "scratch").iterdir()), [])
                    self.assertTrue(Path(str(ready) + ".reaped").exists())
                    self.assertEqual(process.returncode, 128 + sig)
                    self.assertEqual((stdout, stderr), (b"", b""))
                    for pid in pids:
                        with self.assertRaises(ProcessLookupError):
                            os.kill(pid, 0)
                finally:
                    if process.poll() is None:
                        process.kill()
                        process.wait()
                    if pids:
                        try:
                            os.killpg(pids[0], signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                        deadline = time.monotonic() + 2
                        while time.monotonic() < deadline:
                            try:
                                os.kill(pids[0], 0)
                            except ProcessLookupError:
                                break
                            time.sleep(0.01)

    def test_profiles_follow_all_pairs_and_respect_selection(self):
        import tarfile
        from types import SimpleNamespace
        for selection, include_a, background in [("", False, False), ("open", False, False), ("all", True, False), ("win95-boot", False, False), ("", False, True)]:
            with self.subTest(selection=selection, include_a=include_a), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                events = []
                def archive(command, stdout, **kwargs):
                    with tarfile.open(fileobj=stdout, mode="w"):
                        pass
                def quiet(command, log, **kwargs):
                    log.write_text("")
                    if command[0] == "/usr/bin/time":
                        self.assertNotIn("UNEMUPC_JITDUMP_DIR", kwargs["env"])
                        self.assertEqual(kwargs["env"].get("UNEMUPC_JIT_SYNC_TIER_UP"),
                                         "1" if kwargs["env"]["UNEMUPC_PROBE_ENGINE"] == "jit" and not background else None)
                        events.append(("counter", kwargs["cwd"].name))
                        Path(command[command.index("-o") + 1]).write_text("BENCH_TIME 1 42\n")
                        perf = command[command.index("perf"):]
                        Path(perf[perf.index("-o") + 1]).write_text("100,,instructions:u,1,100.00,,\n200,,cycles:u,1,100.00,,\n")
                        log.write_text("BENCH_START retired=10\ngeneric-486-isa real16 sample=1: retired=90 seconds=1\nPRIVATE_SENTINEL\n")
                def profile(args, media, bins, sources, name, workload, engine, label, instructions, system):
                    self.assertEqual(len([e for e in events if e[0] == "counter"]), 16)
                    self.assertEqual(instructions, 100)
                    events.append(("profile", name, engine, label))
                    return f"profile {name} / {engine} / {label}: total samples 1; compiled-code share 0.00%.\n"
                def build(source, *args):
                    return {name: str(source / name) for name in ["cpu_speed_ceiling", "served_vga_stores"]}
                replacements = dict(quiet=quiet, build=build, copy_fixtures=lambda *a: None,
                                    check_fixtures=lambda *a: None, profile_pass=profile)
                argv = ["--a", "a" * 40, "--b", "b" * 40, "--workloads", "open", "--engines", "jit,interpreter",
                        "--repeats", "2", "--out", str(root / "output"), "--profile", selection]
                if include_a:
                    argv.append("--profile-a")
                if background:
                    argv.append("--jit-background-tier-up")
                with patch.dict(bench, replacements), patch("subprocess.check_output", side_effect=lambda command, **k: str(root) + "\n" if "--show-toplevel" in command else "c" * 40 + "\n"), patch("subprocess.run", side_effect=archive), patch("os.uname", return_value=SimpleNamespace(sysname="Linux")), contextlib.redirect_stdout(io.StringIO()) as output:
                    bench["main"](argv)
                profiles = [e for e in events if e[0] == "profile"]
                expected = [("profile", name, engine, label) for name in ["cpu_speed_ceiling", "served_vga_stores"]
                            for engine in ["jit", "interpreter"] for label in (["A", "B"] if include_a else ["B"])] if selection in ("open", "all") else []
                self.assertEqual(profiles, expected)
                self.assertNotIn("PRIVATE_SENTINEL", output.getvalue())
                self.assertEqual(output.getvalue(), (root / "output/summary.md").read_text())
                self.assertFalse((root / "output/scratch").exists())

    def test_interpreter_and_unsupported_host(self):
        result = self.run_profile(engine="interpreter")
        self.assertIn("total samples 485; compiled-code share 0.00%", result)
        self.assertIn("unresolved host code", result)
        self.assertEqual(self.run_profile(system="Darwin"), "profile cpu_speed_ceiling / jit / B: skipped (Linux perf record required).\n")


unittest.main()
PY
