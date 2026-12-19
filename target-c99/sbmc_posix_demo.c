#define _DEFAULT_SOURCE
#define _POSIX_C_SOURCE 200809L

#include "sbmc_responder.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#ifndef SBMC_DEFAULT_BANNER
#define SBMC_DEFAULT_BANNER "sbmc-posix-demo"
#endif

#define DEMO_XFER_CAP       65536u
#define EXEC_SPOOL_CAP      (4u * 1024u * 1024u)
#define EXEC_DEFAULT_TIMEOUT_S 15u
#define EXEC_MAX_TIMEOUT_S     300u
#define EXEC_DEFAULT_SPOOL  "/tmp/sbmc-last-out.bin"

static uint8_t g_xfer_buf[DEMO_XFER_CAP];
static sbmc_responder_t g_resp;
static volatile sig_atomic_t g_stop = 0;

typedef struct {
    int fd;
    bool is_tty;
    bool io_err;
    uint32_t start_ms;
    bool hung;
    bool storm_mode;
    uint32_t storm_tx_count;
    bool enable_exec;
    uint32_t exec_timeout_ms;
    const char *spool_path;
} demo_ctx_t;

static uint32_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0u;
    }
    return (uint32_t)((uint64_t)ts.tv_sec * 1000u + (uint64_t)(ts.tv_nsec / 1000000L));
}

static uint64_t now_ms64(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0u;
    }
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)(ts.tv_nsec / 1000000L);
}

static void sleep_ms(uint32_t ms) {
    struct timespec req;
    req.tv_sec = (time_t)(ms / 1000u);
    req.tv_nsec = (long)((ms % 1000u) * 1000000u);
    while (nanosleep(&req, &req) != 0 && errno == EINTR && !g_stop) {
    }
}

static void on_sig(int sig) {
    (void)sig;
    g_stop = 1;
}

static bool parse_u64_len(const char *s, size_t len, uint64_t *out) {
    if (!s || len == 0u || !out) {
        return false;
    }
    uint64_t v = 0u;
    for (size_t i = 0u; i < len; i++) {
        char c = s[i];
        if (c < '0' || c > '9') {
            return false;
        }
        uint64_t d = (uint64_t)(c - '0');
        if (v > (0xFFFFFFFFFFFFFFFFULL - d) / 10u) {
            return false;
        }
        v = v * 10u + d;
    }
    *out = v;
    return true;
}

static bool parse_u32_cstr(const char *s, uint32_t *out) {
    if (!s || !out) {
        return false;
    }
    uint64_t v = 0u;
    if (!parse_u64_len(s, strlen(s), &v) || v > 0xFFFFFFFFu) {
        return false;
    }
    *out = (uint32_t)v;
    return true;
}

static bool streq_len(const char *a, size_t a_len, const char *lit) {
    size_t lit_len = strlen(lit);
    return (a_len == lit_len) && (memcmp(a, lit, lit_len) == 0);
}

static bool starts_with_len(const char *a, size_t a_len, const char *prefix) {
    size_t p_len = strlen(prefix);
    return (a_len >= p_len) && (memcmp(a, prefix, p_len) == 0);
}

static size_t append_str(uint8_t *dst, size_t pos, size_t cap, const char *s) {
    if (!s) {
        return pos;
    }
    while (*s != '\0' && pos < cap) {
        dst[pos++] = (uint8_t)(*s++);
    }
    return pos;
}

static size_t append_u64(uint8_t *dst, size_t pos, size_t cap, uint64_t v) {
    char tmp[24];
    size_t n = 0u;
    if (v == 0u) {
        tmp[n++] = '0';
    } else {
        while (v > 0u && n < sizeof(tmp)) {
            tmp[n++] = (char)('0' + (v % 10u));
            v /= 10u;
        }
    }
    while (n > 0u && pos < cap) {
        dst[pos++] = (uint8_t)tmp[--n];
    }
    return pos;
}

static size_t append_hex_bytes(uint8_t *dst, size_t pos, size_t cap, const uint8_t *src, size_t len) {
    static const char k_hex[] = "0123456789abcdef";
    for (size_t i = 0u; i < len && (pos + 2u) <= cap; i++) {
        dst[pos++] = (uint8_t)k_hex[(src[i] >> 4) & 0x0Fu];
        dst[pos++] = (uint8_t)k_hex[src[i] & 0x0Fu];
    }
    return pos;
}

static size_t append_hex32(uint8_t *dst, size_t pos, size_t cap, uint32_t v) {
    static const char k_hex[] = "0123456789abcdef";
    pos = append_str(dst, pos, cap, "0x");
    for (int shift = 28; shift >= 0 && pos < cap; shift -= 4) {
        dst[pos++] = (uint8_t)k_hex[(v >> (unsigned)shift) & 0x0Fu];
    }
    return pos;
}

static bool write_all_fd(int fd, const uint8_t *data, size_t len) {
    size_t off = 0u;
    while (off < len) {
        ssize_t n = write(fd, data + off, len - off);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                sleep_ms(1u);
                continue;
            }
            return false;
        }
        if (n == 0) {
            return false;
        }
        off += (size_t)n;
    }
    return true;
}

static void write_all(demo_ctx_t *d, const uint8_t *data, size_t len) {
    if (!write_all_fd(d->fd, data, len)) {
        d->io_err = true;
    }
}

static void emit_printk_line(demo_ctx_t *d) {
    static const char k_line[] = "[   4.200] printk: noisy-uart burst irq=42\n";
    write_all(d, (const uint8_t *)k_line, sizeof(k_line) - 1u);
}

static void demo_write(void *ctx, const uint8_t *data, size_t len) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;

    if (d->storm_mode) {
        d->storm_tx_count++;

        /* Prepend realistic printk ASCII noise before every framed reply */
        emit_printk_line(d);

        /* Every 3rd storm reply: prepend corrupt segment to exercise bad_frames + resync */
        if ((d->storm_tx_count % 3u) == 0u) {
            static const uint8_t bad_seg[] = {
                0x00u, 0x05u, 'S', 'B', 0x01u, 0xFFu, 0x00u
            };
            write_all(d, bad_seg, sizeof(bad_seg));
        }

        /* Every 5th storm reply: intentionally mangle this single TX frame to exercise ARQ retry */
        if ((d->storm_tx_count % 5u) == 0u && len > 6u) {
            write_all(d, data, len - 4u);
            static const uint8_t corrupt_tail[] = { '!', '!', 0x00u };
            write_all(d, corrupt_tail, sizeof(corrupt_tail));
            emit_printk_line(d);
            return;
        }
    }

    write_all(d, data, len);

    if (d->storm_mode) {
        emit_printk_line(d);
    }
}

static uint32_t demo_uptime(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    return now_ms() - d->start_ms;
}

static void demo_noise(void *ctx, uint32_t burst_bytes) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    static const char k_line[] = "[   4.200] printk: noisy-uart burst irq=42\n";
    size_t line_len = sizeof(k_line) - 1u;
    if (burst_bytes > 16384u) {
        burst_bytes = 16384u;
    }
    uint32_t sent = 0u;
    while (sent < burst_bytes && !d->io_err) {
        size_t n = burst_bytes - sent;
        if (n > line_len) {
            n = line_len;
        }
        write_all(d, (const uint8_t *)k_line, n);
        sent += (uint32_t)n;
    }
}

static void demo_hang(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    if (d->is_tty) {
        (void)tcdrain(d->fd);
    }
    d->hung = true;
}

static void demo_panic(void *ctx) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;
    static const char k_panic[] = "\n[   9.999] Kernel panic - not syncing: sbmc manual trigger\n";
    write_all(d, (const uint8_t *)k_panic, sizeof(k_panic) - 1u);
    if (d->is_tty) {
        (void)tcdrain(d->fd);
    }
    d->hung = true;
}

/* --- Custom hosted commands (--enable-exec: sh, stage-get, stage-last, save-put, append-put) --- */

static size_t split_tokens(const char *s, size_t len,
                           const char *toks[4], size_t tok_lens[4]) {
    size_t count = 0u;
    size_t i = 0u;
    while (i < len && count < 4u) {
        while (i < len && (s[i] == ' ' || s[i] == '\t')) {
            i++;
        }
        if (i >= len) {
            break;
        }
        size_t start = i;
        while (i < len && s[i] != ' ' && s[i] != '\t') {
            i++;
        }
        toks[count] = s + start;
        tok_lens[count] = i - start;
        count++;
    }
    return count;
}

static int handle_cmd_sh(demo_ctx_t *d, const char *shell_cmd, size_t shell_len,
                         uint8_t *out_resp, size_t resp_cap, bool *is_err) {
    if (!d->enable_exec) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:exec-disabled");
    }
    while (shell_len > 0u && (*shell_cmd == ' ' || *shell_cmd == '\t')) {
        shell_cmd++;
        shell_len--;
    }
    if (shell_len == 0u || shell_len >= 512u) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:bad-sh-cmd");
    }

    char cmd_cstr[512];
    memcpy(cmd_cstr, shell_cmd, shell_len);
    cmd_cstr[shell_len] = '\0';

    int pipefd[2];
    if (pipe(pipefd) != 0) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:pipe-failed");
    }
    (void)fcntl(pipefd[0], F_SETFD, FD_CLOEXEC);
    (void)fcntl(pipefd[1], F_SETFD, FD_CLOEXEC);

    pid_t pid = fork();
    if (pid < 0) {
        close(pipefd[0]);
        close(pipefd[1]);
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:fork-failed");
    }

    if (pid == 0) {
        /* Child process: new process group so timeout kills entire subtree */
        (void)setpgid(0, 0);

        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            (void)dup2(devnull, STDIN_FILENO);
            if (devnull > STDERR_FILENO) {
                close(devnull);
            }
        }
        (void)dup2(pipefd[1], STDOUT_FILENO);
        (void)dup2(pipefd[1], STDERR_FILENO);
        close(pipefd[0]);
        close(pipefd[1]);
        if (d->fd > STDERR_FILENO) {
            close(d->fd);
        }

        execl("/bin/sh", "sh", "-c", cmd_cstr, (char *)NULL);
        _exit(127);
    }

    /* Parent */
    (void)setpgid(pid, pid);
    close(pipefd[1]);
    int pflags = fcntl(pipefd[0], F_GETFL, 0);
    if (pflags >= 0) {
        (void)fcntl(pipefd[0], F_SETFL, pflags | O_NONBLOCK);
    }

    int spool_fd = open(d->spool_path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    uint8_t preview[SBMC_MAX_PAYLOAD];
    size_t preview_len = 0u;
    uint64_t spool_bytes = 0u;
    bool spool_truncated = false;
    bool timed_out = false;
    bool pipe_eof = false;

    uint64_t deadline = now_ms64() + (uint64_t)d->exec_timeout_ms;
    uint8_t rbuf[4096];

    while (!pipe_eof && !g_stop) {
        uint64_t now = now_ms64();
        if (now >= deadline) {
            timed_out = true;
            break;
        }
        uint64_t rem = deadline - now;
        int wait_ms = (rem > 100u) ? 100 : (int)rem;

        struct pollfd pfd;
        pfd.fd = pipefd[0];
        pfd.events = POLLIN | POLLHUP | POLLERR;
        pfd.revents = 0;

        int pr = poll(&pfd, 1, wait_ms);
        if (pr < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (pr == 0) {
            continue;
        }

        for (;;) {
            ssize_t n = read(pipefd[0], rbuf, sizeof(rbuf));
            if (n > 0) {
                size_t got = (size_t)n;
                if (preview_len < sizeof(preview)) {
                    size_t take = sizeof(preview) - preview_len;
                    if (take > got) {
                        take = got;
                    }
                    memcpy(preview + preview_len, rbuf, take);
                    preview_len += take;
                }
                if (spool_fd >= 0) {
                    if (spool_bytes < (uint64_t)EXEC_SPOOL_CAP) {
                        uint64_t cap_rem = (uint64_t)EXEC_SPOOL_CAP - spool_bytes;
                        size_t wlen = (got > cap_rem) ? (size_t)cap_rem : got;
                        if (wlen < got) {
                            spool_truncated = true;
                        }
                        if (wlen > 0u && write_all_fd(spool_fd, rbuf, wlen)) {
                            spool_bytes += (uint64_t)wlen;
                        }
                    } else {
                        spool_truncated = true;
                    }
                } else {
                    spool_bytes += (uint64_t)got;
                }
            } else if (n == 0) {
                pipe_eof = true;
                break;
            } else {
                if (errno == EINTR) {
                    continue;
                }
                if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    break;
                }
                pipe_eof = true;
                break;
            }
        }
    }

    close(pipefd[0]);
    if (spool_fd >= 0) {
        close(spool_fd);
    }

    int wstatus = 0;
    bool reaped = false;
    if (!timed_out) {
        /* Wait for child exit up to remaining deadline */
        for (;;) {
            pid_t r = waitpid(pid, &wstatus, WNOHANG);
            if (r == pid) {
                reaped = true;
                break;
            }
            if (r < 0) {
                if (errno == EINTR) {
                    continue;
                }
                reaped = true;
                break;
            }
            if (now_ms64() >= deadline || g_stop) {
                timed_out = true;
                break;
            }
            sleep_ms(10u);
        }
    }

    if (timed_out && !reaped) {
        (void)kill(-pid, SIGTERM);
        uint64_t kill_deadline = now_ms64() + 200u;
        while (now_ms64() < kill_deadline) {
            pid_t r = waitpid(pid, &wstatus, WNOHANG);
            if (r == pid || (r < 0 && errno != EINTR)) {
                reaped = true;
                break;
            }
            sleep_ms(10u);
        }
        if (!reaped) {
            (void)kill(-pid, SIGKILL);
            while (waitpid(pid, &wstatus, 0) < 0 && errno == EINTR) {
            }
        }
    }

    int rc = 0;
    if (timed_out) {
        rc = 124;
    } else if (WIFEXITED(wstatus)) {
        rc = WEXITSTATUS(wstatus);
    } else if (WIFSIGNALED(wstatus)) {
        rc = 128 + WTERMSIG(wstatus);
    } else {
        rc = 1;
    }

    /* Trim single trailing newline from preview only? No, preserve exact preview bytes except NUL */
    for (size_t i = 0u; i < preview_len; i++) {
        if (preview[i] == 0u) {
            preview[i] = (uint8_t)'.';
        }
    }

    /* Build header and decide whether preview is truncated */
    uint8_t hdr[96];
    size_t hpos = 0u;
    hpos = append_str(hdr, hpos, sizeof(hdr), "rc=");
    hpos = append_u64(hdr, hpos, sizeof(hdr), (uint64_t)(rc < 0 ? 1 : rc));
    hpos = append_str(hdr, hpos, sizeof(hdr), " bytes=");
    hpos = append_u64(hdr, hpos, sizeof(hdr), spool_bytes);
    if (timed_out) {
        hpos = append_str(hdr, hpos, sizeof(hdr), " timeout");
    }

    size_t full_needed = hpos + (preview_len > 0u ? (1u + preview_len) : 0u);
    bool is_truncated = spool_truncated || ((uint64_t)preview_len < spool_bytes) || (full_needed > resp_cap);
    if (is_truncated) {
        hpos = append_str(hdr, hpos, sizeof(hdr), " truncated");
    }

    size_t pos = 0u;
    if (hpos > resp_cap) {
        hpos = resp_cap;
    }
    memcpy(out_resp, hdr, hpos);
    pos = hpos;

    if (preview_len > 0u && pos + 1u < resp_cap) {
        out_resp[pos++] = (uint8_t)'\n';
        size_t avail = resp_cap - pos;
        size_t copy_len = (preview_len < avail) ? preview_len : avail;
        memcpy(out_resp + pos, preview, copy_len);
        pos += copy_len;
    }

    *is_err = false;
    return (int)pos;
}

static int handle_cmd_stage(demo_ctx_t *d, const char *path_str, size_t path_len,
                            uint64_t offset, bool has_req_len, uint64_t req_len,
                            uint8_t *out_resp, size_t resp_cap, bool *is_err) {
    if (!d->enable_exec) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:exec-disabled");
    }
    if (path_len == 0u || path_len >= 512u) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:bad-path");
    }

    char path_cstr[512];
    memcpy(path_cstr, path_str, path_len);
    path_cstr[path_len] = '\0';

    int fd = open(path_cstr, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:open-failed");
    }

    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:stat-failed");
    }
    uint64_t file_size = (st.st_size > 0) ? (uint64_t)st.st_size : 0u;
    if (offset > file_size) {
        close(fd);
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:offset-out-of-range");
    }

    uint64_t avail = file_size - offset;
    uint32_t to_read = DEMO_XFER_CAP;
    if (has_req_len && req_len < (uint64_t)to_read) {
        to_read = (uint32_t)req_len;
    }
    if (avail < (uint64_t)to_read) {
        to_read = (uint32_t)avail;
    }

    if (offset > 0u) {
        if (lseek(fd, (off_t)offset, SEEK_SET) == (off_t)-1) {
            close(fd);
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap, "err:seek-failed");
        }
    }

    uint32_t got = 0u;
    while (got < to_read) {
        ssize_t n = read(fd, g_xfer_buf + got, to_read - got);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(fd);
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap, "err:read-failed");
        }
        if (n == 0) {
            break;
        }
        got += (uint32_t)n;
    }
    close(fd);

    /* Populate responder's stored transfer slot for XFER_STAT + windowed XFER_READ_REQ */
    g_resp.xfer_active = false;
    g_resp.xfer_complete = true;
    g_resp.xfer_stored_len = got;
    g_resp.xfer_stored_crc = sbmc_crc32(g_xfer_buf, got);
    sbmc_sha256(g_xfer_buf, got, g_resp.xfer_stored_sha256);

    const char *base = path_cstr;
    for (size_t i = 0u; path_cstr[i] != '\0'; i++) {
        if (path_cstr[i] == '/') {
            base = path_cstr + i + 1u;
        }
    }
    if (*base == '\0') {
        base = "staged.bin";
    }
    size_t blen = strlen(base);
    if (blen > SBMC_XFER_NAME_MAX) {
        blen = SBMC_XFER_NAME_MAX;
    }
    memcpy(g_resp.xfer_name, base, blen);
    g_resp.xfer_name[blen] = '\0';

    uint64_t eof = ((offset + (uint64_t)got) >= file_size) ? 1u : 0u;

    size_t pos = 0u;
    pos = append_str(out_resp, pos, resp_cap, "ok file_size=");
    pos = append_u64(out_resp, pos, resp_cap, file_size);
    pos = append_str(out_resp, pos, resp_cap, " offset=");
    pos = append_u64(out_resp, pos, resp_cap, offset);
    pos = append_str(out_resp, pos, resp_cap, " len=");
    pos = append_u64(out_resp, pos, resp_cap, (uint64_t)got);
    pos = append_str(out_resp, pos, resp_cap, " eof=");
    pos = append_u64(out_resp, pos, resp_cap, eof);
    pos = append_str(out_resp, pos, resp_cap, " sha256=");
    pos = append_hex_bytes(out_resp, pos, resp_cap, g_resp.xfer_stored_sha256, SBMC_SHA256_LEN);

    *is_err = false;
    return (int)pos;
}

static int handle_cmd_save_put(demo_ctx_t *d, const char *path_str, size_t path_len,
                               bool is_append, uint8_t *out_resp, size_t resp_cap, bool *is_err) {
    if (!d->enable_exec) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:exec-disabled");
    }
    if (!g_resp.xfer_complete) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:no-xfer");
    }
    if (path_len == 0u || path_len >= 512u) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:bad-path");
    }

    char path_cstr[512];
    memcpy(path_cstr, path_str, path_len);
    path_cstr[path_len] = '\0';

    int oflags = O_WRONLY | O_CREAT | O_CLOEXEC | (is_append ? O_APPEND : O_TRUNC);
    int fd = open(path_cstr, oflags, 0644);
    if (fd < 0) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:open-failed");
    }

    if (g_resp.xfer_stored_len > 0u && !write_all_fd(fd, g_xfer_buf, g_resp.xfer_stored_len)) {
        close(fd);
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap, "err:write-failed");
    }

    struct stat st;
    uint64_t total_size = (uint64_t)g_resp.xfer_stored_len;
    if (fstat(fd, &st) == 0 && st.st_size >= 0) {
        total_size = (uint64_t)st.st_size;
    }
    close(fd);

    size_t pos = 0u;
    pos = append_str(out_resp, pos, resp_cap, "ok bytes=");
    pos = append_u64(out_resp, pos, resp_cap, (uint64_t)g_resp.xfer_stored_len);
    pos = append_str(out_resp, pos, resp_cap, " total=");
    pos = append_u64(out_resp, pos, resp_cap, total_size);

    *is_err = false;
    return (int)pos;
}

static int demo_custom_cmd(void *ctx, const char *cmd, size_t cmd_len,
                           uint8_t *out_resp, size_t resp_cap, bool *is_err) {
    demo_ctx_t *d = (demo_ctx_t *)ctx;

    if (streq_len(cmd, cmd_len, "rev")) {
        *is_err = false;
        return (int)append_str(out_resp, 0u, resp_cap, "rev=0");
    }

    if (streq_len(cmd, cmd_len, "selftest") || starts_with_len(cmd, cmd_len, "selftest ")) {
        uint64_t check_len = 256u;
        if (cmd_len > 9u) {
            if (!parse_u64_len(cmd + 9u, cmd_len - 9u, &check_len)
                || check_len == 0u || check_len > (uint64_t)DEMO_XFER_CAP) {
                *is_err = true;
                return (int)append_str(out_resp, 0u, resp_cap, "err:bad-selftest-len");
            }
        }
        uint32_t crc = sbmc_crc32(g_xfer_buf, (size_t)check_len);
        size_t pos = 0u;
        pos = append_str(out_resp, pos, resp_cap, "selftest=ok rev=0 len=");
        pos = append_u64(out_resp, pos, resp_cap, check_len);
        pos = append_str(out_resp, pos, resp_cap, " crc32=");
        pos = append_hex32(out_resp, pos, resp_cap, crc);
        *is_err = false;
        return (int)pos;
    }

    if (streq_len(cmd, cmd_len, "storm on")) {
        d->storm_mode = true;
        d->storm_tx_count = 0u;
        *is_err = false;
        return (int)append_str(out_resp, 0u, resp_cap, "ok:storm=on");
    }
    if (streq_len(cmd, cmd_len, "storm off")) {
        d->storm_mode = false;
        *is_err = false;
        return (int)append_str(out_resp, 0u, resp_cap, "ok:storm=off");
    }
    if (streq_len(cmd, cmd_len, "storm status")) {
        *is_err = false;
        return (int)append_str(out_resp, 0u, resp_cap, d->storm_mode ? "storm=on" : "storm=off");
    }

    if (starts_with_len(cmd, cmd_len, "sh ")) {
        return handle_cmd_sh(d, cmd + 3u, cmd_len - 3u, out_resp, resp_cap, is_err);
    }
    if (streq_len(cmd, cmd_len, "sh")) {
        *is_err = true;
        return (int)append_str(out_resp, 0u, resp_cap,
                               d->enable_exec ? "err:bad-sh-cmd" : "err:exec-disabled");
    }

    if (starts_with_len(cmd, cmd_len, "stage-get ") || streq_len(cmd, cmd_len, "stage-get")) {
        const char *toks[4];
        size_t tlens[4];
        size_t nt = split_tokens(cmd, cmd_len, toks, tlens);
        if (nt < 2u || nt > 4u) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap,
                                   d->enable_exec ? "err:usage:stage-get <path> [offset] [len]"
                                                  : "err:exec-disabled");
        }
        uint64_t offset = 0u;
        uint64_t req_len = 0u;
        bool has_len = false;
        if (nt >= 3u && !parse_u64_len(toks[2], tlens[2], &offset)) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap, "err:bad-offset");
        }
        if (nt >= 4u) {
            if (!parse_u64_len(toks[3], tlens[3], &req_len)) {
                *is_err = true;
                return (int)append_str(out_resp, 0u, resp_cap, "err:bad-len");
            }
            has_len = true;
        }
        return handle_cmd_stage(d, toks[1], tlens[1], offset, has_len, req_len,
                                out_resp, resp_cap, is_err);
    }

    if (starts_with_len(cmd, cmd_len, "stage-last ") || streq_len(cmd, cmd_len, "stage-last")) {
        const char *toks[4];
        size_t tlens[4];
        size_t nt = split_tokens(cmd, cmd_len, toks, tlens);
        if (nt < 1u || nt > 3u) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap,
                                   d->enable_exec ? "err:usage:stage-last [offset] [len]"
                                                  : "err:exec-disabled");
        }
        uint64_t offset = 0u;
        uint64_t req_len = 0u;
        bool has_len = false;
        if (nt >= 2u && !parse_u64_len(toks[1], tlens[1], &offset)) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap, "err:bad-offset");
        }
        if (nt >= 3u) {
            if (!parse_u64_len(toks[2], tlens[2], &req_len)) {
                *is_err = true;
                return (int)append_str(out_resp, 0u, resp_cap, "err:bad-len");
            }
            has_len = true;
        }
        return handle_cmd_stage(d, d->spool_path, strlen(d->spool_path),
                                offset, has_len, req_len, out_resp, resp_cap, is_err);
    }

    if (starts_with_len(cmd, cmd_len, "save-put ") || streq_len(cmd, cmd_len, "save-put")) {
        const char *toks[4];
        size_t tlens[4];
        size_t nt = split_tokens(cmd, cmd_len, toks, tlens);
        if (nt != 2u) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap,
                                   d->enable_exec ? "err:usage:save-put <path>"
                                                  : "err:exec-disabled");
        }
        return handle_cmd_save_put(d, toks[1], tlens[1], false, out_resp, resp_cap, is_err);
    }

    if (starts_with_len(cmd, cmd_len, "append-put ") || streq_len(cmd, cmd_len, "append-put")) {
        const char *toks[4];
        size_t tlens[4];
        size_t nt = split_tokens(cmd, cmd_len, toks, tlens);
        if (nt != 2u) {
            *is_err = true;
            return (int)append_str(out_resp, 0u, resp_cap,
                                   d->enable_exec ? "err:usage:append-put <path>"
                                                  : "err:exec-disabled");
        }
        return handle_cmd_save_put(d, toks[1], tlens[1], true, out_resp, resp_cap, is_err);
    }

    return -1;
}

/* --- Serial TTY raw binary configuration --- */

static bool baud_to_speed(uint32_t baud, speed_t *out) {
    switch (baud) {
    case 9600u:   *out = B9600;   return true;
    case 19200u:  *out = B19200;  return true;
    case 38400u:  *out = B38400;  return true;
    case 57600u:  *out = B57600;  return true;
    case 115200u: *out = B115200; return true;
#ifdef B230400
    case 230400u: *out = B230400; return true;
#endif
#ifdef B460800
    case 460800u: *out = B460800; return true;
#endif
#ifdef B921600
    case 921600u: *out = B921600; return true;
#endif
    default:
        return false;
    }
}

static int open_and_configure_tty(const char *path, speed_t speed) {
    int fd = open(path, O_RDWR | O_NOCTTY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return -1;
    }

    int flags = fcntl(fd, F_GETFL, 0);
    if (flags >= 0) {
        (void)fcntl(fd, F_SETFL, flags & ~O_NONBLOCK);
    }

    struct termios tio;
    if (tcgetattr(fd, &tio) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }

    cfmakeraw(&tio);

    /* 8N1, local line, enable receiver, no DTR drop on close, no HW flow control */
    tio.c_cflag &= ~(tcflag_t)(CSIZE | PARENB | PARODD | CSTOPB | HUPCL);
#ifdef CRTSCTS
    tio.c_cflag &= ~(tcflag_t)CRTSCTS;
#endif
    tio.c_cflag |= (tcflag_t)(CS8 | CLOCAL | CREAD);

    /* No software flow control (0x11/0x13 must pass verbatim) or line translations */
    tio.c_iflag &= ~(tcflag_t)(IXON | IXOFF | IXANY | ICRNL | INLCR | IGNCR
                               | ISTRIP | INPCK | BRKINT | PARMRK);
    tio.c_oflag &= ~(tcflag_t)(OPOST | ONLCR);
    tio.c_lflag &= ~(tcflag_t)(ICANON | ECHO | ECHOE | ECHOK | ECHONL | ISIG | IEXTEN);

    /* 100ms read timeout so SIGINT/SIGTERM is responsive without busy-spinning */
    tio.c_cc[VMIN] = 0;
    tio.c_cc[VTIME] = 1;

    if (cfsetispeed(&tio, speed) != 0 || cfsetospeed(&tio, speed) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }

    if (tcsetattr(fd, TCSANOW, &tio) != 0) {
        int saved = errno;
        close(fd);
        errno = saved;
        return -1;
    }

    (void)tcflush(fd, TCIOFLUSH);
    return fd;
}

static void serve_stream_fd(demo_ctx_t *d, int fd, bool inject_banner_noise) {
    d->fd = fd;
    d->is_tty = false;
    d->io_err = false;
    if (inject_banner_noise) {
        demo_noise(d, 86u);
    }
    uint8_t buf[256];
    while (!g_stop && !d->io_err) {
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

static void serve_tty_loop(demo_ctx_t *d, const char *serial_path,
                           uint32_t baud, speed_t speed, bool inject_banner_noise) {
    while (!g_stop) {
        int fd = open_and_configure_tty(serial_path, speed);
        if (fd < 0) {
            fprintf(stderr, "sbmc: failed to open %s: %s (retrying...)\n",
                    serial_path, strerror(errno));
            sleep_ms(200u);
            continue;
        }

        d->fd = fd;
        d->is_tty = true;
        d->io_err = false;
        fprintf(stderr, "sbmc: serving %s @ %u 8N1 raw (cap=%u exec=%s)\n",
                serial_path, baud, DEMO_XFER_CAP, d->enable_exec ? "on" : "off");

        if (inject_banner_noise) {
            demo_noise(d, 86u);
        }
        sbmc_responder_emit_event(&g_resp, "boot:ready");

        uint8_t buf[256];
        unsigned fast_zero_streak = 0u;

        while (!g_stop && !d->io_err) {
            uint64_t t0 = now_ms64();
            ssize_t n = read(fd, buf, sizeof(buf));
            if (n > 0) {
                fast_zero_streak = 0u;
                if (!d->hung) {
                    sbmc_responder_feed_bytes(&g_resp, buf, (size_t)n);
                }
            } else if (n == 0) {
                uint64_t elapsed = now_ms64() - t0;
                if (elapsed >= 10u) {
                    /* Normal VTIME=1 (100ms) idle expiry */
                    fast_zero_streak = 0u;
                } else {
                    fast_zero_streak++;
                    if (fast_zero_streak >= 5u) {
                        /* Repeated immediate EOF (e.g. closed PTY / detached device) */
                        fprintf(stderr, "sbmc: EOF on %s, reopening...\n", serial_path);
                        break;
                    }
                    sleep_ms(10u);
                }
            } else {
                if (errno == EINTR) {
                    continue;
                }
                if (errno == EAGAIN || errno == EWOULDBLOCK) {
                    sleep_ms(5u);
                    continue;
                }
                fprintf(stderr, "sbmc: read error on %s: %s (reopening...)\n",
                        serial_path, strerror(errno));
                break;
            }
        }

        close(fd);
        d->fd = -1;
        if (!g_stop) {
            sleep_ms(200u);
        }
    }
}

static void print_usage(const char *prog) {
    fprintf(stderr,
            "Usage: %s [--unix <sock-path> | --serial <tty-path> [--baud <rate>]]\n"
            "          [--banner <name>] [--noise] [--enable-exec]\n"
            "          [--exec-timeout-s <sec>] [--spool <path>]\n",
            prog);
}

int main(int argc, char **argv) {
    const char *unix_path = NULL;
    const char *serial_path = NULL;
    const char *banner = SBMC_DEFAULT_BANNER;
    const char *spool_path = EXEC_DEFAULT_SPOOL;
    uint32_t baud = 115200u;
    uint32_t exec_timeout_s = EXEC_DEFAULT_TIMEOUT_S;
    bool inject_noise = false;
    bool enable_exec = false;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--unix") == 0 && i + 1 < argc) {
            unix_path = argv[++i];
        } else if (strcmp(argv[i], "--serial") == 0 && i + 1 < argc) {
            serial_path = argv[++i];
        } else if (strcmp(argv[i], "--baud") == 0 && i + 1 < argc) {
            if (!parse_u32_cstr(argv[++i], &baud)) {
                fprintf(stderr, "Invalid --baud: %s\n", argv[i]);
                return 2;
            }
        } else if (strcmp(argv[i], "--banner") == 0 && i + 1 < argc) {
            banner = argv[++i];
        } else if (strcmp(argv[i], "--spool") == 0 && i + 1 < argc) {
            spool_path = argv[++i];
        } else if (strcmp(argv[i], "--exec-timeout-s") == 0 && i + 1 < argc) {
            if (!parse_u32_cstr(argv[++i], &exec_timeout_s)
                || exec_timeout_s == 0u || exec_timeout_s > EXEC_MAX_TIMEOUT_S) {
                fprintf(stderr, "Invalid --exec-timeout-s (1..%u): %s\n",
                        EXEC_MAX_TIMEOUT_S, argv[i]);
                return 2;
            }
        } else if (strcmp(argv[i], "--noise") == 0) {
            inject_noise = true;
        } else if (strcmp(argv[i], "--enable-exec") == 0) {
            enable_exec = true;
        } else if (strcmp(argv[i], "--help") == 0 || strcmp(argv[i], "-h") == 0) {
            print_usage(argv[0]);
            return 0;
        } else {
            fprintf(stderr, "Unknown arg: %s\n", argv[i]);
            print_usage(argv[0]);
            return 2;
        }
    }

    if (unix_path && serial_path) {
        fprintf(stderr, "Specify at most one of --unix or --serial\n");
        return 2;
    }

    speed_t tty_speed = B115200;
    if (serial_path && !baud_to_speed(baud, &tty_speed)) {
        fprintf(stderr, "Unsupported --baud rate: %u\n", baud);
        return 2;
    }

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    signal(SIGPIPE, SIG_IGN);

    demo_ctx_t ctx;
    memset(&ctx, 0, sizeof(ctx));
    ctx.fd = STDOUT_FILENO;
    ctx.start_ms = now_ms();
    ctx.enable_exec = enable_exec;
    ctx.exec_timeout_ms = exec_timeout_s * 1000u;
    ctx.spool_path = spool_path;

    sbmc_target_ops_t ops;
    memset(&ops, 0, sizeof(ops));
    ops.ctx = &ctx;
    ops.write_bytes = demo_write;
    ops.uptime_ms = demo_uptime;
    ops.on_noise = demo_noise;
    ops.on_hang = demo_hang;
    ops.on_panic = demo_panic;
    ops.on_custom_cmd = demo_custom_cmd;

    sbmc_responder_init(&g_resp, &ops, banner, g_xfer_buf, DEMO_XFER_CAP);

    if (serial_path) {
        serve_tty_loop(&ctx, serial_path, baud, tty_speed, inject_noise);
        return 0;
    }

    if (!unix_path) {
        ctx.fd = STDOUT_FILENO;
        uint8_t buf[256];
        while (!g_stop) {
            ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));
            if (n < 0) {
                if (errno == EINTR) {
                    continue;
                }
                break;
            }
            if (n == 0) {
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
    (void)fcntl(srv, F_SETFD, FD_CLOEXEC);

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
        (void)fcntl(cli, F_SETFD, FD_CLOEXEC);
        serve_stream_fd(&ctx, cli, inject_noise);
        close(cli);
    }

    close(srv);
    unlink(unix_path);
    return 0;
}
