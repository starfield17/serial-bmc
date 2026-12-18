#define _POSIX_C_SOURCE 200809L

#include "sbmc_responder.h"

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#define DEMO_XFER_CAP 2048u

static uint8_t g_xfer_buf[DEMO_XFER_CAP];
static sbmc_responder_t g_resp;
static volatile sig_atomic_t g_stop = 0;

typedef struct {
    int fd;
    uint32_t start_ms;
    bool hung;
} demo_ctx_t;

static uint32_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0u;
    }
    return (uint32_t)((uint32_t)ts.tv_sec * 1000u + (uint32_t)(ts.tv_nsec / 1000000L));
}

static void on_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static void write_all(int fd, const uint8_t *data, size_t len) {
    size_t off = 0u;
    while (off < len) {
        ssize_t n = write(fd, data + off, len - off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (n == 0) {
            break;
        }
        off += (size_t)n;
    }
}

static void demo_write(void *ctx, const uint8_t *data, size_t len) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    write_all(d->fd, data, len);
}

static uint32_t demo_uptime(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    return now_ms() - d->start_ms;
}

static void demo_noise(void *ctx, uint32_t burst_bytes) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    static const char k_line[] = "[   4.200] printk: noisy-uart burst irq=42\n";
    size_t line_len = sizeof(k_line) - 1u;
    uint32_t sent = 0u;
    while (sent < burst_bytes) {
        size_t n = burst_bytes - sent;
        if (n > line_len) {
            n = line_len;
        }
        write_all(d->fd, (const uint8_t *)k_line, n);
        sent += (uint32_t)n;
    }
}

static void demo_hang(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    d->hung = true;
}

static void demo_panic(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    static const char k_panic[] = "\n[   9.999] Kernel panic - not syncing: sbmc manual trigger\n";
    write_all(d->fd, (const uint8_t *)k_panic, sizeof(k_panic) - 1u);
    d->hung = true;
}

static void serve_fd(demo_ctx_t *d, int fd, bool inject_banner_noise) {
    d->fd = fd;
    if (inject_banner_noise) {
        demo_noise(d, 86u);
    }
    uint8_t buf[256];
    while (!g_stop) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (n == 0) {
            break;
        }
        if (!d->hung) {
            sbmc_responder_feed_bytes(&g_resp, buf, (size_t)n);
        }
    }
}

int main(int argc, char **argv) {
    const char *unix_path = NULL;
    bool inject_noise = false;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--unix") == 0 && i + 1 < argc) {
            unix_path = argv[++i];
        } else if (strcmp(argv[i], "--noise") == 0) {
            inject_noise = true;
        } else if (strcmp(argv[i], "--help") == 0) {
            fprintf(stderr, "Usage: %s [--unix <sock-path>] [--noise]\n", argv[0]);
            return 0;
        } else {
            fprintf(stderr, "Unknown arg: %s\n", argv[i]);
            return 2;
        }
    }

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    signal(SIGPIPE, SIG_IGN);

    demo_ctx_t ctx;
    memset(&ctx, 0, sizeof(ctx));
    ctx.fd = STDOUT_FILENO;
    ctx.start_ms = now_ms();

    sbmc_target_ops_t ops;
    memset(&ops, 0, sizeof(ops));
    ops.ctx = &ctx;
    ops.write_bytes = demo_write;
    ops.uptime_ms = demo_uptime;
    ops.on_noise = demo_noise;
    ops.on_hang = demo_hang;
    ops.on_panic = demo_panic;

    sbmc_responder_init(&g_resp, &ops, "sbmc-posix-demo", g_xfer_buf, DEMO_XFER_CAP);

    if (!unix_path) {
        ctx.fd = STDOUT_FILENO;
        uint8_t buf[256];
        while (!g_stop) {
            ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));
            if (n <= 0) {
                break;
            }
            if (!ctx.hung) {
                sbmc_responder_feed_bytes(&g_resp, buf, (size_t)n);
            }
        }
        return 0;
    }

    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0) {
        perror("socket");
        return 1;
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    size_t plen = strlen(unix_path);
    if (plen >= sizeof(addr.sun_path)) {
        fprintf(stderr, "socket path too long\n");
        close(srv);
        return 1;
    }
    memcpy(addr.sun_path, unix_path, plen + 1u);
    unlink(unix_path);

    if (bind(srv, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("bind");
        close(srv);
        return 1;
    }
    if (listen(srv, 4) != 0) {
        perror("listen");
        close(srv);
        unlink(unix_path);
        return 1;
    }

    while (!g_stop) {
        int cli = accept(srv, NULL, NULL);
        if (cli < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        serve_fd(&ctx, cli, inject_noise);
        close(cli);
    }

    close(srv);
    unlink(unix_path);
    return 0;
}
