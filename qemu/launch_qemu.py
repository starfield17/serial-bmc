#!/home/gray/.conda/envs/Lab/bin/python
"""Manage a live QEMU dual-serial + QMP instance running the bare-metal SBMC/1 guest."""

from __future__ import annotations

import argparse
import json
import os
import signal
import socket
import subprocess
import sys
import time
from pathlib import Path

QEMU_DIR = Path(__file__).resolve().parent
DEFAULT_KERNEL = QEMU_DIR / "build" / "guest.elf"
DEFAULT_RUN_DIR = Path("/tmp/sbmc-qemu")


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def qmp_quit(qmp_path: Path, timeout: float = 1.5) -> bool:
    if not qmp_path.exists():
        return False
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(str(qmp_path))
            s.recv(4096)
            s.sendall(b'{"execute":"qmp_capabilities"}\r\n')
            s.recv(4096)
            s.sendall(b'{"execute":"quit"}\r\n')
            s.recv(4096)
        return True
    except OSError:
        return False


def wait_for_sockets(paths: list[Path], timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if all(p.exists() for p in paths):
            return True
        time.sleep(0.05)
    return False


def wait_for_qmp_ready(qmp_path: Path, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if qmp_path.exists():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                    s.settimeout(1.0)
                    s.connect(str(qmp_path))
                    data = s.recv(4096)
                    if b'"QMP"' in data:
                        return True
            except OSError:
                pass
        time.sleep(0.05)
    return False


def ensure_kernel(kernel: Path, no_build: bool) -> None:
    if kernel.exists():
        return
    if no_build:
        raise SystemExit(f"Kernel not found: {kernel} (pass without --no-build or run `make -C {QEMU_DIR}`)")
    subprocess.run(["make", "-C", str(QEMU_DIR)], check=True)
    if not kernel.exists():
        raise SystemExit(f"Build succeeded but kernel missing: {kernel}")


def cmd_start(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).resolve()
    kernel = Path(args.kernel).resolve()
    ensure_kernel(kernel, args.no_build)
    run_dir.mkdir(parents=True, exist_ok=True)

    pid_file = run_dir / "qemu.pid"
    uart0 = run_dir / "uart0.sock"
    uart1 = run_dir / "uart1.sock"
    qmp = run_dir / "qmp.sock"
    log_file = run_dir / "qemu.stderr.log"

    if pid_file.exists():
        try:
            old_pid = int(pid_file.read_text().strip())
        except ValueError:
            old_pid = -1
        if old_pid > 0 and pid_alive(old_pid):
            if not args.replace:
                print(json.dumps({
                    "ok": False,
                    "error": f"QEMU already running with pid {old_pid} in {run_dir} (use `stop` or `--replace`)",
                }))
                return 1
            cmd_stop(argparse.Namespace(run_dir=str(run_dir), quiet=True))

    for sock in (uart0, uart1, qmp):
        if sock.exists():
            sock.unlink()

    qemu_cmd = [
        args.qemu_bin,
        "-machine", "pc",
        "-m", "16M",
        "-nic", "none",
        "-nographic",
        "-monitor", "none",
        "-kernel", str(kernel),
        "-serial", f"unix:{uart0},server=on,wait=off",
        "-serial", f"unix:{uart1},server=on,wait=off",
        "-qmp", f"unix:{qmp},server=on,wait=off",
    ]

    if args.foreground:
        print(f"Launching QEMU foreground in {run_dir}...", file=sys.stderr)
        print(f"  SBMC_CONSOLE=unix:{uart0}", file=sys.stderr)
        print(f"  SBMC_CTRL=unix:{uart1}", file=sys.stderr)
        print(f"  SBMC_QMP=unix:{qmp}", file=sys.stderr)
        return subprocess.call(qemu_cmd)

    with open(log_file, "wb") as err_fp:
        proc = subprocess.Popen(
            qemu_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=err_fp,
            start_new_session=True,
        )

    if not wait_for_sockets([uart0, uart1, qmp], timeout=5.0) or not wait_for_qmp_ready(qmp, timeout=5.0):
        proc.terminate()
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
        stderr_txt = log_file.read_text(errors="replace").strip()
        print(json.dumps({
            "ok": False,
            "error": f"QEMU failed to expose sockets/QMP: {stderr_txt}",
        }))
        return 1

    # Give SeaBIOS + Multiboot guest a brief moment to complete initial boot
    time.sleep(0.25)

    pid_file.write_text(f"{proc.pid}\n")
    env_file = run_dir / "env.sh"
    env_file.write_text(
        f"export SBMC_CONSOLE='unix:{uart0}'\n"
        f"export SBMC_CTRL='unix:{uart1}'\n"
        f"export SBMC_QMP='unix:{qmp}'\n"
    )

    info = {
        "ok": True,
        "pid": proc.pid,
        "run_dir": str(run_dir),
        "kernel": str(kernel),
        "console": f"unix:{uart0}",
        "ctrl": f"unix:{uart1}",
        "qmp": f"unix:{qmp}",
        "env_file": str(env_file),
    }
    if args.shell:
        print(f"export SBMC_CONSOLE='unix:{uart0}'")
        print(f"export SBMC_CTRL='unix:{uart1}'")
        print(f"export SBMC_QMP='unix:{qmp}'")
    else:
        print(json.dumps(info, indent=2))
    return 0


def cmd_stop(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).resolve()
    pid_file = run_dir / "qemu.pid"
    qmp = run_dir / "qmp.sock"
    uart0 = run_dir / "uart0.sock"
    uart1 = run_dir / "uart1.sock"

    stopped = False
    pid = None
    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
        except ValueError:
            pid = None

    if qmp.exists():
        qmp_quit(qmp)

    if pid and pid_alive(pid):
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and pid_alive(pid):
            time.sleep(0.05)
        if pid_alive(pid):
            try:
                os.kill(pid, signal.SIGTERM)
            except OSError:
                pass
            time.sleep(0.2)
        if pid_alive(pid):
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
        stopped = True

    for p in (pid_file, uart0, uart1, qmp):
        if p.exists():
            try:
                p.unlink()
            except OSError:
                pass

    if not getattr(args, "quiet", False):
        print(json.dumps({"ok": True, "stopped": stopped, "pid": pid, "run_dir": str(run_dir)}))
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).resolve()
    pid_file = run_dir / "qemu.pid"
    uart0 = run_dir / "uart0.sock"
    uart1 = run_dir / "uart1.sock"
    qmp = run_dir / "qmp.sock"

    pid = None
    running = False
    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
            running = pid_alive(pid)
        except ValueError:
            pid = None

    print(json.dumps({
        "ok": True,
        "running": running,
        "pid": pid,
        "run_dir": str(run_dir),
        "console": f"unix:{uart0}",
        "ctrl": f"unix:{uart1}",
        "qmp": f"unix:{qmp}",
        "sockets_present": all(p.exists() for p in (uart0, uart1, qmp)),
    }, indent=2))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="QEMU dual-serial + QMP launcher for Serial-BMC")
    sub = parser.add_subparsers(dest="action", required=True)

    p_start = sub.add_parser("start", help="Build (if needed) and launch QEMU dual-serial guest")
    p_start.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Directory for unix sockets and pidfile")
    p_start.add_argument("--kernel", default=str(DEFAULT_KERNEL), help="Path to Multiboot guest.elf")
    p_start.add_argument("--qemu-bin", default="qemu-system-x86_64", help="QEMU binary")
    p_start.add_argument("--no-build", action="store_true", help="Do not invoke make if kernel is missing")
    p_start.add_argument("--replace", action="store_true", help="Stop an existing instance in --run-dir first")
    p_start.add_argument("--foreground", action="store_true", help="Run QEMU in foreground")
    p_start.add_argument("--shell", action="store_true", help="Print shell export commands instead of JSON")
    p_start.set_defaults(func=cmd_start)

    p_stop = sub.add_parser("stop", help="Stop QEMU instance in --run-dir")
    p_stop.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Directory containing qemu.pid and sockets")
    p_stop.set_defaults(func=cmd_stop)

    p_status = sub.add_parser("status", help="Check QEMU instance status in --run-dir")
    p_status.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Directory containing qemu.pid and sockets")
    p_status.set_defaults(func=cmd_status)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
