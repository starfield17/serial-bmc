/*
 * Bare-metal 32-bit x86 Multiboot1 guest for Serial-BMC (SBMC/1) QEMU lab.
 *
 * - COM1 (0x3F8, UART0): continuous noisy `printk`-style kernel console + raw panic/hang triggers
 * - COM2 (0x2F8, UART1): embedded freestanding C99 SBMC/1 responder (with optional noise storm)
 * - PIT channel 0 (0x40/0x43): interrupt-free monotonic millisecond clock
 * - OOB recovery: QEMU QMP `system_reset` cold-reboots the VM out of panic or `cli; hlt` hang
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "sbmc_proto.h"
#include "sbmc_responder.h"

#define COM1_BASE 0x3F8u
#define COM2_BASE 0x2F8u

#define PIT_CH0   0x40u
#define PIT_CMD   0x43u

#define XFER_BUF_CAP 16384u

extern void cpu_halt_forever(void);

/* --- x86 port I/O --- */

static inline void outb(uint16_t port, uint8_t val) {
    __asm__ volatile ("outb %0, %1" : : "a"(val), "Nd"(port));
}

static inline uint8_t inb(uint16_t port) {
    uint8_t ret;
    __asm__ volatile ("inb %1, %0" : "=a"(ret) : "Nd"(port));
    return ret;
}

static inline void cpu_pause(void) {
    __asm__ volatile ("pause");
}

/* --- PIT Channel 0 polling monotonic clock (1,193,182 Hz -> 1193 ticks/ms) --- */

static uint16_t g_pit_last = 0u;
static uint32_t g_pit_sub_ticks = 0u;
static uint32_t g_uptime_ms = 0u;

static uint16_t pit_read_count(void) {
    outb(PIT_CMD, 0x00u); /* Latch channel 0 */
    uint8_t lo = inb(PIT_CH0);
    uint8_t hi = inb(PIT_CH0);
    return (uint16_t)((uint16_t)lo | ((uint16_t)hi << 8));
}

static void pit_init(void) {
    /* Channel 0, lobyte/hibyte, mode 2 (rate generator), binary */
    outb(PIT_CMD, 0x34u);
    outb(PIT_CH0, 0xFFu);
    outb(PIT_CH0, 0xFFu);
    g_pit_last = pit_read_count();
    g_pit_sub_ticks = 0u;
    g_uptime_ms = 0u;
}

static uint32_t pit_poll_ms(void) {
    uint16_t now = pit_read_count();
    /* Down-counter wraps modulo 65536 */
    uint16_t delta = (uint16_t)(g_pit_last - now);
    g_pit_last = now;
    g_pit_sub_ticks += (uint32_t)delta;
    while (g_pit_sub_ticks >= 1193u) {
        g_pit_sub_ticks -= 1193u;
        g_uptime_ms++;
    }
    return g_uptime_ms;
}

static void spin_ms(uint32_t ms) {
    uint32_t start = pit_poll_ms();
    while ((uint32_t)(pit_poll_ms() - start) < ms) {
        cpu_pause();
    }
}

/* --- 16550A UART driver --- */

static void uart_init(uint16_t base) {
    outb((uint16_t)(base + 1u), 0x00u); /* Disable interrupts */
    outb((uint16_t)(base + 3u), 0x80u); /* Enable DLAB */
    outb((uint16_t)(base + 0u), 0x01u); /* Divisor = 1 (115200 baud) */
    outb((uint16_t)(base + 1u), 0x00u);
    outb((uint16_t)(base + 3u), 0x03u); /* 8N1 */
    outb((uint16_t)(base + 2u), 0xC7u); /* Enable FIFO, clear, 14-byte threshold */
    outb((uint16_t)(base + 4u), 0x0Bu); /* IRQs enabled, RTS/DSR set */
}

static inline bool uart_rx_ready(uint16_t base) {
    return (inb((uint16_t)(base + 5u)) & 0x01u) != 0u;
}

static inline uint8_t uart_getc(uint16_t base) {
    return inb(base);
}

static void uart_putc(uint16_t base, uint8_t c) {
    while ((inb((uint16_t)(base + 5u)) & 0x20u) == 0u) {
        cpu_pause();
    }
    outb(base, c);
}

static void uart_write(uint16_t base, const uint8_t *data, size_t len) {
    for (size_t i = 0u; i < len; i++) {
        uart_putc(base, data[i]);
    }
}

static void uart_puts(uint16_t base, const char *s) {
    while (*s != '\0') {
        uart_putc(base, (uint8_t)(*s));
        s++;
    }
}

static void uart_flush_tx(uint16_t base) {
    /* Wait for LSR bit 6 (TEMT: transmitter holding & shift registers empty) */
    while ((inb((uint16_t)(base + 5u)) & 0x40u) == 0u) {
        cpu_pause();
    }
}

/* --- Tiny freestanding string/number helpers --- */

static size_t fmt_u32(char *buf, uint32_t v) {
    char tmp[12];
    size_t n = 0u;
    if (v == 0u) {
        buf[0] = '0';
        return 1u;
    }
    while (v > 0u) {
        tmp[n++] = (char)('0' + (v % 10u));
        v /= 10u;
    }
    for (size_t i = 0u; i < n; i++) {
        buf[i] = tmp[n - 1u - i];
    }
    return n;
}

static size_t fmt_u32_pad3(char *buf, uint32_t v) {
    buf[0] = (char)('0' + ((v / 100u) % 10u));
    buf[1] = (char)('0' + ((v / 10u) % 10u));
    buf[2] = (char)('0' + (v % 10u));
    return 3u;
}

static size_t append_str(char *dst, size_t pos, size_t cap, const char *s) {
    while (*s != '\0' && pos < cap) {
        dst[pos++] = *s++;
    }
    return pos;
}

static size_t append_bytes(uint8_t *dst, size_t pos, size_t cap, const char *s) {
    while (*s != '\0' && pos < cap) {
        dst[pos++] = (uint8_t)(*s++);
    }
    return pos;
}

static bool streq_len(const char *a, size_t a_len, const char *b) {
    size_t i = 0u;
    while (b[i] != '\0') {
        if (i >= a_len || a[i] != b[i]) {
            return false;
        }
        i++;
    }
    return i == a_len;
}

static bool starts_with_len(const char *a, size_t a_len, const char *prefix) {
    size_t i = 0u;
    while (prefix[i] != '\0') {
        if (i >= a_len || a[i] != prefix[i]) {
            return false;
        }
        i++;
    }
    return true;
}

/* --- Printk noise generator --- */

static const char *const KLOG_TEMPLATES[] = {
    "klog: irq11 dma_ring refill ok err=0 seq=",
    "sched: cpu0 load=1.42 thermal=48C tick=",
    "pci0: bar0 0xfebd0000 link=up 1000Mb/s seq=",
    "ttyS0: fifo_rx=0 overrun=0 noise_burst=",
    "mm: page_alloc order=0 free=3912 seq=",
    "watchdog: feed_ok cpu0 drift_us=3 seq="
};

static uint32_t g_klog_seq = 0u;
static bool     g_storm_mode = false;
static uint32_t g_storm_tx_count = 0u;

static size_t format_printk_line(char *buf, size_t cap, const char *prefix) {
    uint32_t ms = pit_poll_ms();
    uint32_t sec = ms / 1000u;
    uint32_t rem = ms % 1000u;
    char num[12];
    size_t pos = 0u;

    pos = append_str(buf, pos, cap, "[");
    size_t slen = fmt_u32(num, sec);
    for (size_t pad = slen; pad < 5u && pos < cap; pad++) {
        buf[pos++] = ' ';
    }
    for (size_t i = 0u; i < slen && pos < cap; i++) {
        buf[pos++] = num[i];
    }
    pos = append_str(buf, pos, cap, ".");
    if (pos + 3u <= cap) {
        fmt_u32_pad3(&buf[pos], rem);
        pos += 3u;
    }
    pos = append_str(buf, pos, cap, "] ");
    pos = append_str(buf, pos, cap, prefix);
    slen = fmt_u32(num, g_klog_seq++);
    for (size_t i = 0u; i < slen && pos < cap; i++) {
        buf[pos++] = num[i];
    }
    if (pos < cap) {
        buf[pos++] = '\n';
    }
    return pos;
}

static void emit_printk_line(uint16_t uart_base) {
    char line[128];
    const char *tmpl = KLOG_TEMPLATES[g_klog_seq % (sizeof(KLOG_TEMPLATES) / sizeof(KLOG_TEMPLATES[0]))];
    size_t n = format_printk_line(line, sizeof(line), tmpl);
    uart_write(uart_base, (const uint8_t *)line, n);
}

static void emit_noise_bytes(uint16_t uart_base, uint32_t target_bytes) {
    uint32_t sent = 0u;
    while (sent < target_bytes) {
        char line[128];
        const char *tmpl = KLOG_TEMPLATES[g_klog_seq % (sizeof(KLOG_TEMPLATES) / sizeof(KLOG_TEMPLATES[0]))];
        size_t n = format_printk_line(line, sizeof(line), tmpl);
        uint32_t remain = target_bytes - sent;
        if ((uint32_t)n > remain) {
            n = (size_t)remain;
        }
        uart_write(uart_base, (const uint8_t *)line, n);
        sent += (uint32_t)n;
    }
}

/* --- Responder callbacks --- */

static sbmc_responder_t g_responder;
static uint8_t          g_xfer_buf[XFER_BUF_CAP];

static void target_write_bytes(void *ctx, const uint8_t *data, size_t len) {
    (void)ctx;

    if (g_storm_mode) {
        g_storm_tx_count++;

        /* Prepend realistic printk ASCII noise before every framed reply */
        emit_printk_line(COM2_BASE);

        /* Every 3rd storm reply: prepend a corrupt framed segment to exercise bad_frames + resync */
        if ((g_storm_tx_count % 3u) == 0u) {
            static const uint8_t bad_seg[] = {
                0x00u, 0x05u, 'S', 'B', 0x01u, 0xFFu, 0x00u
            };
            uart_write(COM2_BASE, bad_seg, sizeof(bad_seg));
        }

        /* Every 5th storm reply: intentionally mangle this single TX frame to exercise host ARQ retry */
        if ((g_storm_tx_count % 5u) == 0u && len > 6u) {
            uart_write(COM2_BASE, data, len - 4u);
            static const uint8_t corrupt_tail[] = { '!', '!', 0x00u };
            uart_write(COM2_BASE, corrupt_tail, sizeof(corrupt_tail));
            emit_printk_line(COM2_BASE);
            return;
        }
    }

    uart_write(COM2_BASE, data, len);

    if (g_storm_mode) {
        /* Append trailing printk noise immediately after EOF 0x00 */
        emit_printk_line(COM2_BASE);
    }
}

static uint32_t target_uptime_ms(void *ctx) {
    (void)ctx;
    return pit_poll_ms();
}

static void target_on_noise(void *ctx, uint32_t burst_bytes) {
    (void)ctx;
    if (burst_bytes > 16384u) {
        burst_bytes = 16384u;
    }
    emit_noise_bytes(COM1_BASE, burst_bytes);
    emit_noise_bytes(COM2_BASE, burst_bytes);
}

static void target_on_hang(void *ctx) {
    (void)ctx;
    uart_flush_tx(COM2_BASE);
    spin_ms(20u);

    uart_puts(COM1_BASE, "\n[HANG] watchdog: BUG: soft lockup - CPU#0 stuck! Executing cli; hlt\n");
    uart_flush_tx(COM1_BASE);
    spin_ms(20u);

    /* True CPU halt: QMP `info registers` shows HLT=1; only OOB QMP reset recovers */
    cpu_halt_forever();
}

static void target_on_panic(void *ctx) {
    (void)ctx;
    uart_flush_tx(COM2_BASE);
    spin_ms(20u);

    uart_puts(COM1_BASE, "\n[PANIC] Kernel panic - not syncing: manual trigger via sbmc\n");
    uart_puts(COM1_BASE, "[PANIC] CPU: 0 PID: 1 Comm: sbmc-guest Not tainted baremetal-x86\n");
    uart_puts(COM1_BASE, "[PANIC] Call Trace: target_on_panic -> sbmc_responder_feed_byte -> kmain\n");
    uart_puts(COM1_BASE, "[PANIC] ---[ end Kernel panic - not syncing: manual trigger via sbmc ]---\n");
    uart_flush_tx(COM1_BASE);

    /*
     * Permanently wedge the system: stop servicing COM2 (framed ctrl is dead)
     * and periodically repeat a panic heartbeat on COM1 so late-connecting
     * `sbmc console` / `sbmc health` probes still observe `Kernel panic`.
     */
    uint32_t last_panic_ms = pit_poll_ms();
    for (;;) {
        uint32_t now = pit_poll_ms();
        if ((uint32_t)(now - last_panic_ms) >= 150u) {
            last_panic_ms = now;
            uart_puts(COM1_BASE, "[PANIC] Kernel panic - CPU#0 wedged; awaiting OOB QMP system_reset\n");
        }
        cpu_pause();
    }
}

static int target_on_custom_cmd(void *ctx, const char *cmd, size_t cmd_len,
                                uint8_t *out_resp, size_t resp_cap, bool *is_err) {
    (void)ctx;
    if (streq_len(cmd, cmd_len, "storm on")) {
        g_storm_mode = true;
        g_storm_tx_count = 0u;
        *is_err = false;
        return (int)append_bytes(out_resp, 0u, resp_cap, "ok:storm=on");
    }
    if (streq_len(cmd, cmd_len, "storm off")) {
        g_storm_mode = false;
        *is_err = false;
        return (int)append_bytes(out_resp, 0u, resp_cap, "ok:storm=off");
    }
    if (streq_len(cmd, cmd_len, "storm status")) {
        *is_err = false;
        return (int)append_bytes(out_resp, 0u, resp_cap, g_storm_mode ? "storm=on" : "storm=off");
    }
    if (starts_with_len(cmd, cmd_len, "console ")) {
        uart_puts(COM1_BASE, "[USER] ");
        uart_write(COM1_BASE, (const uint8_t *)(cmd + 8u), cmd_len - 8u);
        uart_putc(COM1_BASE, '\n');
        *is_err = false;
        return (int)append_bytes(out_resp, 0u, resp_cap, "ok:console");
    }
    return -1;
}

/* --- Console (COM1) raw command parser for manual panic/hang trigger --- */

static char   g_com1_line[32];
static size_t g_com1_len = 0u;

static void poll_console_rx(void) {
    while (uart_rx_ready(COM1_BASE)) {
        uint8_t c = uart_getc(COM1_BASE);
        if (c == '\r' || c == '\n') {
            if (streq_len(g_com1_line, g_com1_len, "panic")) {
                g_com1_len = 0u;
                target_on_panic(NULL);
            } else if (streq_len(g_com1_line, g_com1_len, "hang")) {
                g_com1_len = 0u;
                target_on_hang(NULL);
            }
            g_com1_len = 0u;
        } else if (g_com1_len + 1u < sizeof(g_com1_line)) {
            g_com1_line[g_com1_len++] = (char)c;
        }
    }
}

/* --- Kernel entry point --- */

void kmain(void) {
    pit_init();
    uart_init(COM1_BASE);
    uart_init(COM2_BASE);

    uart_puts(COM1_BASE, "\n=== Serial-BMC Bare-Metal QEMU Guest (x86 Multiboot1 / SBMC/1) ===\n");
    uart_puts(COM1_BASE, "[    0.000] boot: COM1=0x3F8 (noisy printk console) COM2=0x2F8 (SBMC/1 ctrl)\n");

    sbmc_target_ops_t ops;
    ops.ctx = NULL;
    ops.write_bytes = target_write_bytes;
    ops.uptime_ms = target_uptime_ms;
    ops.on_noise = target_on_noise;
    ops.on_hang = target_on_hang;
    ops.on_panic = target_on_panic;
    ops.on_custom_cmd = target_on_custom_cmd;

    sbmc_responder_init(&g_responder, &ops, "sbmc-qemu-baremetal", g_xfer_buf, XFER_BUF_CAP);
    sbmc_responder_emit_event(&g_responder, "boot:ready");

    uint32_t last_com1_ms = pit_poll_ms();
    uint32_t last_com2_ms = last_com1_ms;

    for (;;) {
        /* Always drain COM2 (framed SBMC/1) with highest priority */
        while (uart_rx_ready(COM2_BASE)) {
            sbmc_responder_feed_byte(&g_responder, uart_getc(COM2_BASE));
        }

        poll_console_rx();

        uint32_t now = pit_poll_ms();

        /* Continuous printk chatter on UART0 (COM1) */
        if ((uint32_t)(now - last_com1_ms) >= 120u) {
            last_com1_ms = now;
            emit_printk_line(COM1_BASE);
        }

        /* Ambient or storm printk leakage on UART1 (COM2) */
        uint32_t com2_interval = g_storm_mode ? 40u : 350u;
        if ((uint32_t)(now - last_com2_ms) >= com2_interval) {
            last_com2_ms = now;
            emit_printk_line(COM2_BASE);
        }

        cpu_pause();
    }
}
