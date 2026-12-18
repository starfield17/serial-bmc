# Serial-BMC (`SBMC/1`)

**"2026 Kermit": Noisy-UART Anti-`printk` Framed Multiplexer & Out-of-Band Agent BMC.**

Serial-BMC gives AI agents and embedded engineers a deterministic, machine-readable
control plane over dirty UART links—combining a resyncable `SBMC/1` framing
protocol (Rust host CLI + `<15KB` freestanding C99 target core) with Out-of-Band
(OOB) QEMU QMP inspection and hard-reset recovery.

## Architecture

```text
+--------------------+     UART0 (unix/pty/tcp)    +-----------------------------------+
|                    |<=== raw printk / panics ====| Bare-Metal x86 Multiboot1 Guest   |
|  Host `sbmc` CLI   |                             | (qemu/build/guest.elf, ~8.3KB txt)|
|  (Rust, JSON out)  |<=== UART1: SBMC/1 frames ==>|  - COM1 (0x3F8): noisy printk log |
|                    |     COBS + IEEE CRC32 + ARQ |  - COM2 (0x2F8): target-c99 core  |
|                    |                             |  - PIT ch0: monotonic ms clock    |
|                    |<=== QMP (OOB control) =====>| QEMU Machine Protocol (-qmp unix) |
+--------------------+     status/registers/reset  +-----------------------------------+
```

## Repository Layout

- [SPEC.md](SPEC.md) — `SBMC/1` wire framing, multiplexed channels, ARQ rules, CLI JSON contract, and C99 API spec.
- `src/`, `tests/`, `Cargo.toml` — Rust `sbmc` host library & CLI (Unix sockets / TCP / PTY transports, QMP client, unit + noise-injection tests).
- `target-c99/` — Zero-dependency freestanding C99 protocol core (`sbmc_proto.{h,c}`) and responder (`sbmc_responder.{h,c}`), plus hosted POSIX demo & unit tests (`<15KB` compiled footprint).
- `qemu/` — Real `qemu-system-x86_64` dual-serial + QMP simulation lab:
  - `qemu/guest/` — 32-bit x86 Multiboot1 kernel embedding `target-c99/sbmc_proto.c` and `target-c99/sbmc_responder.c` directly.
  - `qemu/launch_qemu.py` — Start/status/stop helper exposing `SBMC_CONSOLE`, `SBMC_CTRL`, and `SBMC_QMP`.
  - `qemu/run_demo.py` — Single-command 4-stage live end-to-end verification suite.
- `skill/` — Installable Antigravity Agent Skill ([skill/SKILL.md](skill/SKILL.md) + opt-in [skill/install.sh](skill/install.sh)).

## Quick Start

### 1. Build & Test Core (Rust + C99)

```bash
# Rust CLI & protocol test suite
cargo test
cargo build --release

# Freestanding C99 core & hosted demo (<15KB footprint)
make -C target-c99 test size
```

### 2. Run the Live QEMU Dual-Serial + QMP Demo

```bash
/home/gray/.conda/envs/Lab/bin/python qemu/run_demo.py
```

The single-command demo boots a real `qemu-system-x86_64` VM with dual Unix
serial sockets (`uart0.sock`, `uart1.sock`) and QMP (`qmp.sock`), then verifies:
1. **Baseline**: QMP `status`, continuous `printk` capture on UART0, framed `probe` / `info` / `echo` / `uptime` on UART1.
2. **Noise Storm Transfer**: Injects `printk` bursts + corrupt frames + deterministic frame mangling onto UART1 while uploading a 4KB COBS-stress binary (`sbmc transfer --put --verify`), checking `xfer-info`, and reading back byte-for-byte (`--get`).
3. **Kernel Panic Auto-Recovery**: Triggers `sbmc send panic`, verifies `Kernel panic` detection on UART0 and `state: "degraded"` via `sbmc health`, then auto-recovers via `sbmc health --recover` (QMP `system_reset`) and confirms reset uptime.
4. **CPU Hang OOB Recovery**: Triggers `sbmc send hang` (`cli; hlt`), confirms UART1 is dead, dumps halted vCPU registers via `sbmc qmp registers` (`HLT=1`), and recovers via `sbmc qmp reset`.

### 3. Interactive QEMU Lab

```bash
eval "$(/home/gray/.conda/envs/Lab/bin/python qemu/launch_qemu.py start --run-dir /tmp/sbmc-qemu --shell)"

./target/release/sbmc health
./target/release/sbmc console --duration-ms 500
./target/release/sbmc send info
./target/release/sbmc qmp registers

/home/gray/.conda/envs/Lab/bin/python qemu/launch_qemu.py stop --run-dir /tmp/sbmc-qemu
```

### 4. Opt-in Antigravity Skill Installation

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
