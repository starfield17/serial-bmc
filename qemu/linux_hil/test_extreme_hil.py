#!/usr/bin/env python3
"""Offline extreme HIL test suite for any cloud-init Linux QEMU guest + Serial-BMC (SBMC/1).

Runs completely offline using local Unix sockets and virtual PTY null-modem
cables (NEVER touches /dev/ttyACM* hardware devices):

  1. Virgin Linux `sbmc inject`:
     - Boots the cloud-init Linux image with `--virgin` (no pre-installed responder).
     - Proves `ctrl.sock` has no active responder before injection.
     - Injects `target-c99/sbmc_target_tty` over raw serial console (`ttyS0`)
       via `sbmc inject --mode bin --user sbmc --password sbmc --enable-exec`.
     - Immediately verifies `sh uname -a` and 4 KiB binary `put --verify` + `get`
       over `ctrl.sock` (COM2 / `/dev/ttyS1`), plus checks `--mode src`.

  2. Extreme Mid-Transfer Disconnect & Re-enumeration Recovery:
     - Wires host `sbmc` <-> `<host-by-id>` <-> 115200 bps virtual null-modem
       <-> `<qemu-by-id>` <-> `serial_proxy.py` <-> QEMU `ctrl.sock` <-> Linux
       guest `/dev/ttyS1`.
     - Subtest 2a (Host-side USB unplug & re-enumeration): forcibly kills the
       host-side PTY and unlinks `<host-by-id>` for 800 ms mid-transfer, then
       re-enumerates at a strictly DIFFERENT `/dev/pts/M` path.
     - Subtest 2b (QEMU-side USB unplug & re-enumeration): forcibly kills the
       QEMU-side PTY and unlinks `<qemu-by-id>` for 800 ms mid-transfer, then
       re-enumerates at a strictly DIFFERENT `/dev/pts/K` path (testing
       `serial_proxy.py` recovery without dropping QEMU).
     - Subtest 2c (QEMU QMP `chardev-change` blackout): swaps QEMU's `ctrl`
       chardev to `null` for 800 ms mid-transfer via `chardev-blackout`, then
       restores `ctrl.sock` (testing QMP + `serial_proxy.py` + `sbmc` ARQ).
     - Verifies every transfer finishes with `ok: true`, `verified: true`, and
       byte-exact SHA-256 readback.
"""

from __future__ import annotations

import argparse
import errno
import hashlib
import json
import os
import pty
import select
import shutil
import subprocess
import sys
import termios
import threading
import time
from pathlib import Path

HIL_DIR = Path(__file__).resolve().parent
REPO_ROOT = HIL_DIR.parent.parent
LAUNCHER = HIL_DIR / "launch_linux_hil.py"
DEFAULT_SBMC = REPO_ROOT / "target" / "release" / "sbmc"
DEFAULT_PAYLOAD_BIN = REPO_ROOT / "target-c99" / "sbmc_target_tty"
DEFAULT_SRC_DIR = REPO_ROOT / "target-c99"
ENV_BASE_IMAGE = "SBMC_GUEST_IMG"


def resolve_base_image(explicit: str | None) -> Path:
    raw = (explicit or os.environ.get(ENV_BASE_IMAGE, "")).strip()
    if not raw:
        raise SystemExit(
            f"Linux cloud image path is required: pass --base-image /path/to/linux-cloudimg.qcow2 "
            f"or set {ENV_BASE_IMAGE}=/path/to/linux-cloudimg.qcow2 "
            f"(e.g. {ENV_BASE_IMAGE}=/path/to/linux-cloudimg.qcow2 make test-hil-offline)."
        )
    path = Path(raw).expanduser().resolve()
    if not path.is_file():
        raise SystemExit(
            f"Guest base image not found: {path} "
            f"(pass a valid cloud-init image via --base-image or {ENV_BASE_IMAGE})"
        )
    return path


def make_raw_pty() -> tuple[int, int, str]:
    master, slave = pty.openpty()
    attrs = termios.tcgetattr(slave)
    attrs[0] = 0
    attrs[1] = 0
    attrs[2] = (attrs[2] & ~(termios.CSIZE | termios.PARENB | termios.CSTOPB | termios.HUPCL)) | termios.CS8 | termios.CREAD | termios.CLOCAL
    attrs[3] = 0
    termios.tcsetattr(slave, termios.TCSANOW, attrs)
    os.set_blocking(master, False)
    return master, slave, os.ttyname(slave)


def run_json(cmd: list[str], timeout: float = 60.0, allow_fail: bool = False) -> tuple[int, dict[str, object], str]:
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    out = res.stdout.strip()
    data: dict[str, object] = {}
    if out:
        try:
            parsed = json.loads(out)
            if isinstance(parsed, dict):
                data = parsed
        except json.JSONDecodeError:
            for line in reversed(out.splitlines()):
                line = line.strip()
                if line.startswith("{"):
                    try:
                        parsed = json.loads(line)
                        if isinstance(parsed, dict):
                            data = parsed
                            break
                    except json.JSONDecodeError:
                        pass
    if res.returncode != 0 and not allow_fail:
        raise RuntimeError(
            f"Command failed (rc={res.returncode}): {' '.join(cmd)}\n"
            f"STDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}"
        )
    return res.returncode, data, res.stderr


def make_binary_payload(path: Path, size: int) -> str:
    # Guaranteed coverage of 0x00, 0x11 (XON), 0x13 (XOFF), 0xFF and all 256 byte values
    header = bytes(range(256))
    body = os.urandom(max(0, size - len(header)))
    data = (header + body)[:size]
    path.write_bytes(data)
    return hashlib.sha256(data).hexdigest()


class VirtualNullModem:
    """Rate-limited (115200 bps) dual-PTY cable supporting independent unplug/re-enum on either side."""

    def __init__(self, host_link: Path, qemu_link: Path, bytes_per_sec: float = 11500.0) -> None:
        self.host_link = host_link
        self.qemu_link = qemu_link
        self.bytes_per_sec = bytes_per_sec

        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

        self.host_master: int | None = None
        self.host_slave: int | None = None
        self.host_pts: str | None = None

        self.qemu_master: int | None = None
        self.qemu_slave: int | None = None
        self.qemu_pts: str | None = None

        self.bytes_host_to_qemu = 0
        self.bytes_qemu_to_host = 0

        self._attach_side("host")
        self._attach_side("qemu")

    def _attach_side(self, side: str, hold_old_pts: str | None = None) -> str:
        dummy_pair: tuple[int, int] | None = None
        m, s, name = make_raw_pty()
        if hold_old_pts and name == hold_old_pts:
            dummy_pair = (m, s)
            m, s, name = make_raw_pty()
        if dummy_pair is not None:
            os.close(dummy_pair[0])
            os.close(dummy_pair[1])

        link = self.host_link if side == "host" else self.qemu_link
        if link.exists() or link.is_symlink():
            link.unlink()
        os.symlink(name, link)

        with self._lock:
            if side == "host":
                self.host_master, self.host_slave, self.host_pts = m, s, name
            else:
                self.qemu_master, self.qemu_slave, self.qemu_pts = m, s, name
        return name

    def unplug_side(self, side: str) -> str | None:
        link = self.host_link if side == "host" else self.qemu_link
        with self._lock:
            if side == "host":
                m, s, old_pts = self.host_master, self.host_slave, self.host_pts
                self.host_master = self.host_slave = None
            else:
                m, s, old_pts = self.qemu_master, self.qemu_slave, self.qemu_pts
                self.qemu_master = self.qemu_slave = None
        if link.exists() or link.is_symlink():
            link.unlink()
        for fd in (m, s):
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
        return old_pts

    def replug_side(self, side: str, old_pts: str | None = None) -> str:
        return self._attach_side(side, hold_old_pts=old_pts)

    def reset_counters(self) -> None:
        with self._lock:
            self.bytes_host_to_qemu = 0
            self.bytes_qemu_to_host = 0

    def start(self) -> None:
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=3.0)
        self.unplug_side("host")
        self.unplug_side("qemu")

    def _loop(self) -> None:
        chunk_cap = max(64, int(self.bytes_per_sec * 0.01))
        while not self._stop.is_set():
            with self._lock:
                hm = self.host_master
                qm = self.qemu_master
            fds = [fd for fd in (hm, qm) if fd is not None]
            if not fds:
                time.sleep(0.02)
                continue
            try:
                rlist, _, _ = select.select(fds, [], [], 0.01)
            except (OSError, ValueError):
                time.sleep(0.01)
                continue
            moved = False
            for fd in rlist:
                try:
                    data = os.read(fd, chunk_cap)
                except OSError as exc:
                    if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                        continue
                    data = b""
                if not data:
                    continue
                with self._lock:
                    dst = self.qemu_master if fd == self.host_master else self.host_master
                if dst is not None:
                    try:
                        off = 0
                        while off < len(data):
                            n = os.write(dst, data[off:])
                            if n <= 0:
                                break
                            off += n
                        with self._lock:
                            if fd == self.host_master:
                                self.bytes_host_to_qemu += off
                            else:
                                self.bytes_qemu_to_host += off
                        moved = True
                    except OSError:
                        pass
            if moved:
                time.sleep(0.01)


def test_virgin_inject(
    sbmc: Path,
    base_image: Path,
    hostname: str,
    user: str,
    password: str,
    work_dir: Path,
) -> dict[str, object]:
    run_dir = work_dir / "virgin-vm"
    results: dict[str, object] = {}
    try:
        print("\n=== TEST 1: Virgin Linux Guest `sbmc inject` ===")
        t0 = time.monotonic()
        _, start_info, _ = run_json([
            sys.executable, str(LAUNCHER), "start",
            "--base-image", str(base_image),
            "--hostname", hostname,
            "--user", user,
            "--password", password,
            "--virgin", "--ctrl-mode", "unix",
            "--run-dir", str(run_dir),
            "--wait-ready", "--replace",
        ], timeout=90.0)
        assert start_info.get("ok") is True and start_info.get("virgin") is True
        boot_s = round(time.monotonic() - t0, 2)
        print(f"  [1.1] Virgin Linux guest booted in {boot_s}s (hostname={hostname}, guest_ready=true)")

        ctrl_ep = f"unix:{run_dir / 'ctrl.sock'}"
        console_ep = f"unix:{run_dir / 'console.sock'}"
        qmp_ep = f"unix:{run_dir / 'qmp.sock'}"

        # Prove COM2 has NO responder before injection
        rc_pre, pre_probe, _ = run_json([
            str(sbmc), "--json", "probe", "--ctrl", ctrl_ep, "--retries", "1", "--timeout-ms", "400",
        ], timeout=10.0, allow_fail=True)
        assert rc_pre != 0 or pre_probe.get("ok") is False, f"Expected virgin COM2 silent, got: {pre_probe}"
        print("  [1.2] Verified virgin COM2 (/dev/ttyS1) has NO pre-installed responder")

        # Inject target-c99/sbmc_target_tty over raw serial console (/dev/ttyS0)
        _, inject_info, _ = run_json([
            str(sbmc), "--json", "inject",
            "--console", console_ep,
            "--user", user,
            "--password", password,
            "--mode", "bin",
            "--payload", str(DEFAULT_PAYLOAD_BIN),
            "--remote-bin", "/tmp/sbmc-responder",
            "--target-serial", "/dev/ttyS1",
            "--baud", "115200",
            "--enable-exec",
            "--timeout-ms", "45000",
        ], timeout=60.0)
        assert inject_info.get("ok") is True, f"inject failed: {inject_info}"
        print(
            f"  [1.3] `sbmc inject --mode bin` succeeded: pid={inject_info.get('pid')} "
            f"bytes_raw={inject_info.get('bytes_raw')} bytes_wire={inject_info.get('bytes_wire')} "
            f"elapsed_ms={inject_info.get('elapsed_ms')}"
        )

        # Immediately verify SBMC/1 health + sh uname -a + 4 KiB put/get over ctrl.sock
        _, health_info, _ = run_json([
            str(sbmc), "--json", "health",
            "--ctrl", ctrl_ep, "--qmp", qmp_ep, "--console", console_ep,
        ], timeout=15.0)
        assert health_info.get("ok") is True and health_info.get("state") == "healthy", f"health failed: {health_info}"

        _, uname_info, _ = run_json([
            str(sbmc), "--json", "send", "--ctrl", ctrl_ep, "--timeout-ms", "15000", "sh uname -a",
        ], timeout=20.0)
        resp_txt = str(uname_info.get("response", ""))
        assert uname_info.get("ok") is True and "Linux " in resp_txt and hostname in resp_txt, f"sh uname failed: {uname_info}"
        print(f"  [1.4] Live `sh uname -a` over injected responder: {resp_txt.strip().splitlines()[-1]}")

        payload_path = work_dir / "virgin_4k.bin"
        readback_path = work_dir / "virgin_4k.readback.bin"
        expected_sha = make_binary_payload(payload_path, 4096)

        _, put_info, _ = run_json([
            str(sbmc), "--json", "put", "--ctrl", ctrl_ep,
            "--name", "virgin_4k.bin", "--chunk-size", "200", "--window", "4", "--verify",
            str(payload_path),
        ], timeout=30.0)
        assert put_info.get("ok") is True and put_info.get("verified") is True
        assert put_info.get("sha256") == expected_sha

        _, get_info, _ = run_json([
            str(sbmc), "--json", "get", "--ctrl", ctrl_ep,
            "--chunk-size", "200", "--window", "4",
            str(readback_path),
        ], timeout=30.0)
        assert get_info.get("ok") is True and get_info.get("verified") is True
        assert readback_path.read_bytes() == payload_path.read_bytes()
        print(f"  [1.5] 4 KiB binary put --verify + get matched byte-for-byte (sha256={expected_sha[:16]}...)")

        # Check whether cc/clang/gcc exists on guest image and test `--mode src` accordingly
        _, cc_check, _ = run_json([
            str(sbmc), "--json", "send", "--ctrl", ctrl_ep, "--timeout-ms", "10000",
            "sh command -v cc || command -v clang || command -v gcc || echo NO_CC",
        ], timeout=15.0)
        has_cc = "NO_CC" not in str(cc_check.get("response", ""))
        rc_src, src_info, _ = run_json([
            str(sbmc), "--json", "inject",
            "--console", console_ep,
            "--mode", "src",
            "--src-dir", str(DEFAULT_SRC_DIR),
            "--remote-bin", "/tmp/sbmc-responder-src",
            "--target-serial", "/dev/ttyS1",
            "--baud", "115200",
            "--timeout-ms", "45000",
        ], timeout=60.0, allow_fail=True)
        if has_cc:
            assert rc_src == 0 and src_info.get("ok") is True, f"Expected --mode src to succeed with cc present: {src_info}"
            src_status = "passed_with_cc"
        else:
            assert rc_src != 0 and src_info.get("ok") is False, f"Expected clean failure without cc, got: {src_info}"
            src_status = f"clean_error_no_cc ({src_info.get('error', '')[:80]})"
        print(f"  [1.6] `--mode src` check: {src_status}")

        results = {
            "ok": True,
            "boot_s": boot_s,
            "inject": inject_info,
            "uname": resp_txt.strip().splitlines()[-1],
            "put_get_sha256": expected_sha,
            "mode_src_check": src_status,
        }
    finally:
        run_json([sys.executable, str(LAUNCHER), "stop", "--run-dir", str(run_dir), "--clean"], allow_fail=True)
    return results


def test_extreme_disconnects(
    sbmc: Path,
    base_image: Path,
    hostname: str,
    user: str,
    password: str,
    work_dir: Path,
) -> dict[str, object]:
    run_dir = work_dir / "disconnect-vm"
    host_link = work_dir / "usb-by-id-host"
    qemu_link = work_dir / "usb-by-id-qemu"
    cable = VirtualNullModem(host_link=host_link, qemu_link=qemu_link, bytes_per_sec=11500.0)
    cable.start()
    results: dict[str, object] = {}

    try:
        print("\n=== TEST 2: Extreme Mid-Transfer Disconnect & Re-enumeration Recovery ===")
        _, start_info, _ = run_json([
            sys.executable, str(LAUNCHER), "start",
            "--base-image", str(base_image),
            "--hostname", hostname,
            "--user", user,
            "--password", password,
            "--ctrl-mode", "serial",
            "--ctrl-device", str(qemu_link),
            "--serial-proxy",
            "--host-ctrl", f"serial:{host_link}@115200",
            "--run-dir", str(run_dir),
            "--wait-ready", "--replace",
        ], timeout=90.0)
        assert start_info.get("ok") is True and start_info.get("serial_proxy") is True
        print(f"  [2.0] Linux guest VM + serial_proxy.py ready (host={cable.host_pts}, qemu={cable.qemu_pts})")

        ctrl_ep = f"serial:{host_link}@115200"

        _, h0, _ = run_json([
            str(sbmc), "--json", "health",
            "--ctrl", ctrl_ep,
            "--qmp", f"unix:{run_dir / 'qmp.sock'}",
            "--console", f"unix:{run_dir / 'console.sock'}",
        ], timeout=15.0)
        assert h0.get("ok") is True and h0.get("state") == "healthy", f"baseline health failed: {h0}"

        def run_faulted_put(label: str, size: int, trigger_fn) -> dict[str, object]:
            payload = work_dir / f"{label}.bin"
            readback = work_dir / f"{label}.readback.bin"
            expected_sha = make_binary_payload(payload, size)
            cable.reset_counters()

            fault_info: dict[str, object] = {}
            fault_err: list[str] = []

            def fault_worker() -> None:
                try:
                    deadline = time.monotonic() + 15.0
                    while time.monotonic() < deadline:
                        if cable.bytes_host_to_qemu >= 2048:
                            break
                        time.sleep(0.02)
                    else:
                        fault_err.append("Never reached 2048 B forwarded before fault trigger")
                        return
                    fault_info.update(trigger_fn())
                except Exception as exc:
                    fault_err.append(str(exc))

            t = threading.Thread(target=fault_worker, daemon=True)
            t.start()
            _, put_res, _ = run_json([
                str(sbmc), "--json", "put",
                "--ctrl", ctrl_ep,
                "--reconnect-ms", "8000",
                "--name", f"{label}.bin",
                "--chunk-size", "200",
                "--window", "4",
                "--verify",
                str(payload),
            ], timeout=45.0)
            t.join(timeout=10.0)
            assert not fault_err, f"Fault injection error in {label}: {fault_err}"
            assert put_res.get("ok") is True and put_res.get("verified") is True, f"{label} put failed: {put_res}"
            assert put_res.get("sha256") == expected_sha

            _, get_res, _ = run_json([
                str(sbmc), "--json", "get",
                "--ctrl", ctrl_ep,
                "--reconnect-ms", "8000",
                "--chunk-size", "200",
                "--window", "4",
                str(readback),
            ], timeout=45.0)
            assert get_res.get("ok") is True and get_res.get("verified") is True
            assert readback.read_bytes() == payload.read_bytes()
            return {
                "ok": True,
                "bytes": size,
                "sha256": expected_sha,
                "put_elapsed_ms": put_res.get("elapsed_ms"),
                "put_retries": put_res.get("retries"),
                "put_reconnects": put_res.get("reconnects"),
                "fault": fault_info,
            }

        def trigger_host_unplug() -> dict[str, object]:
            old_pts = cable.unplug_side("host")
            time.sleep(0.8)
            new_pts = cable.replug_side("host", old_pts=old_pts)
            return {"type": "host_usb_reenum", "old_pts": old_pts, "new_pts": new_pts, "blackout_ms": 800}

        res_2a = run_faulted_put("host_reenum_12k", 12288, trigger_host_unplug)
        assert res_2a["fault"]["old_pts"] != res_2a["fault"]["new_pts"], f"Expected distinct pts: {res_2a['fault']}"
        print(
            f"  [2a] Host USB unplug/re-enum ({res_2a['fault']['old_pts']} -> {res_2a['fault']['new_pts']}, 800ms): "
            f"PASS (retries={res_2a['put_retries']}, reconnects={res_2a['put_reconnects']}, elapsed={res_2a['put_elapsed_ms']}ms)"
        )

        def trigger_qemu_unplug() -> dict[str, object]:
            old_pts = cable.unplug_side("qemu")
            time.sleep(0.8)
            new_pts = cable.replug_side("qemu", old_pts=old_pts)
            return {"type": "qemu_usb_reenum", "old_pts": old_pts, "new_pts": new_pts, "blackout_ms": 800}

        res_2b = run_faulted_put("qemu_reenum_12k", 12288, trigger_qemu_unplug)
        assert res_2b["fault"]["old_pts"] != res_2b["fault"]["new_pts"], f"Expected distinct pts: {res_2b['fault']}"
        print(
            f"  [2b] QEMU-side USB unplug/re-enum via serial_proxy ({res_2b['fault']['old_pts']} -> {res_2b['fault']['new_pts']}, 800ms): "
            f"PASS (retries={res_2b['put_retries']}, elapsed={res_2b['put_elapsed_ms']}ms)"
        )

        def trigger_qmp_blackout() -> dict[str, object]:
            _, blk, _ = run_json([
                sys.executable, str(LAUNCHER), "chardev-blackout",
                "--run-dir", str(run_dir), "--duration-ms", "800",
            ], timeout=15.0)
            return {"type": "qmp_chardev_change", **blk}

        res_2c = run_faulted_put("qmp_blackout_12k", 12288, trigger_qmp_blackout)
        print(
            f"  [2c] QEMU QMP chardev-change blackout (800ms): "
            f"PASS (retries={res_2c['put_retries']}, elapsed={res_2c['put_elapsed_ms']}ms)"
        )

        _, st_after, _ = run_json([sys.executable, str(LAUNCHER), "status", "--run-dir", str(run_dir)])
        proxy_st = st_after.get("serial_proxy_status") or {}
        print(
            f"  [2.4] serial_proxy stats: serial_reconnects={proxy_st.get('serial_reconnects')}, "
            f"sock_reconnects={proxy_st.get('sock_reconnects')}"
        )

        results = {
            "ok": True,
            "host_usb_reenum": res_2a,
            "qemu_usb_reenum": res_2b,
            "qmp_chardev_blackout": res_2c,
            "serial_proxy_status": proxy_st,
        }
    finally:
        run_json([sys.executable, str(LAUNCHER), "stop", "--run-dir", str(run_dir), "--clean"], allow_fail=True)
        cable.stop()
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description="Offline extreme HIL test suite for Serial-BMC + Linux cloud-image QEMU")
    parser.add_argument("--sbmc", default=str(DEFAULT_SBMC), help="Path to sbmc CLI binary")
    parser.add_argument(
        "--base-image",
        default=None,
        help=f"Read-only cloud-init Linux qcow2/raw base image (required unless {ENV_BASE_IMAGE} is set)",
    )
    parser.add_argument("--hostname", default="sbmc-guest", help="Guest hostname (default: sbmc-guest)")
    parser.add_argument("--user", default="sbmc", help="Guest login username (default: sbmc)")
    parser.add_argument("--password", default="sbmc", help="Guest login password (default: sbmc)")
    parser.add_argument("--work-dir", default="/tmp/sbmc-extreme-hil-test", help="Temporary test working directory")
    parser.add_argument("--json", action="store_true", help="Print final combined summary as JSON")
    args = parser.parse_args()

    base_image = resolve_base_image(args.base_image)
    sbmc = Path(args.sbmc).expanduser().resolve()
    if not sbmc.is_file():
        raise SystemExit(f"sbmc binary not found: {sbmc} (run `cargo build --release`)")

    work_dir = Path(args.work_dir).expanduser().resolve()
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.mkdir(parents=True, exist_ok=True)

    t0 = time.monotonic()
    try:
        r1 = test_virgin_inject(sbmc, base_image, args.hostname, args.user, args.password, work_dir)
        r2 = test_extreme_disconnects(sbmc, base_image, args.hostname, args.user, args.password, work_dir)
        summary = {
            "ok": True,
            "elapsed_s": round(time.monotonic() - t0, 2),
            "test_1_virgin_inject": r1,
            "test_2_extreme_disconnects": r2,
        }
        if args.json:
            print(json.dumps(summary, indent=2))
        else:
            print(f"\nALL EXTREME HIL TESTS PASSED in {summary['elapsed_s']}s")
        return 0
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
