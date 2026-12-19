---
name: serial-bmc
description: >-
  Operate noisy UART consoles, CRC32+SHA-256 framed SBMC/1 control and windowed
  file transfers, zero-dep `sbmc mcp` tools, QEMU QMP Out-of-Band (OOB)
  recovery, and unattended dual-COM auto-bisect workflows. Use when debugging
  noisy `printk` serial ports, transferring payloads over unreliable UARTs,
  diagnosing panicked or halted (`HLT=1`) guests, or bisecting bare-metal
  firmware/kernel regressions.
---

# Serial-BMC (`SBMC/1`) Operations Skill

Operate embedded/QEMU targets over dirty UART links by separating raw console
logs, CRC32+SHA-256 framed control/transfer channels, and Out-of-Band (OOB)
QEMU QMP lifecycle control.

## 1. Channel Model & Environment

Never scrape raw console prompts for structured control answers:

| Env Var | CLI Flag | Channel | Role |
|---|---|---|---|
| `SBMC_CONSOLE` | `--console` | UART0 / COM1 | Dirty raw `printk` console (observe logs/panics; never assume clean framing) |
| `SBMC_CTRL` | `--ctrl` | UART1 / COM2 | `SBMC/1` COBS + IEEE CRC32 + SHA-256 framed control & windowed file transfer |
| `SBMC_QMP` | `--qmp` | QEMU QMP | Out-of-Band VM status, vCPU registers (`HLT=1`, `EIP`/`RIP`), and hard `system_reset` |

Endpoint formats: `unix:/path/to/sock`, `tcp:host:port`, `pty:/dev/pts/N`, or
`serial:/dev/ttyS0`.

> **Single-client socket rule**: QEMU `-serial unix:...,server=on,wait=off`
> serves one client per Unix socket at a time. Run `sbmc` invocations
> sequentially against a socket rather than holding another reader open.

## 2. Exact `sbmc` CLI & `--json` / `--text` Contract

All CLI subcommands accept `--json` (default; allowed globally as
`sbmc --json <cmd>` or per-subcommand as `sbmc <cmd> --json`) and `--text`
(concise human output; also selectable via `SBMC_FORMAT=text`).
- Exit `0`: `"ok": true`
- Exit `1`: runtime/protocol/transport error (`"ok": false, "error": "..."`)
- Exit `2`: invalid CLI usage

```bash
# Heartbeat / RTT probe over framed control channel
sbmc [--json|--text] probe [--ctrl <addr>] [--payload <text>] [--timeout-ms <ms>] [--retries <n>]

# Send framed control command (trailing args joined by spaces)
sbmc [--json|--text] send [--ctrl <addr>] [--timeout-ms <ms>] [--retries <n>] [--no-reply] <cmd...>

# Sample dirty console output (optionally wait for substring or strip in-band frames)
sbmc [--json|--text] console [--console <addr>] [--duration-ms <ms>] [--max-bytes <n>] \
                             [--until <substr>] [--send <text>] [--strip-frames]

# Reliable windowed CRC32 + SHA-256 file transfer over noisy UART
sbmc [--json|--text] put [--ctrl <addr>] [--name <remote>] [--chunk-size <1..252>] \
                         [--window <1..8>] [--verify] [--timeout-ms <ms>] [--retries <n>] <local-path>
sbmc [--json|--text] get [--ctrl <addr>] [--chunk-size <1..252>] \
                         [--window <1..8>] [--timeout-ms <ms>] [--retries <n>] <local-path>

# Legacy/unified transfer form (supports --window and --json|--text)
sbmc [--json|--text] transfer [--ctrl <addr>] (--put <local-path> | --get <local-path>) \
                              [--name <remote>] [--chunk-size <1..252>] [--window <1..8>] \
                              [--verify] [--timeout-ms <ms>] [--retries <n>]

# Out-of-Band QEMU QMP control
sbmc [--json|--text] qmp [--qmp <addr>] [--timeout-ms <ms>] \
                         <status | reset | quit | registers | hmc <cmd...> | screendump <ppm> | raw <json>>

# Composite health check and optional OOB QMP auto-recovery
sbmc [--json|--text] health [--ctrl <addr>] [--console <addr>] [--qmp <addr>] \
                            [--recover] [--wait-boot-ms <ms>] [--console-ms <ms>] \
                            [--timeout-ms <ms>] [--retries <n>]

# Zero-dep stdio JSON-RPC 2.0 MCP server
sbmc mcp [--ctrl <addr>] [--console <addr>] [--qmp <addr>]
```

Transfer JSON fields include `bytes`, `crc32`, `sha256`, `chunks`, `window`,
`retries`, `verified`, `noise_bytes`, `bad_frames`, `elapsed_ms` (plus
`remote_name` on `get`).

Built-in target commands (`sbmc send <cmd>`):
- Core responder: `info`, `uptime`, `echo <text>`, `xfer-info`, `noise <n>`, `hang`, `panic`
- Bare-metal QEMU guest extras: `rev`, `selftest [<len>]`, `storm on`, `storm off`, `storm status`, `console <text>`

## 3. Zero-Dep MCP Server (`sbmc mcp`)

Start `sbmc mcp` over stdio (supports both newline-delimited JSON-RPC 2.0 and
`Content-Length` framing; endpoints come from CLI flags, `SBMC_*` env vars, or
per-call tool arguments; each `tools/call` returns `content`, `structuredContent`,
and `isError`). Exposed tools:

| Tool | Purpose |
|---|---|
| `sbmc_probe` | Framed `PING`/`PONG` liveness & RTT check over noisy UART |
| `sbmc_send` | Framed `CMD`/`RESP` target command execution |
| `sbmc_console` | Capture dirty UART0 console logs (`until`, `strip_frames`, `send`) |
| `sbmc_put` | Windowed CRC32+SHA-256 reliable upload (`--verify` optional) |
| `sbmc_get` | Windowed CRC32+SHA-256 reliable download & integrity check |
| `sbmc_qmp` | OOB QMP actions (`status`, `reset`, `quit`, `registers`, `hmc`, `screendump`, `raw`) |
| `sbmc_health` | Composite QMP + console + ctrl check with optional `recover: true` |

## 4. Local QEMU Dual-COM Lab & Unattended Auto-Bisect

From the `serial-bmc` repository root:

```bash
# Build bare-metal Multiboot1 guest and launch QEMU lab
eval "$(python3 qemu/launch_qemu.py start --run-dir /tmp/sbmc-qemu --shell)"
python3 qemu/launch_qemu.py status --run-dir /tmp/sbmc-qemu
python3 qemu/launch_qemu.py stop --run-dir /tmp/sbmc-qemu

# 4-stage live verification demo (baseline, noisy transfer, panic recovery, hang+QMP)
python3 qemu/run_demo.py

# Unattended dual-COM auto-bisect across synthetic firmware revisions:
# Full 3-fault suite (panic @ rev-5, HLT=1 hang @ rev-3, SRAM corrupt @ rev-6)
python3 qemu/run_bisect.py --json

# Targeted bisect for a single fault class
python3 qemu/run_bisect.py --fault panic   --revisions 8 --bad-rev 5 --window 4 --json
python3 qemu/run_bisect.py --fault hang    --revisions 8 --bad-rev 3 --window 4 --json
python3 qemu/run_bisect.py --fault corrupt --revisions 8 --bad-rev 6 --window 4 --json
```

## 5. Operational Playbooks

### Playbook A: Communicating Through Heavy `printk` Noise
1. Run `sbmc --json probe` or `sbmc --json send info` on `SBMC_CTRL`; inspect
   `noise_bytes`, `bad_frames`, and `attempts`.
2. Use `sbmc --json console --strip-frames` only on single-UART targets where
   frames and `printk` share one port.
3. Under heavy storms, tune `--timeout-ms 250`, `--retries 10`,
   `--chunk-size 128..200`, and `--window 1..4`.

### Playbook B: Reliable File Transfer Over Noisy UART
1. Upload with windowed ARQ + end-to-end CRC32 & SHA-256 verification:
   ```bash
   sbmc --json put --name firmware.bin --chunk-size 200 --window 4 --verify ./firmware.bin
   ```
2. Check target-side metadata (includes `crc` and `sha256`):
   ```bash
   sbmc --json send xfer-info
   ```
3. Read back and verify local integrity:
   ```bash
   sbmc --json get --chunk-size 200 --window 4 ./firmware.readback.bin
   ```

### Playbook C: Diagnosing & Recovering a Panicked or Hung Target
Always gather evidence **before** resetting the VM:

1. Check composite health:
   ```bash
   sbmc --json health --console-ms 350
   ```
   - `healthy`: all configured endpoints reachable.
   - `degraded`: QMP VM running, `ctrl` dead (kernel panic or CPU hang).
   - `stopped`: VM paused/stopped in QEMU (`qmp.running == false`).
   - `unreachable`: check QEMU process / socket paths.
2. Collect forensic evidence while wedged:
   - Dirty console panic check:
     ```bash
     sbmc --json console --duration-ms 500 --until "Kernel panic"
     ```
   - OOB vCPU register dump (confirms `HLT=1` and `EIP`/`RIP` on silent lockups):
     ```bash
     sbmc --json qmp registers
     ```
3. Recover Out-of-Band:
   ```bash
   sbmc --json health --recover --wait-boot-ms 5000
   ```
   Or manually: `sbmc --json qmp reset` followed by `sbmc --json probe --retries 10 --timeout-ms 250`.

### Playbook D: Unattended Firmware/Kernel Regression Bisection
When binary-searching across candidate kernel/firmware builds (`rev-0..rev-N-1`):
1. Confirm `lo = 0` passes (`good`) and `hi = N-1` fails (`bad`).
2. For each `mid = (lo + hi) // 2`:
   - Boot the candidate ELF in an isolated QEMU run directory (`launch_qemu.py start --kernel <elf>`).
   - Verify QMP running, COM1 `printk` liveness, COM2 `probe`, and revision ID (`send rev`).
   - Enable noise storm (`send storm on`), transfer test payload with `sbmc --json put --window 4 --verify`, and execute target `selftest <len>` + `sbmc --json get`.
   - On command failure/timeout: run `health`, `qmp registers` (`HLT=1`), and `console` to classify `panic` vs `hang_hlt`, then run `health --recover` to verify OOB QMP recovery before shutting down via `qmp quit`.
   - On survival: compare `selftest` CRC32 and `get` SHA-256/byte readback to catch silent `corrupt_response` regressions.
3. Advance `lo = mid` (`good`) or `hi = mid` (`bad`) until `lo + 1 == hi`; `hi` is the exact first bad revision.
