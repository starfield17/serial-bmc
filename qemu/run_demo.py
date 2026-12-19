#!/usr/bin/env python3
"""End-to-end live verification demo for Serial-BMC (SBMC/1) on real QEMU dual-serial + QMP."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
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
) -> tuple[int, dict[str, Any]]:
    proc = subprocess.run(
        [str(sbmc), *args],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    stdout = proc.stdout.strip()
    try:
        data = json.loads(stdout) if stdout else {}
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"sbmc {' '.join(args)} returned non-JSON stdout (rc={proc.returncode}): "
            f"stdout={stdout!r} stderr={proc.stderr!r}"
        ) from exc

    if expect_ok and (proc.returncode != 0 or not data.get("ok")):
        raise RuntimeError(
            f"sbmc {' '.join(args)} failed (rc={proc.returncode}): {json.dumps(data)} stderr={proc.stderr.strip()}"
        )
    return proc.returncode, data


def build_stress_payload(size: int = 4096) -> bytes:
    """Build deterministic binary payload exercising COBS 254-byte runs, NULs, and fake SBMC magic."""
    chunks: list[bytes] = []
    # 1. Explicit NUL runs
    chunks.append(b"\x00\x00\x01\x00\x00\x00")
    # 2. >254 consecutive non-zero bytes (COBS 0xFF block boundary stress)
    chunks.append(bytes([0xFF] * 300))
    # 3. Embedded fake SBMC/1 magic and ASCII printk-like strings
    chunks.append(b"SB\x01\x01\x01fake-magic-inside-payload\n[  0.001] klog: embedded\n\x00SB\x01")
    # 4. Deterministic pseudo-random fill up to `size`
    buf = bytearray(b"".join(chunks))
    state = 0x12345678
    while len(buf) < size:
        state = (state * 1103515245 + 12345) & 0x7FFFFFFF
        buf.append((state >> 16) & 0xFF)
    return bytes(buf[:size])


def parse_uptime_ms(resp: str) -> int:
    prefix = "uptime_ms="
    if not resp.startswith(prefix):
        raise RuntimeError(f"Unexpected uptime response: {resp!r}")
    return int(resp[len(prefix):])


def main() -> int:
    parser = argparse.ArgumentParser(description="Run end-to-end Serial-BMC QEMU dual-serial + QMP demo")
    parser.add_argument("--sbmc", help="Path to sbmc binary (auto-detected/built if omitted)")
    parser.add_argument("--json", action="store_true", help="Print only final JSON summary to stdout")
    parser.add_argument("--payload-bytes", type=int, default=4096, help="Payload size in bytes (default: 4096)")
    args = parser.parse_args()

    quiet = args.json
    sbmc = find_or_build_sbmc(args.sbmc, quiet)

    log("[setup] Building bare-metal Multiboot1 guest (`make -C qemu`)...", quiet)
    subprocess.run(["make", "-C", str(QEMU_DIR)], check=True, stdout=subprocess.DEVNULL if quiet else None)

    run_dir = Path(tempfile.mkdtemp(prefix="sbmc-qemu-demo-"))
    summary: dict[str, Any] = {
        "ok": False,
        "sbmc": str(sbmc),
        "run_dir": str(run_dir),
        "stages": {},
    }

    try:
        log(f"[boot] Launching real QEMU dual-serial + QMP VM in {run_dir}...", quiet)
        start_proc = subprocess.run(
            [sys.executable, str(LAUNCH_SCRIPT), "start", "--run-dir", str(run_dir), "--no-build"],
            capture_output=True,
            text=True,
            check=True,
        )
        launch_info = json.loads(start_proc.stdout)
        assert launch_info["ok"], f"QEMU launch failed: {launch_info}"

        env = os.environ.copy()
        env["SBMC_CONSOLE"] = launch_info["console"]
        env["SBMC_CTRL"] = launch_info["ctrl"]
        env["SBMC_QMP"] = launch_info["qmp"]

        # --- Stage 1: Baseline dual-serial + QMP ---
        log("\n[stage 1] Baseline QMP + noisy UART0 console + framed UART1 control...", quiet)
        _, qmp_status = run_sbmc(sbmc, ["qmp", "status"], env)
        assert qmp_status["result"]["running"] is True, f"VM not running: {qmp_status}"

        _, console_out = run_sbmc(sbmc, ["console", "--duration-ms", "500"], env)
        assert console_out["bytes"] > 0, f"Expected live printk logs on UART0: {console_out}"

        _, probe_out = run_sbmc(sbmc, ["probe", "--payload", "boot-check"], env)
        assert probe_out["payload"] == "boot-check", f"Unexpected probe echo: {probe_out}"

        _, info_out = run_sbmc(sbmc, ["send", "info"], env)
        assert "sbmc-qemu-baremetal" in info_out["response"], f"Unexpected banner: {info_out}"

        _, echo_out = run_sbmc(sbmc, ["send", "echo", "hello", "2026", "kermit"], env)
        assert echo_out["response"] == "hello 2026 kermit", f"Unexpected echo: {echo_out}"

        _, up1_out = run_sbmc(sbmc, ["send", "uptime"], env)
        uptime_before = parse_uptime_ms(up1_out["response"])

        summary["stages"]["baseline"] = {
            "qmp_version": qmp_status.get("qmp_version"),
            "console_bytes": console_out["bytes"],
            "probe_rtt_ms": probe_out["rtt_ms"],
            "info": info_out["response"],
            "uptime_ms": uptime_before,
        }
        log(
            f"  OK: QMP v{qmp_status.get('qmp_version')}, UART0={console_out['bytes']}B printk, "
            f"UART1 probe={probe_out['rtt_ms']}ms, banner={info_out['response']!r}",
            quiet,
        )

        # --- Stage 2: Heavy printk noise storm + verified binary transfer ---
        log("\n[stage 2] Heavy printk noise storm + 4KB binary transfer (--put --verify + --get)...", quiet)
        _, noise_cmd = run_sbmc(sbmc, ["send", "noise", "1024"], env)
        assert noise_cmd["response"] == "ok:noise=1024", noise_cmd

        _, storm_on = run_sbmc(sbmc, ["send", "storm", "on"], env)
        assert storm_on["response"] == "ok:storm=on", storm_on

        # Let ambient storm noise build up briefly on UART1
        time.sleep(0.15)
        _, noisy_info = run_sbmc(sbmc, ["send", "--timeout-ms", "250", "--retries", "10", "info"], env)
        assert noisy_info["noise_bytes"] > 0, f"Expected noise_bytes > 0 under storm: {noisy_info}"

        payload = build_stress_payload(args.payload_bytes)
        expected_crc = zlib.crc32(payload) & 0xFFFFFFFF
        expected_sha256 = hashlib.sha256(payload).hexdigest()
        src_path = run_dir / "firmware.bin"
        dst_path = run_dir / "firmware.readback.bin"
        src_path.write_bytes(payload)

        _, put_out = run_sbmc(
            sbmc,
            [
                "transfer",
                "--put", str(src_path),
                "--name", "firmware.bin",
                "--chunk-size", "200",
                "--window", "4",
                "--verify",
                "--timeout-ms", "250",
                "--retries", "10",
            ],
            env,
        )
        assert put_out["bytes"] == len(payload), put_out
        assert put_out["verified"] is True, put_out
        assert put_out.get("sha256") == expected_sha256, put_out
        assert put_out["noise_bytes"] > 0, f"Expected injected noise during transfer: {put_out}"
        assert put_out["bad_frames"] > 0, f"Expected bad_frames recovery during storm: {put_out}"

        _, xfer_info = run_sbmc(sbmc, ["send", "--timeout-ms", "250", "--retries", "10", "xfer-info"], env)
        assert "name=firmware.bin" in xfer_info["response"], xfer_info
        assert f"len={len(payload)}" in xfer_info["response"], xfer_info
        assert f"sha256={expected_sha256}" in xfer_info["response"], xfer_info

        _, get_out = run_sbmc(
            sbmc,
            [
                "transfer",
                "--get", str(dst_path),
                "--chunk-size", "200",
                "--window", "4",
                "--timeout-ms", "250",
                "--retries", "10",
            ],
            env,
        )
        assert get_out.get("sha256") == expected_sha256, get_out
        readback = dst_path.read_bytes()
        assert readback == payload, (
            f"Readback mismatch! src sha256={expected_sha256} "
            f"dst sha256={hashlib.sha256(readback).hexdigest()}"
        )

        _, storm_off = run_sbmc(sbmc, ["send", "--timeout-ms", "250", "--retries", "10", "storm", "off"], env)
        assert storm_off["response"] == "ok:storm=off", storm_off

        summary["stages"]["noisy_transfer"] = {
            "payload_bytes": len(payload),
            "crc32": f"0x{expected_crc:08x}",
            "sha256": expected_sha256,
            "window": put_out.get("window", 1),
            "put_chunks": put_out["chunks"],
            "put_retries": put_out["retries"],
            "put_noise_bytes": put_out["noise_bytes"],
            "put_bad_frames": put_out["bad_frames"],
            "get_noise_bytes": get_out["noise_bytes"],
            "get_bad_frames": get_out["bad_frames"],
            "readback_exact_match": True,
        }
        log(
            f"  OK: {len(payload)}B CRC32=0x{expected_crc:08x} survived storm "
            f"(put: noise={put_out['noise_bytes']}B, bad_frames={put_out['bad_frames']}, retries={put_out['retries']}; "
            f"get: exact byte-for-byte match)",
            quiet,
        )

        # --- Stage 3: Simulated kernel panic + health --recover ---
        log("\n[stage 3] Simulated Kernel Panic -> health detection -> OOB QMP auto-recovery...", quiet)
        _, up_pre_panic = run_sbmc(sbmc, ["send", "uptime"], env)
        uptime_pre_panic = parse_uptime_ms(up_pre_panic["response"])

        _, panic_cmd = run_sbmc(sbmc, ["send", "panic"], env)
        assert panic_cmd["response"] == "ok:panicking", panic_cmd
        time.sleep(0.25)

        _, panic_console = run_sbmc(
            sbmc, ["console", "--duration-ms", "500", "--until", "Kernel panic"], env
        )
        assert panic_console["matched"] is True, f"Expected Kernel panic on UART0: {panic_console}"

        _, degraded_health = run_sbmc(
            sbmc,
            ["health", "--timeout-ms", "200", "--retries", "2", "--console-ms", "350"],
            env,
            expect_ok=False,
        )
        assert degraded_health["state"] == "degraded", f"Expected degraded state: {degraded_health}"
        assert degraded_health["qmp"]["reachable"] is True, degraded_health
        assert degraded_health["ctrl"]["reachable"] is False, degraded_health
        assert degraded_health["console"]["panic_detected"] is True, degraded_health

        _, recovered_health = run_sbmc(
            sbmc,
            [
                "health",
                "--recover",
                "--wait-boot-ms", "5000",
                "--timeout-ms", "250",
                "--retries", "3",
                "--console-ms", "300",
            ],
            env,
        )
        assert recovered_health["recovered"] is True, recovered_health
        assert recovered_health["state"] == "healthy", recovered_health

        _, post_panic_up = run_sbmc(sbmc, ["send", "uptime"], env)
        uptime_post_panic = parse_uptime_ms(post_panic_up["response"])
        assert uptime_post_panic < uptime_pre_panic or uptime_post_panic < 2000, (
            f"Expected uptime reset after QMP system_reset: before={uptime_pre_panic} after={uptime_post_panic}"
        )

        summary["stages"]["panic_recovery"] = {
            "degraded_state": degraded_health["state"],
            "panic_detected": degraded_health["console"]["panic_detected"],
            "recovered": recovered_health["recovered"],
            "recovery_ms": recovered_health["recovery_ms"],
            "uptime_before_ms": uptime_pre_panic,
            "uptime_after_ms": uptime_post_panic,
        }
        log(
            f"  OK: detected panic & degraded link -> QMP system_reset recovered in "
            f"{recovered_health['recovery_ms']}ms (uptime reset {uptime_pre_panic}ms -> {uptime_post_panic}ms)",
            quiet,
        )

        # --- Stage 4: True CPU hang (cli; hlt) + QMP registers inspection + QMP reset ---
        log("\n[stage 4] True CPU Hang (cli; hlt) -> QMP OOB register dump -> QMP reset recovery...", quiet)
        _, hang_cmd = run_sbmc(sbmc, ["send", "hang"], env)
        assert hang_cmd["response"] == "ok:hanging", hang_cmd
        time.sleep(0.15)

        rc_dead, dead_probe = run_sbmc(
            sbmc, ["probe", "--timeout-ms", "150", "--retries", "2"], env, expect_ok=False
        )
        assert rc_dead != 0 and dead_probe.get("ok") is False, f"Expected probe failure while hung: {dead_probe}"

        _, regs_out = run_sbmc(sbmc, ["qmp", "registers"], env)
        regs_text = str(regs_out.get("result", ""))
        assert "EIP=" in regs_text or "RIP=" in regs_text, f"Expected CPU registers dump: {regs_out}"

        _, reset_out = run_sbmc(sbmc, ["qmp", "reset"], env)
        assert reset_out["ok"] is True, reset_out

        time.sleep(0.3)
        _, post_hang_probe = run_sbmc(
            sbmc, ["probe", "--payload", "post-hang-ok", "--timeout-ms", "250", "--retries", "10"], env
        )
        assert post_hang_probe["payload"] == "post-hang-ok", post_hang_probe

        summary["stages"]["hang_qmp_recovery"] = {
            "halted_probe_failed": True,
            "registers_contains_hlt": "HLT=1" in regs_text,
            "post_reset_probe_rtt_ms": post_hang_probe["rtt_ms"],
        }
        log(
            f"  OK: vCPU halted (HLT=1 in QMP registers={('HLT=1' in regs_text)}) -> "
            f"manual QMP reset restored framed link (rtt={post_hang_probe['rtt_ms']}ms)",
            quiet,
        )

        # --- Clean shutdown ---
        _, quit_out = run_sbmc(sbmc, ["qmp", "quit"], env)
        assert quit_out["ok"] is True, quit_out

        summary["ok"] = True
        if args.json:
            print(json.dumps(summary, indent=2))
        else:
            log("\nALL 4 STAGES PASSED cleanly on live QEMU dual-serial + QMP!", quiet)
            log(json.dumps(summary, indent=2), quiet)
        return 0
    finally:
        subprocess.run(
            [sys.executable, str(LAUNCH_SCRIPT), "stop", "--run-dir", str(run_dir)],
            capture_output=True,
        )
        shutil.rmtree(run_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
