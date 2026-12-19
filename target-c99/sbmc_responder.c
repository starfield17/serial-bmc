#include "sbmc_responder.h"

static void r_copy(uint8_t *dst, const uint8_t *src, size_t n) {
    for (size_t i = 0; i < n; i++) {
        dst[i] = src[i];
    }
}

static void r_zero(uint8_t *dst, size_t n) {
    for (size_t i = 0; i < n; i++) {
        dst[i] = 0u;
    }
}

static size_t r_strlen(const char *s) {
    if (!s) {
        return 0u;
    }
    size_t n = 0u;
    while (s[n] != '\0') {
        n++;
    }
    return n;
}

static bool r_streq(const char *a, size_t a_len, const char *lit) {
    size_t lit_len = r_strlen(lit);
    if (a_len != lit_len) {
        return false;
    }
    for (size_t i = 0; i < a_len; i++) {
        if (a[i] != lit[i]) {
            return false;
        }
    }
    return true;
}

static bool r_starts_with(const char *a, size_t a_len, const char *prefix) {
    size_t p_len = r_strlen(prefix);
    if (a_len < p_len) {
        return false;
    }
    for (size_t i = 0; i < p_len; i++) {
        if (a[i] != prefix[i]) {
            return false;
        }
    }
    return true;
}

static size_t r_append_str(uint8_t *buf, size_t pos, size_t cap, const char *s) {
    if (!s) {
        return pos;
    }
    while (*s != '\0' && pos < cap) {
        buf[pos++] = (uint8_t)(*s++);
    }
    return pos;
}

static size_t r_append_bytes(uint8_t *buf, size_t pos, size_t cap, const uint8_t *src, size_t len) {
    for (size_t i = 0; i < len && pos < cap; i++) {
        buf[pos++] = src[i];
    }
    return pos;
}

static size_t r_append_u32(uint8_t *buf, size_t pos, size_t cap, uint32_t v) {
    char tmp[10];
    size_t n = 0u;
    if (v == 0u) {
        tmp[n++] = '0';
    } else {
        while (v > 0u && n < sizeof(tmp)) {
            uint32_t q = v / 10u;
            uint32_t rem = v - (q * 10u);
            tmp[n++] = (char)('0' + rem);
            v = q;
        }
    }
    while (n > 0u && pos < cap) {
        buf[pos++] = (uint8_t)tmp[--n];
    }
    return pos;
}

static bool r_bytes_eq(const uint8_t *a, const uint8_t *b, size_t n) {
    for (size_t i = 0u; i < n; i++) {
        if (a[i] != b[i]) {
            return false;
        }
    }
    return true;
}

static size_t r_append_hex_bytes(uint8_t *buf, size_t pos, size_t cap, const uint8_t *src, size_t len) {
    static const char k_hex[16] = {
        '0', '1', '2', '3', '4', '5', '6', '7',
        '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'
    };
    for (size_t i = 0u; i < len && (pos + 2u) <= cap; i++) {
        buf[pos++] = (uint8_t)k_hex[(src[i] >> 4) & 0x0Fu];
        buf[pos++] = (uint8_t)k_hex[src[i] & 0x0Fu];
    }
    return pos;
}

static size_t r_append_hex32(uint8_t *buf, size_t pos, size_t cap, uint32_t v) {
    static const char k_hex[16] = {
        '0', '1', '2', '3', '4', '5', '6', '7',
        '8', '9', 'a', 'b', 'c', 'd', 'e', 'f'
    };
    pos = r_append_str(buf, pos, cap, "0x");
    for (int shift = 28; shift >= 0 && pos < cap; shift -= 4) {
        buf[pos++] = (uint8_t)k_hex[(v >> (unsigned)shift) & 0x0Fu];
    }
    return pos;
}

static bool r_parse_u32(const char *s, size_t len, uint32_t *out) {
    if (!s || len == 0u || !out) {
        return false;
    }
    uint32_t v = 0u;
    for (size_t i = 0; i < len; i++) {
        char c = s[i];
        if (c < '0' || c > '9') {
            return false;
        }
        uint32_t d = (uint32_t)(c - '0');
        if (v > (0xFFFFFFFFu - d) / 10u) {
            return false;
        }
        v = v * 10u + d;
    }
    *out = v;
    return true;
}

static uint16_t r_next_seq(sbmc_responder_t *r) {
    r->tx_seq++;
    if (r->tx_seq == 0u) {
        r->tx_seq = 1u;
    }
    return r->tx_seq;
}

static void r_send_tx(sbmc_responder_t *r) {
    if (!r->ops.write_bytes) {
        return;
    }
    size_t n = sbmc_encode_frame(&r->tx_frame, r->tx_wire, sizeof(r->tx_wire));
    if (n > 0u) {
        r->tx_frames++;
        r->ops.write_bytes(r->ops.ctx, r->tx_wire, n);
    }
}

static void r_send_ack(sbmc_responder_t *r, uint8_t ch, uint16_t ack_seq, const uint8_t *data, uint16_t len) {
    r->tx_frame.channel = ch;
    r->tx_frame.msg_type = SBMC_MSG_ACK;
    r->tx_frame.flags = 0u;
    r->tx_frame.seq = r_next_seq(r);
    r->tx_frame.ack = ack_seq;
    r->tx_frame.len = len;
    if (len > 0u && data) {
        r_copy(r->tx_frame.payload, data, len);
    }
    r_send_tx(r);
}

static void r_send_nack(sbmc_responder_t *r, uint8_t ch, uint16_t ack_seq, uint8_t err_code, const char *reason) {
    r->tx_frame.channel = ch;
    r->tx_frame.msg_type = SBMC_MSG_NACK;
    r->tx_frame.flags = SBMC_FLAG_ERR;
    r->tx_frame.seq = r_next_seq(r);
    r->tx_frame.ack = ack_seq;
    size_t pos = 0u;
    r->tx_frame.payload[pos++] = err_code;
    pos = r_append_str(r->tx_frame.payload, pos, SBMC_MAX_PAYLOAD, reason);
    r->tx_frame.len = (uint16_t)pos;
    r_send_tx(r);
}

static void r_handle_cmd(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    uint32_t req_crc = sbmc_crc32(req->payload, req->len);

    /* Idempotency cache for retransmitted CMD (matches both seq and command CRC32) */
    if (r->has_last_cmd && req->seq != 0u && req->seq == r->last_cmd_seq && req_crc == r->last_cmd_crc) {
        r->tx_frame.channel = req->channel;
        r->tx_frame.msg_type = SBMC_MSG_RESP;
        r->tx_frame.flags = r->last_cmd_flags;
        r->tx_frame.seq = r_next_seq(r);
        r->tx_frame.ack = req->seq;
        r->tx_frame.len = r->last_cmd_resp_len;
        r_copy(r->tx_frame.payload, r->last_cmd_resp, r->last_cmd_resp_len);
        r_send_tx(r);
        return;
    }

    const char *cmd = (const char *)req->payload;
    size_t cmd_len = req->len;
    while (cmd_len > 0u && (cmd[cmd_len - 1u] == '\n' || cmd[cmd_len - 1u] == '\r' || cmd[cmd_len - 1u] == ' ')) {
        cmd_len--;
    }

    uint8_t *out = r->tx_frame.payload;
    size_t pos = 0u;
    bool is_err = false;
    bool do_hang = false;
    bool do_panic = false;
    uint32_t do_noise = 0u;

    if (r_streq(cmd, cmd_len, "info")) {
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, r->banner ? r->banner : "sbmc-c99");
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " v1 rx=");
        pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, r->dec.rx_frames);
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " bad=");
        pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, r->dec.rx_bad_frames);
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " crc=");
        pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, r->dec.rx_crc_errors);
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " cap=");
        pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, r->xfer_cap);
    } else if (r_streq(cmd, cmd_len, "uptime")) {
        uint32_t ms = r->ops.uptime_ms ? r->ops.uptime_ms(r->ops.ctx) : 0u;
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "uptime_ms=");
        pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, ms);
    } else if (r_starts_with(cmd, cmd_len, "echo ")) {
        pos = r_append_bytes(out, pos, SBMC_MAX_PAYLOAD, (const uint8_t *)(cmd + 5u), cmd_len - 5u);
    } else if (r_streq(cmd, cmd_len, "echo")) {
        pos = 0u;
    } else if (r_streq(cmd, cmd_len, "xfer-info")) {
        if (!r->xfer_complete) {
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "none");
        } else {
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "name=");
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, r->xfer_name);
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " len=");
            pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, r->xfer_stored_len);
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " crc=");
            pos = r_append_hex32(out, pos, SBMC_MAX_PAYLOAD, r->xfer_stored_crc);
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, " sha256=");
            pos = r_append_hex_bytes(out, pos, SBMC_MAX_PAYLOAD, r->xfer_stored_sha256, SBMC_SHA256_LEN);
        }
    } else if (r_starts_with(cmd, cmd_len, "noise ")) {
        uint32_t burst = 0u;
        if (!r_parse_u32(cmd + 6u, cmd_len - 6u, &burst)) {
            is_err = true;
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "err:bad-noise-count");
        } else {
            do_noise = burst;
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "ok:noise=");
            pos = r_append_u32(out, pos, SBMC_MAX_PAYLOAD, burst);
        }
    } else if (r_streq(cmd, cmd_len, "hang")) {
        do_hang = true;
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "ok:hanging");
    } else if (r_streq(cmd, cmd_len, "panic")) {
        do_panic = true;
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "ok:panicking");
    } else if (r->ops.on_custom_cmd) {
        int custom_len = r->ops.on_custom_cmd(r->ops.ctx, cmd, cmd_len, out, SBMC_MAX_PAYLOAD, &is_err);
        if (custom_len >= 0 && (size_t)custom_len <= SBMC_MAX_PAYLOAD) {
            pos = (size_t)custom_len;
        } else {
            is_err = true;
            pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "err:unknown-cmd");
        }
    } else {
        is_err = true;
        pos = r_append_str(out, pos, SBMC_MAX_PAYLOAD, "err:unknown-cmd");
    }

    r->tx_frame.channel = req->channel;
    r->tx_frame.msg_type = SBMC_MSG_RESP;
    r->tx_frame.flags = is_err ? SBMC_FLAG_ERR : 0u;
    r->tx_frame.seq = r_next_seq(r);
    r->tx_frame.ack = req->seq;
    r->tx_frame.len = (uint16_t)pos;

    r->has_last_cmd = (req->seq != 0u);
    r->last_cmd_seq = req->seq;
    r->last_cmd_crc = req_crc;
    r->last_cmd_flags = r->tx_frame.flags;
    r->last_cmd_resp_len = r->tx_frame.len;
    r_copy(r->last_cmd_resp, r->tx_frame.payload, r->tx_frame.len);

    r_send_tx(r);

    if (do_noise > 0u && r->ops.on_noise) {
        r->ops.on_noise(r->ops.ctx, do_noise);
    }
    if (do_panic && r->ops.on_panic) {
        r->ops.on_panic(r->ops.ctx);
    }
    if (do_hang && r->ops.on_hang) {
        r->ops.on_hang(r->ops.ctx);
    }
}

static void r_handle_xfer_begin(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    if (req->len < 9u) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "short-begin");
        return;
    }

    uint32_t total_len = sbmc_read_le32(&req->payload[0]);
    uint32_t total_crc = sbmc_read_le32(&req->payload[4]);
    uint8_t name_len = req->payload[8];

    if ((size_t)(9u + name_len) > req->len || name_len > SBMC_XFER_NAME_MAX) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "bad-name");
        return;
    }
    size_t tail_len = (size_t)req->len - (size_t)(9u + name_len);
    if (tail_len != 0u && tail_len != SBMC_SHA256_LEN) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "bad-sha256-len");
        return;
    }
    if (!r->xfer_buf || total_len > r->xfer_cap) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_TOO_LARGE, "too-large");
        return;
    }

    bool has_sha = (tail_len == SBMC_SHA256_LEN);
    /* Idempotent duplicate XFER_BEGIN retransmission: do not wipe in-progress buffer */
    if (r->xfer_active && req->seq != 0u && req->seq == r->xfer_begin_seq
        && r->xfer_expected_len == total_len && r->xfer_expected_crc == total_crc
        && r->xfer_has_expected_sha256 == has_sha
        && (!has_sha || r_bytes_eq(r->xfer_expected_sha256, &req->payload[9u + name_len], SBMC_SHA256_LEN))) {
        r_send_ack(r, req->channel, req->seq, NULL, 0u);
        return;
    }

    r->xfer_expected_len = total_len;
    r->xfer_expected_crc = total_crc;
    r->xfer_has_expected_sha256 = has_sha;
    if (has_sha) {
        r_copy(r->xfer_expected_sha256, &req->payload[9u + name_len], SBMC_SHA256_LEN);
    } else {
        r_zero(r->xfer_expected_sha256, SBMC_SHA256_LEN);
    }
    r->xfer_begin_seq = req->seq;
    r->xfer_written_max = 0u;
    r->xfer_active = true;
    r->xfer_complete = false;
    if (name_len > 0u) {
        r_copy((uint8_t *)r->xfer_name, &req->payload[9], name_len);
    }
    r->xfer_name[name_len] = '\0';
    r_zero(r->xfer_buf, total_len);

    r_send_ack(r, req->channel, req->seq, NULL, 0u);
}

static void r_handle_xfer_data(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    if (!r->xfer_active || !r->xfer_buf) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_NO_XFER, "no-xfer");
        return;
    }
    if (req->len < 4u) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "short-data");
        return;
    }

    uint32_t offset = sbmc_read_le32(&req->payload[0]);
    uint32_t chunk_len = (uint32_t)(req->len - 4u);
    if (offset > r->xfer_expected_len || chunk_len > (r->xfer_expected_len - offset)) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_OUT_OF_RANGE, "range");
        return;
    }

    if (chunk_len > 0u) {
        r_copy(&r->xfer_buf[offset], &req->payload[4], chunk_len);
        uint32_t end_off = offset + chunk_len;
        if (end_off > r->xfer_written_max) {
            r->xfer_written_max = end_off;
        }
    }

    uint8_t ack_off[4];
    sbmc_write_le32(ack_off, offset);
    r_send_ack(r, req->channel, req->seq, ack_off, 4u);
}

static void r_handle_xfer_end(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    if (!r->xfer_buf || (!r->xfer_active && !r->xfer_complete)) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_NO_XFER, "no-xfer");
        return;
    }
    if (req->len != 0u && req->len != 4u && req->len != (4u + SBMC_SHA256_LEN)) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "bad-end-len");
        return;
    }

    if (r->xfer_written_max != r->xfer_expected_len) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_OUT_OF_RANGE, "incomplete");
        return;
    }

    uint32_t computed_crc = sbmc_crc32(r->xfer_buf, r->xfer_expected_len);
    if (computed_crc != r->xfer_expected_crc) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_CRC_MISMATCH, "crc");
        return;
    }
    if (req->len >= 4u) {
        uint32_t end_crc = sbmc_read_le32(&req->payload[0]);
        if (end_crc != computed_crc) {
            r_send_nack(r, req->channel, req->seq, SBMC_ERR_CRC_MISMATCH, "end-crc");
            return;
        }
    }

    uint8_t computed_sha[SBMC_SHA256_LEN];
    sbmc_sha256(r->xfer_buf, r->xfer_expected_len, computed_sha);
    if (r->xfer_has_expected_sha256 && !r_bytes_eq(computed_sha, r->xfer_expected_sha256, SBMC_SHA256_LEN)) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_SHA256_MISMATCH, "begin-sha256");
        return;
    }
    if (req->len == (4u + SBMC_SHA256_LEN)
        && !r_bytes_eq(computed_sha, &req->payload[4], SBMC_SHA256_LEN)) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_SHA256_MISMATCH, "end-sha256");
        return;
    }

    r->xfer_active = false;
    r->xfer_complete = true;
    r->xfer_stored_len = r->xfer_expected_len;
    r->xfer_stored_crc = computed_crc;
    r_copy(r->xfer_stored_sha256, computed_sha, SBMC_SHA256_LEN);

    uint8_t ack_body[8u + SBMC_SHA256_LEN];
    sbmc_write_le32(&ack_body[0], r->xfer_stored_len);
    sbmc_write_le32(&ack_body[4], r->xfer_stored_crc);
    r_copy(&ack_body[8], r->xfer_stored_sha256, SBMC_SHA256_LEN);
    r_send_ack(r, req->channel, req->seq, ack_body, (uint16_t)sizeof(ack_body));
}

static void r_handle_xfer_stat(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    if (!r->xfer_complete || !r->xfer_buf) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_NO_XFER, "empty");
        return;
    }
    size_t name_len = r_strlen(r->xfer_name);
    if (name_len > SBMC_XFER_NAME_MAX) {
        name_len = SBMC_XFER_NAME_MAX;
    }
    uint8_t body[9u + SBMC_SHA256_LEN + SBMC_XFER_NAME_MAX];
    sbmc_write_le32(&body[0], r->xfer_stored_len);
    sbmc_write_le32(&body[4], r->xfer_stored_crc);
    r_copy(&body[8], r->xfer_stored_sha256, SBMC_SHA256_LEN);
    body[8u + SBMC_SHA256_LEN] = (uint8_t)name_len;
    if (name_len > 0u) {
        r_copy(&body[9u + SBMC_SHA256_LEN], (const uint8_t *)r->xfer_name, name_len);
    }
    r_send_ack(r, req->channel, req->seq, body, (uint16_t)(9u + SBMC_SHA256_LEN + name_len));
}

static void r_handle_xfer_read(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    if (!r->xfer_complete || !r->xfer_buf) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_NO_XFER, "empty");
        return;
    }
    if (req->len < 6u) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_BAD_ARGS, "short-read");
        return;
    }

    uint32_t offset = sbmc_read_le32(&req->payload[0]);
    uint16_t max_len = sbmc_read_le16(&req->payload[4]);
    if (max_len > (SBMC_MAX_PAYLOAD - 4u)) {
        max_len = (uint16_t)(SBMC_MAX_PAYLOAD - 4u);
    }
    if (offset > r->xfer_stored_len) {
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_OUT_OF_RANGE, "eof");
        return;
    }

    uint32_t avail = r->xfer_stored_len - offset;
    uint16_t send_len = (avail < (uint32_t)max_len) ? (uint16_t)avail : max_len;
    bool is_final = ((offset + (uint32_t)send_len) >= r->xfer_stored_len);

    r->tx_frame.channel = req->channel;
    r->tx_frame.msg_type = SBMC_MSG_XFER_READ_RESP;
    r->tx_frame.flags = is_final ? SBMC_FLAG_FINAL : 0u;
    r->tx_frame.seq = r_next_seq(r);
    r->tx_frame.ack = req->seq;
    sbmc_write_le32(&r->tx_frame.payload[0], offset);
    if (send_len > 0u) {
        r_copy(&r->tx_frame.payload[4], &r->xfer_buf[offset], send_len);
    }
    r->tx_frame.len = (uint16_t)(4u + send_len);
    r_send_tx(r);
}

static void r_dispatch(sbmc_responder_t *r) {
    const sbmc_frame_t *req = &r->rx_frame;
    switch (req->msg_type) {
    case SBMC_MSG_PING:
        r->tx_frame.channel = req->channel;
        r->tx_frame.msg_type = SBMC_MSG_PONG;
        r->tx_frame.flags = 0u;
        r->tx_frame.seq = r_next_seq(r);
        r->tx_frame.ack = req->seq;
        r->tx_frame.len = req->len;
        if (req->len > 0u) {
            r_copy(r->tx_frame.payload, req->payload, req->len);
        }
        r_send_tx(r);
        break;
    case SBMC_MSG_CMD:
        r_handle_cmd(r);
        break;
    case SBMC_MSG_XFER_BEGIN:
        r_handle_xfer_begin(r);
        break;
    case SBMC_MSG_XFER_DATA:
        r_handle_xfer_data(r);
        break;
    case SBMC_MSG_XFER_END:
        r_handle_xfer_end(r);
        break;
    case SBMC_MSG_XFER_READ_REQ:
        r_handle_xfer_read(r);
        break;
    case SBMC_MSG_XFER_STAT:
        r_handle_xfer_stat(r);
        break;
    default:
        r_send_nack(r, req->channel, req->seq, SBMC_ERR_UNKNOWN_CMD, "bad-type");
        break;
    }
}

void sbmc_responder_init(sbmc_responder_t *r,
                         const sbmc_target_ops_t *ops,
                         const char *banner,
                         uint8_t *xfer_buf,
                         uint32_t xfer_cap) {
    if (!r) {
        return;
    }
    r_zero((uint8_t *)r, sizeof(*r));
    sbmc_decoder_init(&r->dec);
    if (ops) {
        r->ops = *ops;
    }
    r->banner = banner;
    r->xfer_buf = xfer_buf;
    r->xfer_cap = xfer_cap;
}

void sbmc_responder_feed_byte(sbmc_responder_t *r, uint8_t byte) {
    if (!r) {
        return;
    }
    if (sbmc_decoder_feed(&r->dec, byte, &r->rx_frame) == SBMC_FEED_FRAME) {
        r_dispatch(r);
    }
}

void sbmc_responder_feed_bytes(sbmc_responder_t *r, const uint8_t *data, size_t len) {
    if (!r || !data) {
        return;
    }
    for (size_t i = 0; i < len; i++) {
        sbmc_responder_feed_byte(r, data[i]);
    }
}

void sbmc_responder_emit_event(sbmc_responder_t *r, const char *event_str) {
    if (!r || !event_str) {
        return;
    }
    size_t len = r_strlen(event_str);
    if (len > SBMC_MAX_PAYLOAD) {
        len = SBMC_MAX_PAYLOAD;
    }
    r->tx_frame.channel = SBMC_CH_EVENT;
    r->tx_frame.msg_type = SBMC_MSG_EVENT;
    r->tx_frame.flags = 0u;
    r->tx_frame.seq = r_next_seq(r);
    r->tx_frame.ack = 0u;
    r->tx_frame.len = (uint16_t)len;
    r_copy(r->tx_frame.payload, (const uint8_t *)event_str, len);
    r_send_tx(r);
}
