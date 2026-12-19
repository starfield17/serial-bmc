#!/usr/bin/env python3
"""Reconnectable transparent binary bridge between QEMU ctrl.sock and a host serial device.

Bridges a QEMU Unix socket chardev (`ctrl.sock`) to a host physical serial port
(such as `/dev/serial/by-id/...` or `/dev/ttyACM0` or a PTY symlink) with full
8-bit binary transparency and automatic reconnection on BOTH sides:

  - Serial-side unplug / USB re-enumeration (e.g. ttyACM0 -> ttyACM2 behind by-id):
    detects EIO/ENXIO/ENODEV/POLLHUP/POLLERR/EOF or symlink target change, closes
    the dead fd, polls until the path reappears, re-applies raw 8N1 -HUPCL termios,
    and resumes forwarding without dropping QEMU's chardev.
  - QEMU-side QMP `chardev-change` blackout (`ctrl` -> `null` -> `socket`):
    detects Unix socket EOF/disconnect, keeps the host serial port open/healthy,
    and reconnects to `ctrl.sock` automatically once QEMU re-exposes it.
"""

from __future__ import annotations

import argparse
import errno
import json
import os
import select
import signal
import socket
import stat
import sys
import termios
import time
from pathlib import Path

BAUD_MAP = {
    9600: termios.B9600,
    19200: termios.B19200,
    38400: termios.B38400,
    57600: termios.B57600,
    115200: termios.B115200,
    230400: termios.B230400,
    460800: termios.B460800,
    921600: termios.B921600,
}

g_stop = False


def _on_signal(_sig: int, _frame: object) -> None:
    global g_stop
    g_stop = True


def log(msg: str) -> None:
    ts = time.strftime("%H:%M:%S")
    sys.stderr.write(f"[serial-proxy {ts}] {msg}\n")
    sys.stderr.flush()


def open_serial_raw(device: Path, baud: int) -> tuple[int, str]:
    if baud not in BAUD_MAP:
        raise ValueError(f"Unsupported baud rate: {baud}")
    st = os.stat(str(device))
    if not stat.S_ISCHR(st.st_mode):
        raise OSError(errno.ENOTTY, f"Not a character device: {device}")
    resolved = os.path.realpath(str(device))
    fd = os.open(str(device), os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    try:
        attrs = termios.tcgetattr(fd)
        attrs[0] = 0
        attrs[1] = 0
        crtscts = getattr(termios, "CRTSCTS", 0)
        attrs[2] = (
            attrs[2]
            & ~(termios.CSIZE | termios.PARENB | termios.CSTOPB | termios.HUPCL | crtscts)
        ) | termios.CS8 | termios.CREAD | termios.CLOCAL
        attrs[3] = 0
        attrs[4] = BAUD_MAP[baud]
        attrs[5] = BAUD_MAP[baud]
        attrs[6][termios.VMIN] = 0
        attrs[6][termios.VTIME] = 0
        termios.tcsetattr(fd, termios.TCSANOW, attrs)
        termios.tcflush(fd, termios.TCIOFLUSH)
    except Exception:
        os.close(fd)
        raise
    return fd, resolved


def connect_unix(sock_path: Path) -> socket.socket:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(1.0)
    try:
        s.connect(str(sock_path))
        s.setblocking(False)
    except Exception:
        s.close()
        raise
    return s


def write_status(status_file: Path | None, state: dict[str, object]) -> None:
    if status_file is None:
        return
    try:
        tmp = status_file.with_suffix(".tmp")
        tmp.write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
        os.replace(tmp, status_file)
    except OSError:
        pass


def run_proxy(
    sock_path: Path,
    device_path: Path,
    baud: int,
    poll_ms: int,
    pid_file: Path | None,
    status_file: Path | None,
) -> int:
    if pid_file is not None:
        pid_file.write_text(f"{os.getpid()}\n", encoding="utf-8")

    serial_fd: int | None = None
    serial_resolved: str | None = None
    unix_sock: socket.socket | None = None

    buf_to_serial = bytearray()
    buf_to_sock = bytearray()
    max_buf = 65536

    serial_connects = 0
    sock_connects = 0
    bytes_to_serial = 0
    bytes_to_sock = 0

    poll_s = max(0.01, poll_ms / 1000.0)
    last_serial_try = 0.0
    last_sock_try = 0.0
    last_path_check = 0.0
    last_status_flush = 0.0

    def snapshot() -> dict[str, object]:
        return {
            "pid": os.getpid(),
            "sock_path": str(sock_path),
            "device": str(device_path),
            "resolved_device": serial_resolved,
            "baud": baud,
            "serial_connected": serial_fd is not None,
            "sock_connected": unix_sock is not None,
            "serial_reconnects": max(0, serial_connects - 1),
            "sock_reconnects": max(0, sock_connects - 1),
            "bytes_to_serial": bytes_to_serial,
            "bytes_to_sock": bytes_to_sock,
        }

    def close_serial(reason: str) -> None:
        nonlocal serial_fd, serial_resolved
        if serial_fd is not None:
            log(f"serial disconnected ({reason}); waiting for {device_path}")
            try:
                os.close(serial_fd)
            except OSError:
                pass
            serial_fd = None
            serial_resolved = None
            buf_to_serial.clear()
            write_status(status_file, snapshot())

    def close_sock(reason: str) -> None:
        nonlocal unix_sock
        if unix_sock is not None:
            log(f"ctrl.sock disconnected ({reason}); waiting for {sock_path}")
            try:
                unix_sock.close()
            except OSError:
                pass
            unix_sock = None
            buf_to_sock.clear()
            write_status(status_file, snapshot())

    log(f"starting bridge {sock_path} <-> {device_path} @ {baud}")
    write_status(status_file, snapshot())

    try:
        while not g_stop:
            now = time.monotonic()

            # Periodically detect vanished or repointed serial device / by-id symlink
            if serial_fd is not None and (now - last_path_check) >= 0.2:
                last_path_check = now
                if not device_path.exists():
                    close_serial("path vanished")
                else:
                    cur_real = os.path.realpath(str(device_path))
                    if serial_resolved and cur_real != serial_resolved:
                        close_serial(f"target changed {serial_resolved} -> {cur_real}")

            # Reconnect serial device when down
            if serial_fd is None and (now - last_serial_try) >= poll_s:
                last_serial_try = now
                if device_path.exists():
                    try:
                        serial_fd, serial_resolved = open_serial_raw(device_path, baud)
                        serial_connects += 1
                        buf_to_serial.clear()
                        log(f"serial connected: {device_path} -> {serial_resolved} (connect #{serial_connects})")
                        write_status(status_file, snapshot())
                    except OSError:
                        serial_fd = None
                        serial_resolved = None

            # Reconnect QEMU ctrl.sock when down
            if unix_sock is None and (now - last_sock_try) >= poll_s:
                last_sock_try = now
                if sock_path.exists():
                    try:
                        unix_sock = connect_unix(sock_path)
                        sock_connects += 1
                        buf_to_sock.clear()
                        log(f"ctrl.sock connected: {sock_path} (connect #{sock_connects})")
                        write_status(status_file, snapshot())
                    except OSError:
                        unix_sock = None

            poller = select.poll()
            sock_fd = unix_sock.fileno() if unix_sock is not None else -1

            if serial_fd is not None:
                ev = select.POLLIN | select.POLLERR | select.POLLHUP
                if buf_to_serial:
                    ev |= select.POLLOUT
                poller.register(serial_fd, ev)

            if sock_fd >= 0:
                ev = select.POLLIN | select.POLLERR | select.POLLHUP
                if buf_to_sock:
                    ev |= select.POLLOUT
                poller.register(sock_fd, ev)

            if serial_fd is None and sock_fd < 0:
                time.sleep(poll_s)
                continue

            try:
                events = poller.poll(int(poll_s * 1000))
            except InterruptedError:
                continue

            for fd, revents in events:
                if serial_fd is not None and fd == serial_fd:
                    if revents & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                        close_serial(f"poll flags 0x{revents:x}")
                        continue
                    if revents & select.POLLIN:
                        try:
                            data = os.read(serial_fd, 4096)
                        except BlockingIOError:
                            data = None
                        except OSError as exc:
                            if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                                data = None
                            else:
                                close_serial(f"read errno {exc.errno}")
                                continue
                        if data is not None:
                            if len(data) == 0:
                                close_serial("read EOF")
                                continue
                            if unix_sock is not None:
                                if len(buf_to_sock) + len(data) > max_buf:
                                    del buf_to_sock[: len(buf_to_sock) + len(data) - max_buf]
                                buf_to_sock.extend(data)
                    if serial_fd is not None and (revents & select.POLLOUT) and buf_to_serial:
                        try:
                            written = os.write(serial_fd, buf_to_serial)
                            if written > 0:
                                del buf_to_serial[:written]
                                bytes_to_serial += written
                        except BlockingIOError:
                            pass
                        except OSError as exc:
                            if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                                close_serial(f"write errno {exc.errno}")
                                continue

                elif unix_sock is not None and fd == sock_fd:
                    if revents & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                        close_sock(f"poll flags 0x{revents:x}")
                        continue
                    if revents & select.POLLIN:
                        try:
                            data = unix_sock.recv(4096)
                        except BlockingIOError:
                            data = None
                        except OSError as exc:
                            if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                                data = None
                            else:
                                close_sock(f"recv errno {exc.errno}")
                                continue
                        if data is not None:
                            if len(data) == 0:
                                close_sock("recv EOF")
                                continue
                            if serial_fd is not None:
                                if len(buf_to_serial) + len(data) > max_buf:
                                    del buf_to_serial[: len(buf_to_serial) + len(data) - max_buf]
                                buf_to_serial.extend(data)
                    if unix_sock is not None and (revents & select.POLLOUT) and buf_to_sock:
                        try:
                            sent = unix_sock.send(buf_to_sock)
                            if sent > 0:
                                del buf_to_sock[:sent]
                                bytes_to_sock += sent
                        except BlockingIOError:
                            pass
                        except OSError as exc:
                            if exc.errno not in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                                close_sock(f"send errno {exc.errno}")
                                continue

            if (now - last_status_flush) >= 1.0:
                last_status_flush = now
                write_status(status_file, snapshot())
    finally:
        close_serial("shutdown")
        close_sock("shutdown")
        if pid_file is not None and pid_file.exists():
            try:
                pid_file.unlink()
            except OSError:
                pass
        log("stopped cleanly")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Reconnectable transparent binary bridge between QEMU ctrl.sock and a host serial device",
    )
    parser.add_argument("--sock", required=True, help="QEMU Unix control socket path (ctrl.sock)")
    parser.add_argument("--device", required=True, help="Host serial device or /dev/serial/by-id/... symlink")
    parser.add_argument("--baud", type=int, default=115200, help="Serial baud rate (default: 115200)")
    parser.add_argument("--poll-ms", type=int, default=50, help="Reconnect poll interval in ms (default: 50)")
    parser.add_argument("--pid-file", default=None, help="Optional PID file path")
    parser.add_argument("--status-file", default=None, help="Optional JSON status file path")
    args = parser.parse_args()

    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)

    return run_proxy(
        sock_path=Path(args.sock).expanduser().resolve(),
        device_path=Path(args.device).expanduser(),
        baud=args.baud,
        poll_ms=args.poll_ms,
        pid_file=Path(args.pid_file).expanduser().resolve() if args.pid_file else None,
        status_file=Path(args.status_file).expanduser().resolve() if args.status_file else None,
    )


if __name__ == "__main__":
    raise SystemExit(main())
