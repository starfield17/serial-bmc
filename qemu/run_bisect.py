#!/usr/bin/env python3
"""Unattended QEMU dual-COM auto-bisect demo for Serial-BMC (SBMC/1).

Generates a series of synthetic 32-bit Multiboot1 bare-metal kernel revisions
where a regression (kernel panic, CPU `cli; hlt` hang, or silent SRAM payload
corruption) is introduced at a target revision, then binary-searches (`bisect`)
across them under COM1 `printk` spam + COM2 `SBMC/1` noise-storm file transfer
and selftests, recovering via Out-of-Band QEMU QMP on crash and pinpointing the
exact first bad revision with structured JSON output.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path
from typing import Any

QEMU_DIR = Path(__file__).resolve().parent
REPO_DIR = QEMU_DIR.parent
LAUNCH_SCRIPT = QEMU_DIR / "launch_qemu.py"

FAULT_TO_CODE = {
    "healthy": 0,
    "panic": 1,
    "hang": 2,
    "corrupt": 3,
}

DEFAULT_SUITE_SPECS = [
    ("panic", 8, 5),
    ("hang", 8, 3),
    ("corrupt", 8, 6),
]


def log(msg: str, quiet: bool = False) -> None:
    if not quiet:
        print(msg, flush=True)


def find_or_build_sbmc(explicit: str | None, quiet: bool) -> Path:
    if explicit:
        p = Path(explicit).resolve()
        if not p.exists():
            raise RuntimeError(f"Specified sbmc binary not found: {p}")
        return p

    candidates = [
        p
        for p in (
            REPO_DIR / "target" / "release" / "sbmc",
            REPO_DIR / "target" / "debug" / "sbmc",
        )
        if p.exists() and os.access(p, os.X_OK)
    ]
    if candidates:
        candidates.sort(key=lambda p: p.stat().st_mtime, reverse=True)
        return candidates[0]

    log("[setup] Building sbmc CLI via `cargo build`...", quiet)
    subprocess.run(["cargo", "build"], cwd=str(REPO_DIR), check=True)
    built = REPO_DIR / "target" / "debug" / "sbmc"
    if not built.exists():
        raise RuntimeError(f"cargo build succeeded but {built} not found")
    return built


def run_sbmc(
    sbmc: Path,
    args: list[str],
    env: dict[str, str],
    expect_ok: bool = True,
    timeout_s: float = 30.0,
) -> tuple[int, dict[str, Any]]:
    proc = subprocess.run(
        [str(sbmc), "--json", *args],
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout_s,
    )
    stdout = proc.stdout.strip()
    try:
        data = json.loads(stdout) if stdout else {}
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"sbmc --json {' '.join(args)} returned non-JSON stdout (rc={proc.returncode}): "
            f"stdout={stdout!r} stderr={proc.stderr!r}"
        ) from exc

    if expect_ok and (proc.returncode != 0 or not data.get("ok")):
        raise RuntimeError(
            f"sbmc --json {' '.join(args)} failed (rc={proc.returncode}): "
            f"{json.dumps(data)} stderr={proc.stderr.strip()}"
        )
    return proc.returncode, data


def build_stress_payload(size: int = 1536) -> bytes:
    """Deterministic binary payload exercising COBS 254B runs, NULs, and fake SBMC magic."""
    chunks = [
        b"\x00\x00\x01\x00\x00\x00",
        bytes([0xFF] * 280),
        b"SB\x01\x01\x01fake-magic-bisect\n[  0.001] klog: embedded\n\x00SB\x01",
    ]
    buf = bytearray(b"".join(chunks))
    state = 0x51A7C0DE
    while len(buf) < size:
        state = (state * 1103515245 + 12345) & 0x7FFFFFFF
        buf.append((state >> 16) & 0xFF)
    return bytes(buf[:size])


def build_revision_elfs(
    revisions: int, bad_rev: int, fault_name: str, quiet: bool
) -> list[Path]:
    """Compile distinct bare-metal 32-bit Multiboot1 ELF images for rev 0..revisions-1."""
    fault_code = FAULT_TO_CODE[fault_name]
    subprocess.run(
        ["make", "-C", str(QEMU_DIR), "all"],
        check=True,
        stdout=subprocess.DEVNULL if quiet else None,
    )
    elfs: list[Path] = []
    for rev in range(revisions):
        mode = fault_code if rev >= bad_rev else 0
        subprocess.run(
            [
                "make",
                "-C",
                str(QEMU_DIR),
                "rev",
                f"REV_ID={rev}",
                f"FAULT_MODE={mode}",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        elf = QEMU_DIR / "build" / "bisect" / f"rev_{rev}_f{mode}.elf"
        if not elf.exists():
            raise RuntimeError(f"Expected built revision ELF missing: {elf}")
        elfs.append(elf)
    return elfs


def extract_ip(regs_text: str) -> str | None:
    m = re.search(r"\b([ER]IP=[0-9a-fA-F]+)", regs_text)
    return m.group(1) if m else None


def extract_selftest_crc(resp: str) -> str | None:
    m = re.search(r"\bcrc32=(0x[0-9a-fA-F]{8})\b", resp)
    return m.group(1).lower() if m else None


def first_diff_offset(a: bytes, b: bytes) -> int | None:
    limit = min(len(a), len(b))
    for idx in range(limit):
        if a[idx] != b[idx]:
            return idx
    if len(a) != len(b):
        return limit
    return None


def evaluate_revision(
    sbmc: Path,
    rev: int,
    elf: Path,
    payload: bytes,
    chunk_size: int,
    window: int,
    work_root: Path,
) -> dict[str, Any]:
    """Boot one candidate Multiboot1 ELF in QEMU, test under dual-COM noise, recover on crash."""
    t0 = time.monotonic()
    expected_crc = f"0x{zlib.crc32(payload) & 0xFFFFFFFF:08x}"
    expected_sha256 = hashlib.sha256(payload).hexdigest()

    step_dir = Path(tempfile.mkdtemp(prefix=f"rev-{rev}-", dir=str(work_root)))
    payload_path = step_dir / f"fw-rev-{rev}.bin"
    readback_path = step_dir / f"fw-rev-{rev}.readback.bin"
    payload_path.write_bytes(payload)

    result: dict[str, Any] = {
        "rev": rev,
        "kernel": elf.name,
        "verdict": "bad",
        "classification": "unknown",
        "console_bytes": 0,
        "put_noise_bytes": 0,
        "put_bad_frames": 0,
        "put_retries": 0,
        "put_sha256_match": False,
        "panic_detected": False,
        "hlt_detected": False,
        "qmp_recovered": False,
        "recovery_ms": 0,
        "elapsed_ms": 0,
    }

    env: dict[str, str] | None = None
    try:
        start_proc = subprocess.run(
            [
                sys.executable,
                str(LAUNCH_SCRIPT),
                "start",
                "--run-dir",
                str(step_dir),
                "--kernel",
                str(elf),
                "--no-build",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        launch_info = json.loads(start_proc.stdout)
        if not launch_info.get("ok"):
            raise RuntimeError(f"QEMU launch failed for rev {rev}: {launch_info}")

        env = os.environ.copy()
        env["SBMC_CONSOLE"] = launch_info["console"]
        env["SBMC_CTRL"] = launch_info["ctrl"]
        env["SBMC_QMP"] = launch_info["qmp"]

        # 1. Verify QMP running & COM1 printk spam alive
        _, qmp_status = run_sbmc(sbmc, ["qmp", "status"], env)
        if not qmp_status.get("result", {}).get("running"):
            result["classification"] = "vm_not_running"
            return result

        _, console_boot = run_sbmc(sbmc, ["console", "--duration-ms", "280"], env)
        result["console_bytes"] = int(console_boot.get("bytes", 0))

        # 2. Verify COM2 SBMC/1 framed link & revision identity
        _, _probe = run_sbmc(
            sbmc,
            ["probe", "--payload", f"bisect-r{rev}", "--timeout-ms", "250", "--retries", "6"],
            env,
        )
        _, rev_out = run_sbmc(
            sbmc,
            ["send", "--timeout-ms", "250", "--retries", "6", "rev"],
            env,
        )
        if rev_out.get("response") != f"rev={rev}":
            result["classification"] = "rev_mismatch"
            result["detail"] = f"expected rev={rev}, got {rev_out.get('response')!r}"
            return result

        # 3. Enable COM2 printk + corruption storm and transfer payload with CRC32 + SHA-256 verification
        _, storm_on = run_sbmc(
            sbmc,
            ["send", "--timeout-ms", "250", "--retries", "6", "storm", "on"],
            env,
        )
        if storm_on.get("response") != "ok:storm=on":
            result["classification"] = "storm_enable_failed"
            return result

        _, put_out = run_sbmc(
            sbmc,
            [
                "put",
                "--name",
                f"fw-rev-{rev}.bin",
                "--chunk-size",
                str(chunk_size),
                "--window",
                str(window),
                "--verify",
                "--timeout-ms",
                "250",
                "--retries",
                "10",
                str(payload_path),
            ],
            env,
        )
        result["put_noise_bytes"] = int(put_out.get("noise_bytes", 0))
        result["put_bad_frames"] = int(put_out.get("bad_frames", 0))
        result["put_retries"] = int(put_out.get("retries", 0))
        result["put_sha256_match"] = (
            put_out.get("sha256") == expected_sha256
            and str(put_out.get("crc32", "")).lower() == expected_crc
            and bool(put_out.get("verified"))
        )
        if not result["put_sha256_match"]:
            result["classification"] = "transfer_put_mismatch"
            result["detail"] = (
                f"put crc32={put_out.get('crc32')} sha256={put_out.get('sha256')}"
            )
            return result

        # 4. Trigger target firmware selftest under active COM2 storm
        rc_st, st_out = run_sbmc(
            sbmc,
            [
                "send",
                "--timeout-ms",
                "220",
                "--retries",
                "3",
                "selftest",
                str(len(payload)),
            ],
            env,
            expect_ok=False,
        )

        if rc_st != 0 or not st_out.get("ok"):
            # Target crashed or hung! Gather OOB forensics before resetting.
            time.sleep(0.12)
            _, degraded = run_sbmc(
                sbmc,
                [
                    "health",
                    "--timeout-ms",
                    "180",
                    "--retries",
                    "2",
                    "--console-ms",
                    "320",
                ],
                env,
                expect_ok=False,
            )
            _, regs_out = run_sbmc(sbmc, ["qmp", "registers"], env, expect_ok=False)
            regs_text = str(regs_out.get("result", ""))
            hlt_detected = "HLT=1" in regs_text
            ip_reg = extract_ip(regs_text)

            _, crash_console = run_sbmc(
                sbmc, ["console", "--duration-ms", "250"], env, expect_ok=False
            )
            crash_text = str(crash_console.get("text", ""))
            panic_detected = bool(
                degraded.get("console", {}).get("panic_detected")
                or "Kernel panic" in crash_text
            )

            result["health_state"] = degraded.get("state", "unknown")
            result["panic_detected"] = panic_detected
            result["hlt_detected"] = hlt_detected
            if ip_reg:
                result["halted_ip"] = ip_reg

            if panic_detected:
                result["classification"] = "panic"
            elif hlt_detected:
                result["classification"] = "hang_hlt"
            else:
                result["classification"] = "unresponsive"

            # Unattended OOB QMP recovery (system_reset + wait for fresh COM2 boot)
            _, recovered = run_sbmc(
                sbmc,
                [
                    "health",
                    "--recover",
                    "--wait-boot-ms",
                    "5000",
                    "--timeout-ms",
                    "250",
                    "--retries",
                    "3",
                    "--console-ms",
                    "220",
                ],
                env,
                expect_ok=False,
            )
            result["qmp_recovered"] = bool(
                recovered.get("ok")
                and recovered.get("recovered")
                and recovered.get("state") == "healthy"
            )
            result["recovery_ms"] = int(recovered.get("recovery_ms", 0))
            if not result["qmp_recovered"]:
                raise RuntimeError(
                    f"QMP OOB auto-recovery failed on crashed rev-{rev}: {recovered}"
                )
            return result

        # 5. Target survived selftest: verify returned CRC32 AND post-selftest SRAM readback via `sbmc get`
        st_resp = str(st_out.get("response", ""))
        actual_crc = extract_selftest_crc(st_resp)
        rc_get, get_out = run_sbmc(
            sbmc,
            [
                "get",
                "--chunk-size",
                str(chunk_size),
                "--window",
                str(window),
                "--timeout-ms",
                "250",
                "--retries",
                "10",
                str(readback_path),
            ],
            env,
            expect_ok=False,
        )

        readback_match = False
        diff_offset = None
        if rc_get == 0 and get_out.get("ok") and readback_path.exists():
            readback_bytes = readback_path.read_bytes()
            diff_offset = first_diff_offset(payload, readback_bytes)
            readback_match = (
                diff_offset is None
                and get_out.get("sha256") == expected_sha256
                and str(get_out.get("crc32", "")).lower() == expected_crc
            )

        if actual_crc != expected_crc or not readback_match:
            result["verdict"] = "bad"
            result["classification"] = "corrupt_response"
            result["expected_crc32"] = expected_crc
            result["actual_crc32"] = actual_crc
            result["get_ok"] = bool(rc_get == 0 and get_out.get("ok"))
            if not result["get_ok"] and get_out.get("error"):
                result["get_error"] = get_out["error"]
            if diff_offset is not None:
                result["first_diff_offset"] = diff_offset
            return result

        # Turn off storm cleanly on healthy revision
        run_sbmc(
            sbmc,
            ["send", "--timeout-ms", "250", "--retries", "8", "storm", "off"],
            env,
        )
        result["verdict"] = "good"
        result["classification"] = "healthy"
        result["get_noise_bytes"] = int(get_out.get("noise_bytes", 0))
        result["get_bad_frames"] = int(get_out.get("bad_frames", 0))
        result["get_retries"] = int(get_out.get("retries", 0))
        return result
    finally:
        result["elapsed_ms"] = int((time.monotonic() - t0) * 1000)
        if env is not None:
            try:
                run_sbmc(sbmc, ["qmp", "quit"], env, expect_ok=False, timeout_s=5.0)
            except Exception:
                pass
        subprocess.run(
            [sys.executable, str(LAUNCH_SCRIPT), "stop", "--run-dir", str(step_dir)],
            capture_output=True,
        )
        shutil.rmtree(step_dir, ignore_errors=True)


def run_bisect_scenario(
    sbmc: Path,
    revisions: int,
    bad_rev: int,
    fault_name: str,
    payload: bytes,
    chunk_size: int,
    window: int,
    quiet: bool,
) -> dict[str, Any]:
    """Run one complete unattended binary-search bisect over `revisions` synthetic kernels."""
    t_start = time.monotonic()
    log(
        f"\n=== Auto-Bisect Scenario: fault={fault_name} revisions=0..{revisions - 1} "
        f"(injected bad_rev={bad_rev}) ===",
        quiet,
    )
    elfs = build_revision_elfs(revisions, bad_rev, fault_name, quiet)
    work_root = Path(tempfile.mkdtemp(prefix=f"sbmc-bisect-{fault_name}-"))

    steps: list[dict[str, Any]] = []
    cache: dict[int, dict[str, Any]] = {}

    def probe_rev(rev: int) -> dict[str, Any]:
        if rev in cache:
            return cache[rev]
        res = evaluate_revision(
            sbmc=sbmc,
            rev=rev,
            elf=elfs[rev],
            payload=payload,
            chunk_size=chunk_size,
            window=window,
            work_root=work_root,
        )
        cache[rev] = res
        steps.append(res)
        extra = ""
        if res["verdict"] == "bad":
            if res["qmp_recovered"]:
                extra = (
                    f" [panic={res['panic_detected']} hlt={res['hlt_detected']} "
                    f"qmp_recovered={res['recovery_ms']}ms]"
                )
            elif res["classification"] == "corrupt_response":
                extra = (
                    f" [expected={res.get('expected_crc32')} actual={res.get('actual_crc32')} "
                    f"get_ok={res.get('get_ok')}]"
                )
        log(
            f"  [step {len(steps)}] rev-{rev}: {res['verdict'].upper()} "
            f"({res['classification']}, put_noise={res['put_noise_bytes']}B, "
            f"bad_frames={res['put_bad_frames']}, retries={res['put_retries']}, "
            f"{res['elapsed_ms']}ms){extra}",
            quiet,
        )
        return res

    try:
        lo = 0
        hi = revisions - 1

        lo_res = probe_rev(lo)
        if lo_res["verdict"] != "good":
            culprit = lo
        else:
            hi_res = probe_rev(hi)
            if hi_res["verdict"] != "bad":
                raise RuntimeError(
                    f"Upper bound rev-{hi} unexpectedly passed (expected fault={fault_name})"
                )
            while lo + 1 < hi:
                mid = (lo + hi) // 2
                mid_res = probe_rev(mid)
                if mid_res["verdict"] == "good":
                    lo = mid
                else:
                    hi = mid
            culprit = hi

        culprit_step = cache[culprit]
        expected_class = {
            "panic": "panic",
            "hang": "hang_hlt",
            "corrupt": "corrupt_response",
        }[fault_name]

        exact_match = (
            culprit == bad_rev and culprit_step["classification"] == expected_class
        )
        scenario = {
            "ok": exact_match,
            "fault_mode": fault_name,
            "revisions_total": revisions,
            "expected_bad_rev": bad_rev,
            "culprit_rev": culprit,
            "culprit_classification": culprit_step["classification"],
            "exact_match": exact_match,
            "steps_executed": len(steps),
            "linear_worst_case": revisions,
            "elapsed_ms": int((time.monotonic() - t_start) * 1000),
            "steps": steps,
        }
        log(
            f"  => Pinpointed culprit: rev-{culprit} ({culprit_step['classification']}) "
            f"in {len(steps)}/{revisions} boots ({scenario['elapsed_ms']}ms) "
            f"[exact_match={exact_match}]",
            quiet,
        )
        if not exact_match:
            raise RuntimeError(
                f"Bisect mismatch for {fault_name}: expected rev-{bad_rev} ({expected_class}), "
                f"got rev-{culprit} ({culprit_step['classification']})"
            )
        return scenario
    finally:
        shutil.rmtree(work_root, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Unattended QEMU dual-COM auto-bisect demo using Serial-BMC (SBMC/1)"
    )
    parser.add_argument(
        "--sbmc", help="Path to sbmc binary (auto-detected/built if omitted)"
    )
    parser.add_argument(
        "--fault",
        choices=("panic", "hang", "corrupt", "all"),
        default=None,
        help="Fault class to bisect (default: 'all' unless --bad-rev is set, else 'panic')",
    )
    parser.add_argument(
        "--revisions",
        type=int,
        default=8,
        help="Number of synthetic firmware revisions for single-fault runs (default: 8, >= 3)",
    )
    parser.add_argument(
        "--bad-rev",
        type=int,
        default=None,
        help="First bad revision index 1..revisions-1 (single-fault mode)",
    )
    parser.add_argument(
        "--payload-bytes",
        type=int,
        default=1536,
        help="Payload size transferred over noisy COM2 per tested revision (default: 1536)",
    )
    parser.add_argument(
        "--chunk-size",
        type=int,
        default=192,
        help="SBMC transfer chunk size 1..252 (default: 192)",
    )
    parser.add_argument(
        "--window",
        type=int,
        default=4,
        help="SBMC sliding-window size 1..8 (default: 4)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print only the final structured JSON report to stdout",
    )
    args = parser.parse_args()

    if args.revisions < 3:
        raise SystemExit("--revisions must be >= 3")
    if not (1 <= args.chunk_size <= 252):
        raise SystemExit("--chunk-size must be in 1..252")
    if not (1 <= args.window <= 8):
        raise SystemExit("--window must be in 1..8")
    if not (64 <= args.payload_bytes <= 16384):
        raise SystemExit("--payload-bytes must be in 64..16384")

    fault = args.fault
    if fault is None:
        fault = "panic" if args.bad_rev is not None else "all"

    quiet = args.json
    sbmc = find_or_build_sbmc(args.sbmc, quiet)
    payload = build_stress_payload(args.payload_bytes)

    if fault == "all":
        t0 = time.monotonic()
        scenarios = []
        for f_name, n_revs, bad_r in DEFAULT_SUITE_SPECS:
            scenarios.append(
                run_bisect_scenario(
                    sbmc=sbmc,
                    revisions=n_revs,
                    bad_rev=bad_r,
                    fault_name=f_name,
                    payload=payload,
                    chunk_size=args.chunk_size,
                    window=args.window,
                    quiet=quiet,
                )
            )
        summary: dict[str, Any] = {
            "ok": all(s["ok"] for s in scenarios),
            "mode": "all",
            "sbmc": str(sbmc),
            "payload_bytes": len(payload),
            "chunk_size": args.chunk_size,
            "window": args.window,
            "total_elapsed_ms": int((time.monotonic() - t0) * 1000),
            "scenarios": scenarios,
        }
    else:
        bad_rev = (
            args.bad_rev
            if args.bad_rev is not None
            else (5 if args.revisions >= 6 else args.revisions // 2)
        )
        if not (1 <= bad_rev < args.revisions):
            raise SystemExit(f"--bad-rev must be in 1..{args.revisions - 1}")
        scenario = run_bisect_scenario(
            sbmc=sbmc,
            revisions=args.revisions,
            bad_rev=bad_rev,
            fault_name=fault,
            payload=payload,
            chunk_size=args.chunk_size,
            window=args.window,
            quiet=quiet,
        )
        summary = {
            "sbmc": str(sbmc),
            "payload_bytes": len(payload),
            "chunk_size": args.chunk_size,
            "window": args.window,
            **scenario,
        }

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        log("\nALL AUTO-BISECT CHECKS PASSED cleanly on live QEMU dual-COM + QMP!", quiet)
        log(json.dumps(summary, indent=2), quiet)
    return 0 if summary.get("ok") else 1


if __name__ == "__main__":
    raise SystemExit(main())
