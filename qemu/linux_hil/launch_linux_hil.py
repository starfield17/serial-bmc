#!/usr/bin/env python3
"""Launch and manage a distro-agnostic Linux cloud-image QEMU HIL VM for Serial-BMC (SBMC/1).

Works with any NoCloud cloud-init x86_64 Linux cloud image (e.g. Debian, Ubuntu,
Fedora Cloud). Creates a non-destructive qcow2 backing overlay over the read-only
base image and a NoCloud cloud-init seed ISO, wired to dual COM ports + QMP:

  - COM1 (/dev/ttyS0): Linux serial console -> unix:<run_dir>/console.sock
  - COM2 (/dev/ttyS1): SBMC/1 control link  -> unix:<run_dir>/ctrl.sock
                       OR host physical serial device (--ctrl-mode serial,
                       bridged via reconnectable serial_proxy.py by default)
  - QMP (OOB control): QEMU Machine Protocol -> unix:<run_dir>/qmp.sock

Supports both pre-provisioned mode (auto-starting target-c99/sbmc_target_tty on
/dev/ttyS1 with --enable-exec) and --virgin mode (clean Linux guest without any
pre-installed responder, for bootstrapping via `sbmc inject`).
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import sys
import termios
import time
from pathlib import Path

HIL_DIR = Path(__file__).resolve().parent
REPO_ROOT = HIL_DIR.parent.parent
TARGET_C99_DIR = REPO_ROOT / "target-c99"
SERIAL_PROXY_SCRIPT = HIL_DIR / "serial_proxy.py"

ENV_BASE_IMAGE = "SBMC_GUEST_IMG"
ENV_CTRL_DEVICE = "SBMC_CTRL_DEVICE"
DEFAULT_RUN_DIR = Path("/tmp/sbmc-linux-hil")
DEFAULT_HOSTNAME = "sbmc-guest"
DEFAULT_USER = "sbmc"
DEFAULT_PASSWORD = "sbmc"
DEFAULT_BANNER = "sbmc-linux-guest"
DEFAULT_BAUD = 115200
DEFAULT_MEMORY_MB = 1024
DEFAULT_CPUS = 2
DEFAULT_READY_TIMEOUT = 60.0

READY_SENTINEL = "SBMC_RESPONDER_READY"
VIRGIN_READY_SENTINEL = "SBMC_VIRGIN_READY"
FAILED_SENTINEL = "SBMC_RESPONDER_FAILED"

DEFAULT_RESPONDER_BIN = TARGET_C99_DIR / "sbmc_target_tty"

RESPONDER_CANDIDATES = (
    "sbmc_target_tty",
    "sbmc-target-tty",
)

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


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def stop_pid(pid: int | None, timeout: float = 2.0) -> bool:
    if not pid or not pid_alive(pid):
        return False
    try:
        os.kill(pid, signal.SIGTERM)
    except OSError:
        return False
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline and pid_alive(pid):
        time.sleep(0.05)
    if pid_alive(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    return True


def kvm_accessible() -> bool:
    kvm = Path("/dev/kvm")
    return kvm.exists() and os.access(kvm, os.R_OK | os.W_OK)


def qmp_call_sequence(qmp_path: Path, commands: list[dict[str, object]], timeout: float = 3.0) -> list[dict[str, object]]:
    """Open QMP, negotiate capabilities, execute commands, and return JSON replies."""
    responses: list[dict[str, object]] = []
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(str(qmp_path))
        reader = sock.makefile("r", encoding="utf-8", errors="replace")

        def read_reply() -> dict[str, object]:
            while True:
                line = reader.readline()
                if not line:
                    raise OSError("QMP connection closed unexpectedly")
                obj = json.loads(line)
                if "event" in obj:
                    continue
                return obj

        greeting = reader.readline()
        if not greeting or '"QMP"' not in greeting:
            raise OSError(f"Unexpected QMP greeting: {greeting!r}")

        sock.sendall(b'{"execute":"qmp_capabilities"}\r\n')
        cap_resp = read_reply()
        if "error" in cap_resp:
            raise OSError(f"QMP capabilities failed: {cap_resp}")

        for cmd in commands:
            sock.sendall((json.dumps(cmd) + "\r\n").encode("utf-8"))
            resp = read_reply()
            responses.append(resp)
            if "error" in resp:
                raise OSError(f"QMP command {cmd.get('execute')} failed: {resp}")
    return responses


def qmp_quit(qmp_path: Path, timeout: float = 2.0) -> bool:
    if not qmp_path.exists():
        return False
    try:
        qmp_call_sequence(qmp_path, [{"execute": "quit"}], timeout=timeout)
        return True
    except OSError:
        return False


def wait_for_sockets(paths: list[Path], timeout: float = 8.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if all(p.exists() for p in paths):
            return True
        time.sleep(0.05)
    return False


def wait_for_qmp_ready(qmp_path: Path, timeout: float = 8.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if qmp_path.exists():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                    sock.settimeout(1.0)
                    sock.connect(str(qmp_path))
                    data = sock.recv(4096)
                    if b'"QMP"' in data:
                        return True
            except OSError:
                pass
        time.sleep(0.05)
    return False


def check_console_status(console_log: Path, virgin: bool = False) -> tuple[bool, bool]:
    if not console_log.exists():
        return False, False
    try:
        txt = console_log.read_text(errors="replace")
    except OSError:
        return False, False
    if virgin:
        ready = (VIRGIN_READY_SENTINEL in txt) and ("login:" in txt)
        return ready, False
    return (READY_SENTINEL in txt), (FAILED_SENTINEL in txt)


def wait_for_guest_ready(
    proc: subprocess.Popen[bytes],
    console_log: Path,
    timeout: float,
    virgin: bool = False,
) -> tuple[bool, str | None]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return False, f"QEMU exited early with code {proc.returncode}"
        ready, failed = check_console_status(console_log, virgin=virgin)
        if ready:
            return True, None
        if failed:
            return False, f"Guest reported {FAILED_SENTINEL}; check {console_log}"
        time.sleep(0.25)
    sentinel = f"{VIRGIN_READY_SENTINEL} + login:" if virgin else READY_SENTINEL
    return False, f"Timed out after {timeout:.1f}s waiting for {sentinel} in {console_log}"


def resolve_base_image(explicit: str | None) -> Path:
    raw = (explicit or os.environ.get(ENV_BASE_IMAGE, "")).strip()
    if not raw:
        raise SystemExit(
            f"Linux cloud image path is required: pass --base-image /path/to/linux-cloudimg.qcow2 "
            f"or set {ENV_BASE_IMAGE}=/path/to/linux-cloudimg.qcow2."
        )
    path = Path(raw).expanduser().resolve()
    if not path.is_file():
        raise SystemExit(
            f"Guest base image not found: {path} "
            f"(pass a valid cloud-init image via --base-image or {ENV_BASE_IMAGE})"
        )
    return path


def resolve_ctrl_device(explicit: str | None) -> Path:
    raw = (explicit or os.environ.get(ENV_CTRL_DEVICE, "")).strip()
    if not raw:
        raise SystemExit(
            f"--ctrl-mode serial requires an explicit serial device: pass --ctrl-device <path> "
            f"(e.g. /dev/serial/by-id/...) or set {ENV_CTRL_DEVICE}=<path>."
        )
    # Preserve symlink paths like /dev/serial/by-id/... so serial_proxy tracks re-enumeration!
    return Path(raw).expanduser()


def resolve_responder_bin(explicit: str | None, no_build: bool = False) -> Path:
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file():
            raise SystemExit(f"Responder binary not found: {path}")
        return path
    for name in RESPONDER_CANDIDATES:
        candidate = TARGET_C99_DIR / name
        if candidate.is_file():
            return candidate.resolve()
    if not no_build and (TARGET_C99_DIR / "Makefile").is_file():
        res = subprocess.run(
            ["make", "-C", str(TARGET_C99_DIR), "sbmc_target_tty"],
            capture_output=True,
            text=True,
        )
        if res.returncode == 0 and DEFAULT_RESPONDER_BIN.is_file():
            return DEFAULT_RESPONDER_BIN.resolve()
    tried = ", ".join(str(TARGET_C99_DIR / n) for n in RESPONDER_CANDIDATES)
    raise SystemExit(
        f"No target-c99 TTY responder binary found (checked: {tried}). "
        f"Build it with `make -C {TARGET_C99_DIR} sbmc_target_tty` or pass --responder-bin."
    )


def validate_host_serial(device: Path, baud: int) -> None:
    if baud not in BAUD_MAP:
        supported = ", ".join(str(b) for b in sorted(BAUD_MAP))
        raise SystemExit(f"Unsupported baud rate {baud} (supported: {supported})")
    if not device.exists():
        raise SystemExit(f"Host serial device does not exist: {device}")
    mode = device.stat().st_mode
    if not stat.S_ISCHR(mode):
        raise SystemExit(f"Host serial device is not a character device: {device}")
    if not os.access(device, os.R_OK | os.W_OK):
        raise SystemExit(
            f"Host serial device is not read/write accessible: {device} "
            "(check permissions / dialout group)"
        )


def configure_host_serial(device: Path, baud: int) -> None:
    validate_host_serial(device, baud)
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
    finally:
        os.close(fd)


def build_responder_exec_args(
    baud: int,
    banner: str,
    enable_exec: bool,
    override_args: str | None,
) -> str:
    if override_args is not None:
        return override_args.strip()
    parts = ["--serial", "/dev/ttyS1", "--baud", str(baud), "--banner", banner]
    if enable_exec:
        parts.append("--enable-exec")
    return " ".join(shlex.quote(p) for p in parts)


def render_user_data(
    hostname: str,
    user: str,
    password: str,
    responder_exec_args: str | None,
    virgin: bool,
) -> str:
    y_host = json.dumps(hostname)
    y_user = json.dumps(user)
    y_pass = json.dumps(password)

    common_header = f"""#cloud-config
hostname: {y_host}
manage_etc_hosts: true
ssh_pwauth: true
users:
  - name: {y_user}
    plain_text_passwd: {y_pass}
    lock_passwd: false
    groups: [dialout]
    sudo: ALL=(ALL) NOPASSWD:ALL
    shell: /bin/bash
chpasswd:
  expire: false
bootcmd:
  - ln -sf /dev/null /etc/systemd/system/serial-getty@ttyS1.service
  - systemctl mask serial-getty@ttyS1.service || true
  - systemctl stop serial-getty@ttyS1.service || true
"""

    if virgin:
        return common_header + f"""runcmd:
  - |
    set -eu
    ln -sf /dev/null /etc/systemd/system/serial-getty@ttyS1.service
    systemctl mask serial-getty@ttyS1.service || true
    systemctl stop serial-getty@ttyS1.service || true
    if [ -d /etc/default/grub.d ]; then
      printf 'GRUB_CMDLINE_LINUX_DEFAULT="console=tty1 console=ttyS0,115200n8"\\n' > /etc/default/grub.d/60-sbmc-console.cfg
    fi
    echo "[sbmc-hil] virgin Linux guest ready (no responder installed)" > /dev/ttyS0
    echo "{VIRGIN_READY_SENTINEL}" > /dev/ttyS0
"""

    assert responder_exec_args is not None
    exec_line = f"/usr/local/bin/sbmc-responder {responder_exec_args}".strip()
    unit_content = (
        "[Unit]\n"
        "Description=Serial-BMC target-c99 TTY Responder on /dev/ttyS1\n"
        "After=dev-ttyS1.device local-fs.target\n"
        "Wants=dev-ttyS1.device\n"
        "Conflicts=serial-getty@ttyS1.service\n"
        "\n"
        "[Service]\n"
        "Type=simple\n"
        "Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n"
        "WorkingDirectory=/tmp\n"
        "ExecStartPre=/bin/sh -c 'systemctl stop serial-getty@ttyS1.service 2>/dev/null || true'\n"
        f"ExecStart={exec_line}\n"
        "ExecStartPost=-/bin/sh -c 'echo \"[sbmc-hil] sbmc-responder started on /dev/ttyS1\" > /dev/ttyS0'\n"
        "Restart=always\n"
        "RestartSec=0.5\n"
        "StandardOutput=journal\n"
        "StandardError=journal\n"
        "\n"
        "[Install]\n"
        "WantedBy=multi-user.target\n"
    )
    indented_unit = "\n".join(f"      {line}" if line else "" for line in unit_content.splitlines())

    return common_header + f"""write_files:
  - path: /etc/systemd/system/sbmc-responder.service
    permissions: '0644'
    content: |
{indented_unit}
runcmd:
  - |
    set -eu
    ln -sf /dev/null /etc/systemd/system/serial-getty@ttyS1.service
    systemctl mask serial-getty@ttyS1.service || true
    systemctl stop serial-getty@ttyS1.service || true
    if [ -d /etc/default/grub.d ]; then
      printf 'GRUB_CMDLINE_LINUX_DEFAULT="console=tty1 console=ttyS0,115200n8"\\n' > /etc/default/grub.d/60-sbmc-console.cfg
    fi
    mkdir -p /mnt/cidata
    mount -o ro LABEL=CIDATA /mnt/cidata 2>/dev/null || mount -o ro /dev/disk/by-label/CIDATA /mnt/cidata 2>/dev/null || mount -o ro /dev/disk/by-label/cidata /mnt/cidata
    install -m 0755 /mnt/cidata/sbmc-responder /usr/local/bin/sbmc-responder
    umount /mnt/cidata
    rmdir /mnt/cidata
    systemctl daemon-reload
    systemctl enable --now sbmc-responder.service
    sleep 0.3
    if systemctl is-active --quiet sbmc-responder.service; then
      echo "[sbmc-hil] sbmc-responder.service active on /dev/ttyS1" > /dev/ttyS0
      echo "{READY_SENTINEL}" > /dev/ttyS0
    else
      echo "{FAILED_SENTINEL}" > /dev/ttyS0
      journalctl -u sbmc-responder.service --no-pager -n 40 > /dev/ttyS0 2>&1 || true
    fi
"""


def build_seed_iso(
    run_dir: Path,
    hostname: str,
    user: str,
    password: str,
    responder_bin: Path | None,
    responder_exec_args: str | None,
    instance_id: str,
    virgin: bool,
) -> Path:
    seed_dir = run_dir / "seed"
    if seed_dir.exists():
        shutil.rmtree(seed_dir)
    seed_dir.mkdir(parents=True, exist_ok=True)

    (seed_dir / "meta-data").write_text(
        f"instance-id: {instance_id}\nlocal-hostname: {hostname}\n",
        encoding="utf-8",
    )
    net_cfg = (
        "version: 2\n"
        "ethernets:\n"
        "  any:\n"
        "    match:\n"
        '      name: "en*"\n'
        "    dhcp4: true\n"
        "    optional: true\n"
    )
    (seed_dir / "network-config").write_text(net_cfg, encoding="utf-8")
    (seed_dir / "user-data").write_text(
        render_user_data(
            hostname=hostname,
            user=user,
            password=password,
            responder_exec_args=responder_exec_args,
            virgin=virgin,
        ),
        encoding="utf-8",
    )
    if not virgin:
        assert responder_bin is not None
        shutil.copy2(responder_bin, seed_dir / "sbmc-responder")
        os.chmod(seed_dir / "sbmc-responder", 0o755)

    seed_iso = run_dir / "seed.iso"
    if seed_iso.exists():
        seed_iso.unlink()

    xorriso = shutil.which("xorriso")
    genisoimage = shutil.which("genisoimage")
    if xorriso:
        iso_cmd = [
            xorriso,
            "-as", "mkisofs",
            "-output", str(seed_iso),
            "-volid", "CIDATA",
            "-joliet",
            "-rock",
            str(seed_dir),
        ]
    elif genisoimage:
        iso_cmd = [
            genisoimage,
            "-output", str(seed_iso),
            "-volid", "CIDATA",
            "-joliet",
            "-rock",
            str(seed_dir),
        ]
    else:
        raise SystemExit("Neither `xorriso` nor `genisoimage` is available in PATH")

    res = subprocess.run(iso_cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise SystemExit(f"Failed to build {seed_iso}:\n{res.stderr.strip()}")
    return seed_iso


def detect_backing_format(qemu_img: str, base_image: Path) -> str:
    res = subprocess.run(
        [qemu_img, "info", "--output=json", str(base_image)],
        capture_output=True,
        text=True,
    )
    if res.returncode == 0 and res.stdout.strip():
        try:
            fmt = json.loads(res.stdout).get("format")
            if isinstance(fmt, str) and fmt:
                return fmt
        except json.JSONDecodeError:
            pass
    return "qcow2"


def create_overlay(base_image: Path, overlay_path: Path, keep_overlay: bool) -> Path:
    base_resolved = base_image.expanduser().resolve()
    if not base_resolved.is_file():
        raise SystemExit(f"Guest base image not found: {base_resolved}")
    overlay_resolved = overlay_path.resolve()
    if overlay_resolved == base_resolved:
        raise SystemExit("Refusing to write overlay over the read-only base image")

    if keep_overlay and overlay_resolved.exists():
        return overlay_resolved

    if overlay_resolved.exists():
        overlay_resolved.unlink()

    qemu_img = shutil.which("qemu-img")
    if not qemu_img:
        raise SystemExit("`qemu-img` not found in PATH")

    backing_fmt = detect_backing_format(qemu_img, base_resolved)
    res = subprocess.run(
        [
            qemu_img,
            "create",
            "-f", "qcow2",
            "-F", backing_fmt,
            "-b", str(base_resolved),
            str(overlay_resolved),
        ],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        raise SystemExit(f"qemu-img create failed:\n{res.stderr.strip()}")
    return overlay_resolved


def start_serial_proxy(
    run_dir: Path,
    ctrl_sock: Path,
    ctrl_device: Path,
    baud: int,
) -> tuple[subprocess.Popen[bytes], Path, Path, Path]:
    proxy_pid = run_dir / "serial_proxy.pid"
    proxy_log = run_dir / "serial_proxy.log"
    proxy_status = run_dir / "serial_proxy.json"
    for p in (proxy_pid, proxy_status):
        if p.exists():
            p.unlink()

    cmd = [
        sys.executable,
        str(SERIAL_PROXY_SCRIPT),
        "--sock", str(ctrl_sock),
        "--device", str(ctrl_device),
        "--baud", str(baud),
        "--poll-ms", "50",
        "--pid-file", str(proxy_pid),
        "--status-file", str(proxy_status),
    ]
    with open(proxy_log, "wb") as log_fp:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=log_fp,
            start_new_session=True,
        )

    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proxy_log.read_text(errors="replace").strip()
            raise RuntimeError(f"serial_proxy exited early ({proc.returncode}): {err}")
        if proxy_status.exists():
            try:
                st = json.loads(proxy_status.read_text(encoding="utf-8"))
                if st.get("sock_connected") and st.get("serial_connected"):
                    return proc, proxy_pid, proxy_log, proxy_status
            except (OSError, json.JSONDecodeError):
                pass
        time.sleep(0.05)

    if proc.poll() is not None:
        err = proxy_log.read_text(errors="replace").strip()
        raise RuntimeError(f"serial_proxy failed to connect: {err}")
    return proc, proxy_pid, proxy_log, proxy_status


def cmd_start(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).expanduser().resolve()
    run_dir.mkdir(parents=True, exist_ok=True)

    pid_file = run_dir / "qemu.pid"
    state_file = run_dir / "state.json"
    console_sock = run_dir / "console.sock"
    ctrl_sock = run_dir / "ctrl.sock"
    qmp_sock = run_dir / "qmp.sock"
    console_log = run_dir / "console.log"
    stderr_log = run_dir / "qemu.stderr.log"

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
            cmd_stop(argparse.Namespace(run_dir=str(run_dir), clean=False, quiet=True))

    base_image = resolve_base_image(args.base_image)
    virgin = bool(args.virgin)

    responder_bin: Path | None = None
    responder_exec_args: str | None = None
    if not virgin:
        responder_bin = resolve_responder_bin(args.responder_bin, no_build=args.no_build)
        responder_exec_args = build_responder_exec_args(
            baud=args.baud,
            banner=args.banner,
            enable_exec=not args.no_enable_exec,
            override_args=args.responder_args,
        )

    ctrl_mode = args.ctrl_mode
    use_serial_proxy = (ctrl_mode == "serial") and (not args.no_serial_proxy)
    ctrl_device: Path | None = None
    if ctrl_mode == "serial":
        ctrl_device = resolve_ctrl_device(args.ctrl_device)
        if use_serial_proxy:
            validate_host_serial(ctrl_device, args.baud)
        else:
            configure_host_serial(ctrl_device, args.baud)

    overlay_path = create_overlay(
        base_image=base_image,
        overlay_path=run_dir / "overlay.qcow2",
        keep_overlay=args.keep_overlay,
    )
    instance_id = f"{args.hostname}-{'virgin-' if virgin else ''}{int(time.time())}"
    seed_iso = build_seed_iso(
        run_dir=run_dir,
        hostname=args.hostname,
        user=args.user,
        password=args.password,
        responder_bin=responder_bin,
        responder_exec_args=responder_exec_args,
        instance_id=instance_id,
        virgin=virgin,
    )

    for p in (console_sock, ctrl_sock, qmp_sock, console_log):
        if p.exists():
            p.unlink()

    use_kvm = (not args.no_kvm) and kvm_accessible()
    qemu_cmd = [
        args.qemu_bin,
        "-machine", "q35",
    ]
    if use_kvm:
        qemu_cmd += ["-enable-kvm", "-cpu", "host"]
    else:
        qemu_cmd += ["-cpu", "max"]

    qemu_cmd += [
        "-m", str(args.memory),
        "-smp", str(args.cpus),
    ]
    if args.ssh_port > 0:
        qemu_cmd += [
            "-nic",
            f"user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{args.ssh_port}-:22",
        ]
    else:
        qemu_cmd += ["-nic", "none"]

    qemu_cmd += [
        "-smbios", "type=1,serial=ds=nocloud",
        "-nographic",
        "-monitor", "none",
        "-drive", f"file={overlay_path},if=virtio,format=qcow2",
        "-drive", f"file={seed_iso},if=virtio,format=raw,readonly=on",
        "-chardev", (
            f"socket,id=console,path={console_sock},server=on,wait=off,"
            f"logfile={console_log},logappend=off"
        ),
        "-serial", "chardev:console",
    ]

    if ctrl_mode == "unix" or use_serial_proxy:
        qemu_cmd += [
            "-chardev", f"socket,id=ctrl,path={ctrl_sock},server=on,wait=off",
            "-serial", "chardev:ctrl",
        ]
        expected_sockets = [console_sock, ctrl_sock, qmp_sock]
    else:
        assert ctrl_device is not None
        qemu_cmd += [
            "-chardev", f"serial,id=ctrl,path={ctrl_device}",
            "-serial", "chardev:ctrl",
        ]
        expected_sockets = [console_sock, qmp_sock]

    if ctrl_mode == "unix":
        ctrl_endpoint = args.host_ctrl or f"unix:{ctrl_sock}"
    else:
        assert ctrl_device is not None
        ctrl_endpoint = args.host_ctrl or f"serial:{ctrl_device}@{args.baud}"

    qemu_cmd += [
        "-qmp", f"unix:{qmp_sock},server=on,wait=off",
    ]

    console_endpoint = f"unix:{console_sock}"
    qmp_endpoint = f"unix:{qmp_sock}"

    if args.foreground:
        if use_serial_proxy:
            raise SystemExit("--foreground cannot be combined with --serial-proxy (pass --no-serial-proxy)")
        print(f"Launching Linux HIL QEMU foreground in {run_dir}...", file=sys.stderr)
        print(f"  SBMC_CONSOLE={console_endpoint}", file=sys.stderr)
        print(f"  SBMC_CTRL={ctrl_endpoint}", file=sys.stderr)
        print(f"  SBMC_QMP={qmp_endpoint}", file=sys.stderr)
        return subprocess.call(qemu_cmd)

    with open(stderr_log, "wb") as err_fp:
        proc = subprocess.Popen(
            qemu_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=err_fp,
            start_new_session=True,
        )

    if not wait_for_sockets(expected_sockets, timeout=8.0) or not wait_for_qmp_ready(qmp_sock, timeout=8.0):
        proc.terminate()
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
        stderr_txt = stderr_log.read_text(errors="replace").strip()
        print(json.dumps({
            "ok": False,
            "error": f"QEMU failed to expose sockets/QMP: {stderr_txt}",
        }))
        return 1

    pid_file.write_text(f"{proc.pid}\n", encoding="utf-8")

    serial_proxy_pid: int | None = None
    serial_proxy_log: str | None = None
    if use_serial_proxy:
        assert ctrl_device is not None
        try:
            proxy_proc, _pid_p, log_p, _st_p = start_serial_proxy(
                run_dir=run_dir,
                ctrl_sock=ctrl_sock,
                ctrl_device=ctrl_device,
                baud=args.baud,
            )
            serial_proxy_pid = proxy_proc.pid
            serial_proxy_log = str(log_p)
        except Exception as exc:
            cmd_stop(argparse.Namespace(run_dir=str(run_dir), clean=False, quiet=True))
            print(json.dumps({
                "ok": False,
                "error": f"Failed to start serial_proxy: {exc}",
            }))
            return 1

    guest_ready = False
    if args.wait_ready:
        guest_ready, err = wait_for_guest_ready(
            proc,
            console_log,
            args.ready_timeout,
            virgin=virgin,
        )
        if not guest_ready:
            cmd_stop(argparse.Namespace(run_dir=str(run_dir), clean=False, quiet=True))
            print(json.dumps({
                "ok": False,
                "error": err,
                "console_log": str(console_log),
            }))
            return 1

    env_file = run_dir / "env.sh"
    env_file.write_text(
        f"export SBMC_CONSOLE={shlex.quote(console_endpoint)}\n"
        f"export SBMC_CTRL={shlex.quote(ctrl_endpoint)}\n"
        f"export SBMC_QMP={shlex.quote(qmp_endpoint)}\n",
        encoding="utf-8",
    )

    info = {
        "ok": True,
        "pid": proc.pid,
        "kvm": use_kvm,
        "virgin": virgin,
        "hostname": args.hostname,
        "user": args.user,
        "banner": args.banner if not virgin else None,
        "run_dir": str(run_dir),
        "base_image": str(base_image),
        "overlay": str(overlay_path),
        "seed_iso": str(seed_iso),
        "responder_bin": str(responder_bin) if responder_bin else None,
        "responder_args": responder_exec_args,
        "ctrl_mode": ctrl_mode,
        "ctrl_device": str(ctrl_device) if ctrl_device else None,
        "serial_proxy": use_serial_proxy,
        "serial_proxy_pid": serial_proxy_pid,
        "serial_proxy_log": serial_proxy_log,
        "baud": args.baud,
        "console": console_endpoint,
        "ctrl": ctrl_endpoint,
        "qmp": qmp_endpoint,
        "console_log": str(console_log),
        "stderr_log": str(stderr_log),
        "env_file": str(env_file),
        "guest_ready": guest_ready,
    }
    state_file.write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")

    if args.shell:
        print(f"export SBMC_CONSOLE={shlex.quote(console_endpoint)}")
        print(f"export SBMC_CTRL={shlex.quote(ctrl_endpoint)}")
        print(f"export SBMC_QMP={shlex.quote(qmp_endpoint)}")
    else:
        print(json.dumps(info, indent=2))
    return 0


def cmd_stop(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).expanduser().resolve()
    pid_file = run_dir / "qemu.pid"
    proxy_pid_file = run_dir / "serial_proxy.pid"
    qmp_sock = run_dir / "qmp.sock"
    console_sock = run_dir / "console.sock"
    ctrl_sock = run_dir / "ctrl.sock"

    proxy_pid: int | None = None
    proxy_stopped = False
    if proxy_pid_file.exists():
        try:
            proxy_pid = int(proxy_pid_file.read_text().strip())
        except ValueError:
            proxy_pid = None
        if proxy_pid:
            proxy_stopped = stop_pid(proxy_pid, timeout=1.5)
        try:
            proxy_pid_file.unlink()
        except OSError:
            pass

    stopped = False
    pid: int | None = None
    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
        except ValueError:
            pid = None

    if qmp_sock.exists():
        qmp_quit(qmp_sock)

    if pid and pid_alive(pid):
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and pid_alive(pid):
            time.sleep(0.05)
        if pid_alive(pid):
            stop_pid(pid, timeout=1.0)
        stopped = True
    elif pid is not None:
        stopped = True

    for sock in (pid_file, console_sock, ctrl_sock, qmp_sock):
        if sock.exists():
            try:
                sock.unlink()
            except OSError:
                pass

    if getattr(args, "clean", False):
        for artifact in (
            run_dir / "overlay.qcow2",
            run_dir / "seed.iso",
            run_dir / "console.log",
            run_dir / "qemu.stderr.log",
            run_dir / "env.sh",
            run_dir / "state.json",
            run_dir / "serial_proxy.log",
            run_dir / "serial_proxy.json",
            run_dir / "serial_proxy.pid",
        ):
            if artifact.exists():
                try:
                    artifact.unlink()
                except OSError:
                    pass
        seed_dir = run_dir / "seed"
        if seed_dir.exists():
            shutil.rmtree(seed_dir, ignore_errors=True)

    if not getattr(args, "quiet", False):
        print(json.dumps({
            "ok": True,
            "stopped": stopped,
            "pid": pid,
            "serial_proxy_stopped": proxy_stopped,
            "serial_proxy_pid": proxy_pid,
            "run_dir": str(run_dir),
            "cleaned": bool(getattr(args, "clean", False)),
        }))
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).expanduser().resolve()
    pid_file = run_dir / "qemu.pid"
    proxy_pid_file = run_dir / "serial_proxy.pid"
    proxy_status_file = run_dir / "serial_proxy.json"
    state_file = run_dir / "state.json"
    console_sock = run_dir / "console.sock"
    ctrl_sock = run_dir / "ctrl.sock"
    qmp_sock = run_dir / "qmp.sock"
    console_log = run_dir / "console.log"

    state: dict[str, object] = {}
    if state_file.exists():
        try:
            state = json.loads(state_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            state = {}

    pid: int | None = None
    running = False
    if pid_file.exists():
        try:
            pid = int(pid_file.read_text().strip())
            running = pid_alive(pid)
        except ValueError:
            pid = None

    proxy_pid: int | None = None
    proxy_running = False
    if proxy_pid_file.exists():
        try:
            proxy_pid = int(proxy_pid_file.read_text().strip())
            proxy_running = pid_alive(proxy_pid)
        except ValueError:
            proxy_pid = None

    proxy_info: dict[str, object] | None = None
    if proxy_status_file.exists():
        try:
            proxy_info = json.loads(proxy_status_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            proxy_info = None

    ctrl_mode = str(state.get("ctrl_mode", "unix"))
    use_proxy = bool(state.get("serial_proxy", False))
    virgin = bool(state.get("virgin", False))
    if ctrl_mode == "unix" or use_proxy:
        sockets_present = all(p.exists() for p in (console_sock, ctrl_sock, qmp_sock))
    else:
        sockets_present = all(p.exists() for p in (console_sock, qmp_sock))

    if ctrl_mode == "unix":
        ctrl_ep = str(state.get("ctrl", f"unix:{ctrl_sock}"))
    else:
        dev = state.get("ctrl_device")
        ctrl_ep = str(state.get("ctrl", f"serial:{dev}" if dev else ""))

    guest_ready, guest_failed = check_console_status(console_log, virgin=virgin)

    print(json.dumps({
        "ok": True,
        "running": running,
        "pid": pid,
        "virgin": virgin,
        "hostname": state.get("hostname"),
        "user": state.get("user"),
        "run_dir": str(run_dir),
        "ctrl_mode": ctrl_mode,
        "ctrl_device": state.get("ctrl_device"),
        "serial_proxy": use_proxy,
        "serial_proxy_running": proxy_running if use_proxy else None,
        "serial_proxy_pid": proxy_pid if use_proxy else None,
        "serial_proxy_status": proxy_info if use_proxy else None,
        "console": str(state.get("console", f"unix:{console_sock}")),
        "ctrl": ctrl_ep,
        "qmp": str(state.get("qmp", f"unix:{qmp_sock}")),
        "sockets_present": sockets_present,
        "guest_ready": guest_ready,
        "guest_failed": guest_failed,
        "console_log": str(console_log),
    }, indent=2))
    return 0


def cmd_chardev_blackout(args: argparse.Namespace) -> int:
    run_dir = Path(args.run_dir).expanduser().resolve()
    qmp_sock = run_dir / "qmp.sock"
    ctrl_sock = run_dir / "ctrl.sock"
    state_file = run_dir / "state.json"

    if not qmp_sock.exists():
        print(json.dumps({"ok": False, "error": f"QMP socket not found: {qmp_sock}"}))
        return 1

    state: dict[str, object] = {}
    if state_file.exists():
        try:
            state = json.loads(state_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            state = {}

    ctrl_mode = str(state.get("ctrl_mode", "unix"))
    use_proxy = bool(state.get("serial_proxy", False))
    ctrl_device = state.get("ctrl_device")

    if ctrl_mode == "unix" or use_proxy:
        restore_backend: dict[str, object] = {
            "type": "socket",
            "data": {
                "addr": {"type": "unix", "data": {"path": str(ctrl_sock)}},
                "server": True,
                "wait": False,
            },
        }
        backend_desc = f"unix:{ctrl_sock}"
    else:
        if not ctrl_device:
            print(json.dumps({"ok": False, "error": "Direct serial mode requires ctrl_device in state.json"}))
            return 1
        restore_backend = {
            "type": "serial",
            "data": {"device": str(ctrl_device)},
        }
        backend_desc = f"serial:{ctrl_device}"

    t0 = time.monotonic()
    try:
        qmp_call_sequence(
            qmp_sock,
            [{"execute": "chardev-change", "arguments": {"id": "ctrl", "backend": {"type": "null", "data": {}}}}],
        )
        time.sleep(max(0.0, args.duration_ms / 1000.0))
        qmp_call_sequence(
            qmp_sock,
            [{"execute": "chardev-change", "arguments": {"id": "ctrl", "backend": restore_backend}}],
        )
    except OSError as exc:
        print(json.dumps({"ok": False, "error": str(exc)}))
        return 1

    elapsed_ms = int((time.monotonic() - t0) * 1000)
    print(json.dumps({
        "ok": True,
        "chardev": "ctrl",
        "duration_ms": args.duration_ms,
        "elapsed_ms": elapsed_ms,
        "backend_restored": backend_desc,
    }))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Distro-agnostic Linux cloud-image QEMU Hardware-in-the-Loop (HIL) launcher for Serial-BMC",
    )
    sub = parser.add_subparsers(dest="action", required=True)

    p_start = sub.add_parser("start", help="Create overlay + seed ISO and launch Linux cloud-image HIL VM")
    p_start.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Runtime directory for overlay, seed ISO, sockets, logs")
    p_start.add_argument(
        "--base-image",
        default=None,
        help=f"Read-only cloud-init Linux qcow2/raw base image (required unless {ENV_BASE_IMAGE} is set)",
    )
    p_start.add_argument("--hostname", default=DEFAULT_HOSTNAME, help=f"Guest hostname (default: {DEFAULT_HOSTNAME})")
    p_start.add_argument("--user", default=DEFAULT_USER, help=f"Guest login username (default: {DEFAULT_USER})")
    p_start.add_argument("--password", default=DEFAULT_PASSWORD, help=f"Guest login password (default: {DEFAULT_PASSWORD})")
    p_start.add_argument("--banner", default=DEFAULT_BANNER, help=f"SBMC responder banner string (default: {DEFAULT_BANNER})")
    p_start.add_argument("--virgin", action="store_true", help="Boot clean Linux guest without pre-installing sbmc-responder (for `sbmc inject`)")
    p_start.add_argument("--ctrl-mode", choices=("unix", "serial"), default="unix", help="COM2 (ttyS1) transport: unix socket or host physical serial")
    p_start.add_argument(
        "--ctrl-device",
        default=None,
        help=f"Host serial device or /dev/serial/by-id/... when --ctrl-mode serial (required unless {ENV_CTRL_DEVICE} is set)",
    )
    p_start.add_argument("--serial-proxy", action="store_true", help="Bridge ctrl.sock <-> ctrl-device via reconnectable serial_proxy.py (default in serial mode)")
    p_start.add_argument("--no-serial-proxy", action="store_true", help="Disable serial_proxy.py and attach QEMU directly to --ctrl-device")
    p_start.add_argument("--host-ctrl", default=None, help="Override exported SBMC_CTRL (e.g. serial:/dev/ttyACM1@115200 when bridging via ESP32)")
    p_start.add_argument("--baud", type=int, default=DEFAULT_BAUD, help="Serial baud rate for COM2 responder and host TTY init (default: 115200)")
    p_start.add_argument("--responder-bin", default=None, help="Path to compiled target-c99 TTY responder binary (default: target-c99/sbmc_target_tty)")
    p_start.add_argument("--no-build", action="store_true", help="Do not invoke `make -C target-c99 sbmc_target_tty` if binary is missing")
    p_start.add_argument("--responder-args", default=None, help="Override full CLI arguments passed to sbmc-responder in systemd unit")
    p_start.add_argument("--no-enable-exec", action="store_true", help="Do not pass --enable-exec to sbmc-responder")
    p_start.add_argument("--memory", type=int, default=DEFAULT_MEMORY_MB, help="Guest RAM in MiB (default: 1024)")
    p_start.add_argument("--cpus", type=int, default=DEFAULT_CPUS, help="Guest vCPU count (default: 2)")
    p_start.add_argument("--ssh-port", type=int, default=0, help="Optional host 127.0.0.1 TCP port forwarded to guest SSH (0=disabled, -nic none)")
    p_start.add_argument("--qemu-bin", default="qemu-system-x86_64", help="QEMU binary")
    p_start.add_argument("--no-kvm", action="store_true", help="Disable KVM and force software TCG CPU emulation")
    p_start.add_argument("--keep-overlay", action="store_true", help="Reuse existing overlay.qcow2 in --run-dir instead of recreating fresh")
    p_start.add_argument("--replace", action="store_true", help="Stop an existing VM in --run-dir first")
    p_start.add_argument("--wait-ready", action="store_true", help="Wait until guest prints readiness sentinel on ttyS0")
    p_start.add_argument("--ready-timeout", type=float, default=DEFAULT_READY_TIMEOUT, help="Timeout in seconds for --wait-ready")
    p_start.add_argument("--foreground", action="store_true", help="Run QEMU attached in foreground")
    p_start.add_argument("--shell", action="store_true", help="Print shell export commands (SBMC_CONSOLE, SBMC_CTRL, SBMC_QMP)")
    p_start.set_defaults(func=cmd_start)

    p_stop = sub.add_parser("stop", help="Stop QEMU HIL instance (and serial_proxy if running) in --run-dir")
    p_stop.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Runtime directory")
    p_stop.add_argument("--clean", action="store_true", help="Also remove overlay.qcow2, seed.iso, and logs inside --run-dir")
    p_stop.set_defaults(func=cmd_stop)

    p_status = sub.add_parser("status", help="Inspect QEMU HIL instance status and guest readiness")
    p_status.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Runtime directory")
    p_status.set_defaults(func=cmd_status)

    p_blackout = sub.add_parser("chardev-blackout", help="Simulate QEMU-side serial disconnect via QMP chardev-change (ctrl -> null -> restore)")
    p_blackout.add_argument("--run-dir", default=str(DEFAULT_RUN_DIR), help="Runtime directory containing qmp.sock and state.json")
    p_blackout.add_argument("--duration-ms", type=int, default=800, help="Blackout duration in milliseconds (default: 800)")
    p_blackout.set_defaults(func=cmd_chardev_blackout)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
