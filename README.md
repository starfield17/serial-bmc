# Serial-BMC (`SBMC/1`)

**"2026 Kermit": Noisy-UART Anti-`printk` Framed Multiplexer & Out-of-Band Agent BMC.**

Serial-BMC gives AI agents and embedded engineers a deterministic, machine-readable
control plane over dirty UART links—combining a resyncable `SBMC/1` framing
protocol (zero-dep `#![forbid(unsafe_code)]` Rust CLI + stdio MCP server + `<15KB`
freestanding zero-libc C99 target core) with selective-repeat CRC32+SHA-256 file
transfer and Out-of-Band (OOB) QEMU QMP inspection and hard-reset recovery.

## Architecture

```text
+-----------------------+   UART0 (unix/pty/tcp)    +-----------------------------------+
| Host `sbmc` CLI / MCP |<== raw printk / panics ===| Bare-Metal x86 Multiboot1 Guest   |
| (Rust, 0 deps,        |                           | (qemu/build/guest.elf, ~11KB txt) |
|  --json / --text /    |<== UART1: SBMC/1 frames =>|  - COM1 (0x3F8): noisy printk log |
|  JSON-RPC 2.0 stdio)  |    COBS + CRC32 + SHA-256 |  - COM2 (0x2F8): target-c99 core  |
|                       |    + windowed ARQ (1..8)  |  - PIT ch0: monotonic ms clock    |
|                       |<== QMP (OOB control) ====>| QEMU Machine Protocol (-qmp unix) |
+-----------------------+   status/registers/reset  +-----------------------------------+
```

## Real-Hardware Verification

Verified end-to-end on physical hardware at `115200 8N1` using dual-USB-C ESP32 bridges ([`esp32-usb-serial-bridge`](https://github.com/starfield17/esp32-usb-serial-bridge)):

| Test Rig | Link Path | Verified Operations & Measured Results |
|---|---|---|
| **Air-Gapped ARM64 SBC** *(Amlogic S905D Cortex-A53, `aarch64`, `eth0`/`wlan0` DOWN)* | `x86_64` Host ↔ Native USB ↔ bare **ESP32-C3-MINI-1** ↔ CH340 (`/dev/ttyUSB0`) ↔ ARM64 Linux | **Zero-prerequisite `sbmc inject --mode src --in-place`**: streamed 76.5 KB C99 source (22.4 KB wire), SHA-256 verified, compiled natively on Cortex-A53, and hot-upgraded `/dev/ttyUSB0` to `SBMC/1` in **9.08 s**. Live `info` **12 ms** RTT; `sh` + `stage-last`/`get` **74 ms / 57 ms**; 8 KiB full-binary (`0x00..0xFF`) `put --window 4 --verify` → `save-put` → `stage-get` → `get` at **10.08 KB/s** (87.5% wire ceiling, 0 retries, exact SHA-256). |
| **QEMU Linux HIL + ESP32-S3 Bridge** | `sbmc` ↔ Native USB ↔ **ESP32-S3** ↔ CH343 ↔ `serial_proxy.py` ↔ QEMU COM2 | Virgin `sbmc inject --mode bin` in **4.36 s** (31.8 KB → 19.5 KB wire); 72 KiB multi-slice `stage-get` + `get` at **10.36 KB/s** (89.9% wire ceiling); 16 KiB `put --verify` survived an **800 ms mid-transfer QMP `chardev-blackout`** with automatic recovery, **0 bad frames**, and **10.25 KB/s** readback. |
| **QEMU Linux HIL + Bare ESP32-C3 Bridge** | `sbmc` ↔ Native USB ↔ bare **ESP32-C3-MINI-1** ↔ CH340 ↔ `serial_proxy.py` ↔ QEMU COM2 | 135 framed transactions, **0 retries / 0 CRC errors**; `health` **10 ms** RTT, `sh uname -a` **22 ms**, 8 KiB `put --verify` + `get` at **10.08 KB/s** (exact SHA-256). |
| **Freestanding C99 Core Footprint** | `target-c99` (`-Os -ffreestanding -fno-builtin`, 0 data/bss) | GCC x86 `-m32`: **9098 B** · Clang x86 `-m32`: **8333 B** · Clang `aarch64-linux-gnu`: **8569 B** · Clang `riscv64-linux-gnu`: **8015 B** (all `< 15 KB`). |

## Repository Layout

- [SPEC.md](SPEC.md) — `SBMC/1` wire framing, multiplexed channels, selective-repeat transfer + SHA-256, CLI `--json`/`--text`, MCP tools, and freestanding C99 API spec.
- `Makefile` — Top-level workflow (`build`, `build-release`, `clean`, `test`, `fmt`, `check`, `check-llvm`, `demo`, `bisect`, `test-hil-offline`), with `TOOLCHAIN=gcc|llvm`, `TARGET=<triple>`, `SYSROOT=<path>`, and `CROSS_COMPILE=<prefix>`.
- `src/`, `tests/`, `Cargo.toml` — Zero-dependency `#![forbid(unsafe_code)]` Rust host library, `sbmc` CLI (including `sbmc inject` and USB/PTY auto-reconnect), and `sbmc mcp` stdio JSON-RPC 2.0 server.
- `target-c99/` — Freestanding zero-libc C99 core (`sbmc_proto.{h,c}` with COBS/CRC32/SHA-256 + `sbmc_responder.{h,c}`, `<15KB` `-m32`/`aarch64`/`riscv64` core), hosted POSIX TTY/Unix responder (`sbmc_target_tty` / `sbmc-target-demo` with `--serial`, `--baud`, and opt-in `--enable-exec`), and unit tests.
- `qemu/` — Real `qemu-system-x86_64` dual-COM + QMP simulation & HIL labs:
  - `qemu/guest/` — 32-bit x86 Multiboot1 kernel embedding `target-c99` directly, with compile-time synthetic revision & fault hooks (`panic`, `hang`, `corrupt`).
  - `qemu/launch_qemu.py` — Start/status/stop helper exposing `SBMC_CONSOLE`, `SBMC_CTRL`, and `SBMC_QMP`.
  - `qemu/run_demo.py` — Single-command 4-stage live verification suite.
  - `qemu/run_bisect.py` — Unattended QEMU dual-COM auto-bisect harness across synthetic firmware revisions under `printk` storms with QMP OOB recovery.
  - `qemu/linux_hil/` — Distro-agnostic Linux cloud-image QEMU Hardware-in-the-Loop (HIL) harness (`launch_linux_hil.py`, `--virgin` bootstrap mode, reconnectable `serial_proxy.py`, and `test_extreme_hil.py` disconnect/re-enumeration suite; works with any cloud-init Linux image). See [qemu/linux_hil/README.md](qemu/linux_hil/README.md).
- `skill/` — Installable Antigravity Agent Skill ([skill/SKILL.md](skill/SKILL.md) + opt-in [skill/install.sh](skill/install.sh)).

## Quick Start

### 1. Build & Test Core (Rust + C99, GCC & LLVM/Clang)

```bash
# Default debug build / optimized release build (`sbmc` + `target-c99/sbmc_target_tty`)
make build
make build-release

# Full format, clippy (-D warnings), Rust unit/integration tests, and C99 GCC tests + size (<15KB)
make check

# Optional LLVM/Clang native + freestanding cross-compile checks (x86 -m32, aarch64, riscv64)
make check-llvm
make build-release TOOLCHAIN=llvm

# Offline Linux cloud-image QEMU HIL extreme test suite (virgin inject + mid-transfer disconnect/re-enum)
SBMC_GUEST_IMG=/path/to/linux-cloudimg.qcow2 make test-hil-offline
```

### 2. Unattended QEMU Dual-COM Auto-Bisect Demo

```bash
# Full 3-fault regression suite (panic @ rev-5, HLT=1 hang @ rev-3, SRAM corrupt @ rev-6)
python3 qemu/run_bisect.py

# Single targeted bisect with machine-readable JSON output
python3 qemu/run_bisect.py --fault hang --revisions 8 --bad-rev 3 --window 4 --json
```

For each scenario, `qemu/run_bisect.py` compiles a real series of 32-bit Multiboot1
bare-metal kernels (`rev-0..rev-N-1`) and runs an unattended binary search (`O(log N)`
boots instead of linear scan):
1. Boots each candidate revision in QEMU with dual Unix serial ports (COM1 `printk` spam + COM2 `SBMC/1`) and QMP.
2. Enables the COM2 `printk` + frame-corruption storm (`storm on`) and transfers a COBS-stress firmware image via `sbmc --json put --window 4 --verify` (CRC32 + SHA-256).
3. Runs target `selftest` and post-selftest `sbmc --json get` readback:
   - **Kernel panic (`--fault panic`)**: detects `state: "degraded"` + `panic_detected: true`, recovers via `sbmc --json health --recover` (QMP `system_reset`), and narrows the bisect window.
   - **CPU hang (`--fault hang`)**: detects dead COM2, captures `HLT=1` and `EIP` via `sbmc --json qmp registers`, recovers via QMP `system_reset`, and narrows the window.
   - **Silent corruption (`--fault corrupt`)**: catches mismatched `selftest` CRC32 and `sbmc --json get` SHA-256/byte integrity failure without crashing.
4. Emits a structured JSON report pinpointing `culprit_rev`, fault classification, per-step noise/retry counters, and QMP recovery latencies.

### 3. 4-Stage Live QEMU Dual-Serial + QMP Demo

```bash
python3 qemu/run_demo.py
```

Verifies baseline dual-COM + QMP status, 4KB noisy-storm `put --verify` + `get` byte-for-byte transfer, kernel panic `health --recover`, and `cli; hlt` OOB `qmp registers` (`HLT=1`) + `qmp reset`.

### 4. CLI, Physical USB-Serial HIL, `sbmc inject`, `--enable-exec`, & `sbmc mcp`

Every CLI subcommand accepts `--json` (default, both global `sbmc --json <cmd>` and
per-subcommand `sbmc <cmd> --json`) or `--text` for compact human output. Real TTY
endpoints use `serial:<path>[@<baud>]` (or `pty:<path>[@<baud>]`) with hardened raw
8N1 configuration (`-hupcl clocal -crtscts -ixon -ixoff`) and automatic USB/PTY
disconnect & re-enumeration recovery (`--reconnect-ms <ms>`, default `5000`, `0` to
disable; env `$SBMC_RECONNECT_MS`).

```bash
# Start interactive bare-metal QEMU lab
eval "$(python3 qemu/launch_qemu.py start --run-dir /tmp/sbmc-qemu --shell)"

# Structured JSON control & health checks
./target/release/sbmc --json health
./target/release/sbmc --json send info
./target/release/sbmc --json console --duration-ms 500
./target/release/sbmc --json qmp registers

# Windowed CRC32 + SHA-256 file transfer over noisy UART or physical USB-serial
./target/release/sbmc --json put --ctrl serial:/dev/ttyACM1@115200 --reconnect-ms 5000 \
  --name firmware.bin --chunk-size 200 --window 4 --verify ./firmware.bin
./target/release/sbmc --json get --ctrl serial:/dev/ttyACM1@115200 --window 4 ./firmware.readback.bin

# Bootstrap responder onto a virgin Linux target over raw serial console (no network/pre-install)
./target/release/sbmc --text inject --console unix:/tmp/sbmc-hil/console.sock \
  --user sbmc --password sbmc --mode bin --target-serial /dev/ttyS1 --baud 115200 --enable-exec
# Source-compile bootstrap (`--cc` optional; auto-detects cc/clang/gcc on target):
./target/release/sbmc --text inject --console unix:/tmp/sbmc-hil/console.sock \
  --mode src --cc clang --target-serial /dev/ttyS1 --baud 115200 --enable-exec

# Hosted Linux responder `--enable-exec` commands (sh + resumable 64 KiB slice staging)
./target/release/sbmc --text send --timeout-ms 15000 "sh uname -a"
./target/release/sbmc --text send "stage-get /var/log/syslog 0 65536"   # or `stage-last`
./target/release/sbmc --json get --window 4 ./syslog.part0
./target/release/sbmc --text send "save-put /tmp/uploaded.bin"          # or `append-put`

# Zero-dep stdio JSON-RPC 2.0 MCP server (exposes sbmc_probe, sbmc_send,
# sbmc_console, sbmc_put, sbmc_get, sbmc_qmp, sbmc_health)
./target/release/sbmc mcp

python3 qemu/launch_qemu.py stop --run-dir /tmp/sbmc-qemu
```

### 5. Opt-in Antigravity Skill Installation

Nothing is written to `~/.gemini/` automatically. Install when desired:

```bash
# Preview without touching filesystem
./skill/install.sh --dry-run

# Install globally (~/.gemini/config/skills/serial-bmc)
./skill/install.sh --global

# Or install into a specific workspace (<dir>/.agents/skills/serial-bmc)
./skill/install.sh --workspace /path/to/workspace

# Remove symlink
./skill/install.sh --uninstall
```
