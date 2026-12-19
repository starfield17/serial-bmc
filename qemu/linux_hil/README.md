# Linux Cloud-Image QEMU HIL Launcher (`qemu/linux_hil`)

Distro-agnostic, non-destructive Hardware-in-the-Loop (HIL) QEMU launcher for
running **any NoCloud `cloud-init` x86_64 Linux image** (e.g. Debian, Ubuntu,
Fedora Cloud) with `target-c99/sbmc_target_tty` on `/dev/ttyS1`, paired with
`SBMC/1` over either a local Unix socket (`--ctrl-mode unix`) or a physical
USB-UART bridge such as an ESP32-S3/C3 dual-USB bridge (`--ctrl-mode serial`).

## Safety & Architecture

- **Read-only base image (explicit input contract)**: Provide any cloud-init
  Linux `qcow2` or `raw` image via `--base-image <path>` or
  `SBMC_GUEST_IMG=<path>` (fails fast if unset; NEVER writes to the base image).
  Every `start` creates a copy-on-write qcow2 overlay (`overlay.qcow2`) and
  NoCloud cloud-init `seed.iso` (`CIDATA`, via `xorriso`) inside `--run-dir`
  (default `/tmp/sbmc-linux-hil`).
- **Dual-COM + QMP wiring**:
  - `COM1` (`/dev/ttyS0`): Linux serial console (`console=ttyS0,115200n8`) ->
    `unix:<run_dir>/console.sock` (teed to `<run_dir>/console.log` via QEMU
    chardev `logfile` so readiness checks never contend for `console.sock`).
  - `COM2` (`/dev/ttyS1`): `SBMC/1` control plane (`serial-getty@ttyS1.service` is
    explicitly masked and stopped so `agetty` never touches `/dev/ttyS1`):
    - `--ctrl-mode unix` (default): `unix:<run_dir>/ctrl.sock`
    - `--ctrl-mode serial --ctrl-device /dev/serial/by-id/...` (or env
      `SBMC_CTRL_DEVICE`; required in `serial` mode): bridged by default through
      `serial_proxy.py` (`--serial-proxy`, disable with `--no-serial-proxy`) so
      QEMU survives both USB unplug/re-enumeration (`ttyACM0` -> `ttyACM2`
      behind `/dev/serial/by-id/...`) and QMP `chardev-change` blackouts without
      losing its serial chardev.
  - `QMP`: Out-of-Band QEMU Machine Protocol -> `unix:<run_dir>/qmp.sock`.
- **Guest provisioning (`seed.iso`, distro-agnostic)**:
  - Configurable `--hostname` (default `sbmc-guest`), `--user` (default `sbmc`),
    `--password` (default `sbmc`, `lock_passwd: false`, `dialout` group,
    NOPASSWD sudo), and `--banner` (default `sbmc-linux-guest`).
  - Default mode: installs `target-c99/sbmc_target_tty` -> `/usr/local/bin/sbmc-responder`,
    starts `sbmc-responder.service` (`Restart=always`, `--enable-exec` enabled by
    default; disable with `--no-enable-exec`), and emits `SBMC_RESPONDER_READY`.
  - `--virgin` mode: boots a clean Linux guest with NO pre-installed responder
    (`sbmc-guest login:` on `ttyS0`, `serial-getty@ttyS1` masked) for zero-touch
    bootstrapping via `sbmc inject`.
- **KVM acceleration**: Automatically uses `-enable-kvm -cpu host` when `/dev/kvm`
  is accessible (~10-12s cold boot), falling back cleanly to `-cpu max` (`--no-kvm`).

## 1. Software-Loop Mode (`--ctrl-mode unix`)

No host USB/serial devices are touched:

```bash
export SBMC_GUEST_IMG=/path/to/linux-cloudimg.qcow2

# Start VM and wait until sbmc-responder.service is active on /dev/ttyS1
python3 qemu/linux_hil/launch_linux_hil.py start \
  --ctrl-mode unix --run-dir /tmp/sbmc-linux-hil --wait-ready

# Or export SBMC_CONSOLE / SBMC_CTRL / SBMC_QMP directly into your shell
eval "$(python3 qemu/linux_hil/launch_linux_hil.py start --ctrl-mode unix --run-dir /tmp/sbmc-linux-hil --wait-ready --replace --shell)"

./target/release/sbmc --json health \
  --ctrl unix:/tmp/sbmc-linux-hil/ctrl.sock \
  --qmp unix:/tmp/sbmc-linux-hil/qmp.sock \
  --console unix:/tmp/sbmc-linux-hil/console.sock
./target/release/sbmc --json send --ctrl unix:/tmp/sbmc-linux-hil/ctrl.sock --timeout-ms 15000 "sh uname -a"
./target/release/sbmc --json qmp --qmp unix:/tmp/sbmc-linux-hil/qmp.sock status

python3 qemu/linux_hil/launch_linux_hil.py stop --run-dir /tmp/sbmc-linux-hil --clean
```

## 2. Physical USB-Serial Bridge HIL Mode (`--ctrl-mode serial`, Stable `by-id` Paths)

Wiring topology:

```text
Host `sbmc` CLI <--(by-id Native USB / ttyACM1)--> ESP32 Bridge (115200 8N1)
                                                         |
                                               (by-id USB-UART / ttyACM0)
                                                         |
                                                  serial_proxy.py
                                                         |
                                                    ctrl.sock
                                                         v
                                QEMU Linux Guest COM2 (/dev/ttyS1) -> sbmc-responder
```

Use `/dev/serial/by-id/...` paths so both `serial_proxy.py` (QEMU side) and
`sbmc --reconnect-ms 5000` (host side) automatically survive USB cable glitches
and kernel `ttyACM*` re-enumeration:

```bash
export SBMC_GUEST_IMG=/path/to/linux-cloudimg.qcow2
QEMU_DEV=/dev/serial/by-id/<your-usb-uart-ch343-if00>
HOST_DEV=/dev/serial/by-id/<your-esp32-native-usb-if00>

python3 qemu/linux_hil/launch_linux_hil.py start \
  --ctrl-mode serial \
  --ctrl-device "$QEMU_DEV" \
  --host-ctrl "serial:${HOST_DEV}@115200" \
  --run-dir /tmp/sbmc-hil-verify \
  --wait-ready

./target/release/sbmc --json health \
  --ctrl "serial:${HOST_DEV}@115200" \
  --qmp unix:/tmp/sbmc-hil-verify/qmp.sock \
  --console unix:/tmp/sbmc-hil-verify/console.sock
./target/release/sbmc --json send --ctrl "serial:${HOST_DEV}@115200" --timeout-ms 15000 "sh uname -a"

# Optional: simulate an 800ms QEMU-side serial chardev blackout via QMP chardev-change
python3 qemu/linux_hil/launch_linux_hil.py chardev-blackout \
  --run-dir /tmp/sbmc-hil-verify --duration-ms 800

python3 qemu/linux_hil/launch_linux_hil.py stop --run-dir /tmp/sbmc-hil-verify --clean
```

## 3. Virgin Linux Guest Bootstrap (`--virgin` + `sbmc inject`)

Boot a completely clean Linux guest with zero pre-installed responder and
bootstrap `sbmc_target_tty` over raw serial console (`ttyS0`):

```bash
python3 qemu/linux_hil/launch_linux_hil.py start \
  --base-image /path/to/linux-cloudimg.qcow2 \
  --virgin --ctrl-mode unix --run-dir /tmp/sbmc-virgin --wait-ready

./target/release/sbmc --json inject \
  --console unix:/tmp/sbmc-virgin/console.sock \
  --user sbmc --password sbmc \
  --mode bin --payload target-c99/sbmc_target_tty \
  --target-serial /dev/ttyS1 --baud 115200 --enable-exec

./target/release/sbmc --json send --ctrl unix:/tmp/sbmc-virgin/ctrl.sock --timeout-ms 15000 "sh uname -a"
python3 qemu/linux_hil/launch_linux_hil.py stop --run-dir /tmp/sbmc-virgin --clean
```

## 4. Offline Extreme HIL Verification Suite (`test_extreme_hil.py`)

Runs fully offline (no `/dev/ttyACM*` touched) to verify:
1. Virgin Linux `sbmc inject` (`--mode bin` + `--mode src` check) + `sh uname -a` + 4 KiB `put --verify`/`get`.
2. Mid-transfer 12 KiB `put --window 4 --verify` recovery across:
   - 800 ms host-side USB unplug & re-enumeration to a new `/dev/pts/M`
   - 800 ms QEMU-side USB unplug & re-enumeration via `serial_proxy.py`
   - 800 ms QEMU QMP `chardev-change` (`ctrl` -> `null` -> `ctrl.sock`) blackout

```bash
SBMC_GUEST_IMG=/path/to/linux-cloudimg.qcow2 python3 qemu/linux_hil/test_extreme_hil.py
# Or via top-level Makefile:
SBMC_GUEST_IMG=/path/to/linux-cloudimg.qcow2 make test-hil-offline
```

## Shell Execution (`--enable-exec`) & Large-File Primitives

By default (non-virgin mode), `sbmc-responder.service` passes `--enable-exec`:

- `sh <cmd>`: runs `/bin/sh -c <cmd>` in its own process group with bounded timeout
  (15s default), spools stdout+stderr to `/tmp/sbmc-last-out.bin` (4 MiB cap), and
  returns `rc=<code> bytes=<total>\n<preview>`.
- `stage-get <path> [offset] [len]` / `stage-last [offset] [len]`: loads up to a
  64 KiB slice into the `SBMC/1` transfer slot for windowed `sbmc get --window 4`.
- `save-put <path>` / `append-put <path>`: writes or appends the last verified
  `sbmc put --verify` payload to `<path>` on the Linux guest filesystem.
