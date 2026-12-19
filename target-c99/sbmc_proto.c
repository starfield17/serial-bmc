#include "sbmc_proto.h"

/* 16-entry nibble CRC-32 table (IEEE 802.3, reflected poly 0xEDB88320): 64 bytes of rodata. */
static const uint32_t k_crc32_nibble[16] = {
    0x00000000u, 0x1DB71064u, 0x3B6E20C8u, 0x26D930ACu,
    0x76DC4190u, 0x6B6B51F4u, 0x4DB26158u, 0x5005713Cu,
    0xEDB88320u, 0xF00F9344u, 0xD6D6A3E8u, 0xCB61B38Cu,
    0x9B64C2B0u, 0x86D3D2D4u, 0xA00AE278u, 0xBDBDF21Cu
};

static void sbmc_copy(uint8_t *dst, const uint8_t *src, size_t n) {
    for (size_t i = 0; i < n; i++) {
        dst[i] = src[i];
    }
}

uint32_t sbmc_crc32_init(void) {
    return 0xFFFFFFFFu;
}

uint32_t sbmc_crc32_update(uint32_t crc, const uint8_t *data, size_t len) {
    if (!data) {
        return crc;
    }
    for (size_t i = 0; i < len; i++) {
        crc ^= (uint32_t)data[i];
        crc = (crc >> 4) ^ k_crc32_nibble[crc & 0x0Fu];
        crc = (crc >> 4) ^ k_crc32_nibble[crc & 0x0Fu];
    }
    return crc;
}

uint32_t sbmc_crc32_final(uint32_t crc) {
    return crc ^ 0xFFFFFFFFu;
}

uint32_t sbmc_crc32(const uint8_t *data, size_t len) {
    return sbmc_crc32_final(sbmc_crc32_update(sbmc_crc32_init(), data, len));
}

/* --- Freestanding FIPS 180-4 SHA-256 --- */

static const uint32_t k_sha256_k[64] = {
    0x428A2F98u, 0x71374491u, 0xB5C0FBCFu, 0xE9B5DBA5u,
    0x3956C25Bu, 0x59F111F1u, 0x923F82A4u, 0xAB1C5ED5u,
    0xD807AA98u, 0x12835B01u, 0x243185BEu, 0x550C7DC3u,
    0x72BE5D74u, 0x80DEB1FEu, 0x9BDC06A7u, 0xC19BF174u,
    0xE49B69C1u, 0xEFBE4786u, 0x0FC19DC6u, 0x240CA1CCu,
    0x2DE92C6Fu, 0x4A7484AAu, 0x5CB0A9DCu, 0x76F988DAu,
    0x983E5152u, 0xA831C66Du, 0xB00327C8u, 0xBF597FC7u,
    0xC6E00BF3u, 0xD5A79147u, 0x06CA6351u, 0x14292967u,
    0x27B70A85u, 0x2E1B2138u, 0x4D2C6DFCu, 0x53380D13u,
    0x650A7354u, 0x766A0ABBu, 0x81C2C92Eu, 0x92722C85u,
    0xA2BFE8A1u, 0xA81A664Bu, 0xC24B8B70u, 0xC76C51A3u,
    0xD192E819u, 0xD6990624u, 0xF40E3585u, 0x106AA070u,
    0x19A4C116u, 0x1E376C08u, 0x2748774Cu, 0x34B0BCB5u,
    0x391C0CB3u, 0x4ED8AA4Au, 0x5B9CCA4Fu, 0x682E6FF3u,
    0x748F82EEu, 0x78A5636Fu, 0x84C87814u, 0x8CC70208u,
    0x90BEFFFAu, 0xA4506CEBu, 0xBEF9A3F7u, 0xC67178F2u
};

static inline uint32_t sbmc_rotr32(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32u - n));
}

static inline uint32_t sbmc_read_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24)
         | ((uint32_t)p[1] << 16)
         | ((uint32_t)p[2] << 8)
         | (uint32_t)p[3];
}

static inline void sbmc_write_be32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)((v >> 24) & 0xFFu);
    p[1] = (uint8_t)((v >> 16) & 0xFFu);
    p[2] = (uint8_t)((v >> 8) & 0xFFu);
    p[3] = (uint8_t)(v & 0xFFu);
}

static void sbmc_sha256_compress(uint32_t state[8], const uint8_t block[64]) {
    uint32_t w[16];
    for (unsigned i = 0u; i < 16u; i++) {
        w[i] = sbmc_read_be32(&block[i * 4u]);
    }

    uint32_t a = state[0];
    uint32_t b = state[1];
    uint32_t c = state[2];
    uint32_t d = state[3];
    uint32_t e = state[4];
    uint32_t f = state[5];
    uint32_t g = state[6];
    uint32_t h = state[7];

    for (unsigned i = 0u; i < 64u; i++) {
        uint32_t wi;
        if (i < 16u) {
            wi = w[i];
        } else {
            uint32_t w15 = w[(i - 15u) & 15u];
            uint32_t w2  = w[(i - 2u) & 15u];
            uint32_t s0  = sbmc_rotr32(w15, 7u) ^ sbmc_rotr32(w15, 18u) ^ (w15 >> 3);
            uint32_t s1  = sbmc_rotr32(w2, 17u) ^ sbmc_rotr32(w2, 19u) ^ (w2 >> 10);
            wi = w[i & 15u] + s0 + w[(i - 7u) & 15u] + s1;
            w[i & 15u] = wi;
        }
        uint32_t S1 = sbmc_rotr32(e, 6u) ^ sbmc_rotr32(e, 11u) ^ sbmc_rotr32(e, 25u);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t temp1 = h + S1 + ch + k_sha256_k[i] + wi;
        uint32_t S0 = sbmc_rotr32(a, 2u) ^ sbmc_rotr32(a, 13u) ^ sbmc_rotr32(a, 22u);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t temp2 = S0 + maj;

        h = g;
        g = f;
        f = e;
        e = d + temp1;
        d = c;
        c = b;
        b = a;
        a = temp1 + temp2;
    }

    state[0] += a;
    state[1] += b;
    state[2] += c;
    state[3] += d;
    state[4] += e;
    state[5] += f;
    state[6] += g;
    state[7] += h;
}

void sbmc_sha256_init(sbmc_sha256_ctx_t *ctx) {
    if (!ctx) {
        return;
    }
    ctx->state[0] = 0x6A09E667u;
    ctx->state[1] = 0xBB67AE85u;
    ctx->state[2] = 0x3C6EF372u;
    ctx->state[3] = 0xA54FF53Au;
    ctx->state[4] = 0x510E527Fu;
    ctx->state[5] = 0x9B05688Cu;
    ctx->state[6] = 0x1F83D9ABu;
    ctx->state[7] = 0x5BE0CD19u;
    ctx->total_lo = 0u;
    ctx->total_hi = 0u;
    ctx->buf_len  = 0u;
}

void sbmc_sha256_update(sbmc_sha256_ctx_t *ctx, const uint8_t *data, size_t len) {
    if (!ctx || (!data && len > 0u)) {
        return;
    }
    for (size_t i = 0u; i < len; i++) {
        ctx->buf[ctx->buf_len++] = data[i];
        uint32_t prev = ctx->total_lo;
        ctx->total_lo++;
        if (ctx->total_lo < prev) {
            ctx->total_hi++;
        }
        if (ctx->buf_len == 64u) {
            sbmc_sha256_compress(ctx->state, ctx->buf);
            ctx->buf_len = 0u;
        }
    }
}

void sbmc_sha256_final(sbmc_sha256_ctx_t *ctx, uint8_t out[SBMC_SHA256_LEN]) {
    if (!ctx || !out) {
        return;
    }
    uint32_t bit_hi = (ctx->total_hi << 3) | (ctx->total_lo >> 29);
    uint32_t bit_lo = ctx->total_lo << 3;

    ctx->buf[ctx->buf_len++] = 0x80u;
    if (ctx->buf_len > 56u) {
        while (ctx->buf_len < 64u) {
            ctx->buf[ctx->buf_len++] = 0x00u;
        }
        sbmc_sha256_compress(ctx->state, ctx->buf);
        ctx->buf_len = 0u;
    }
    while (ctx->buf_len < 56u) {
        ctx->buf[ctx->buf_len++] = 0x00u;
    }
    sbmc_write_be32(&ctx->buf[56], bit_hi);
    sbmc_write_be32(&ctx->buf[60], bit_lo);
    sbmc_sha256_compress(ctx->state, ctx->buf);

    for (unsigned i = 0u; i < 8u; i++) {
        sbmc_write_be32(&out[i * 4u], ctx->state[i]);
    }
}

void sbmc_sha256(const uint8_t *data, size_t len, uint8_t out[SBMC_SHA256_LEN]) {
    sbmc_sha256_ctx_t ctx;
    sbmc_sha256_init(&ctx);
    sbmc_sha256_update(&ctx, data, len);
    sbmc_sha256_final(&ctx, out);
}

size_t sbmc_cobs_encode(const uint8_t *in, size_t in_len, uint8_t *out, size_t out_cap) {
    if (!out || out_cap == 0u || (!in && in_len > 0u)) {
        return 0u;
    }

    size_t code_idx = 0u;
    size_t write_idx = 1u;
    uint8_t code = 1u;

    for (size_t i = 0; i < in_len; i++) {
        if (in[i] == 0u) {
            if (code_idx >= out_cap) {
                return 0u;
            }
            out[code_idx] = code;
            code_idx = write_idx;
            write_idx++;
            code = 1u;
        } else {
            if (write_idx >= out_cap) {
                return 0u;
            }
            out[write_idx++] = in[i];
            code++;
            if (code == 0xFFu) {
                if (code_idx >= out_cap) {
                    return 0u;
                }
                out[code_idx] = code;
                code_idx = write_idx;
                write_idx++;
                code = 1u;
            }
        }
    }

    if (code_idx >= out_cap || write_idx > out_cap) {
        return 0u;
    }
    out[code_idx] = code;
    return write_idx;
}

size_t sbmc_cobs_decode(const uint8_t *in, size_t in_len, uint8_t *out, size_t out_cap, bool *ok) {
    if (ok) {
        *ok = false;
    }
    if (!in || !out || in_len == 0u) {
        return 0u;
    }

    size_t read_idx = 0u;
    size_t write_idx = 0u;

    while (read_idx < in_len) {
        uint8_t code = in[read_idx];
        if (code == 0u) {
            return 0u;
        }
        if ((size_t)code > (in_len - read_idx)) {
            return 0u;
        }
        read_idx++;

        for (uint8_t i = 1u; i < code; i++) {
            uint8_t b = in[read_idx++];
            if (b == 0u || write_idx >= out_cap) {
                return 0u;
            }
            out[write_idx++] = b;
        }

        if (code < 0xFFu && read_idx < in_len) {
            if (write_idx >= out_cap) {
                return 0u;
            }
            out[write_idx++] = 0u;
        }
    }

    if (ok) {
        *ok = true;
    }
    return write_idx;
}

size_t sbmc_encode_frame(const sbmc_frame_t *frame, uint8_t *wire_out, size_t wire_cap) {
    if (!frame || !wire_out || frame->len > SBMC_MAX_PAYLOAD || wire_cap < 3u) {
        return 0u;
    }

    uint8_t raw[SBMC_MAX_DECODED_LEN];
    raw[0] = SBMC_MAGIC_0;
    raw[1] = SBMC_MAGIC_1;
    raw[2] = SBMC_VERSION;
    raw[3] = frame->channel;
    raw[4] = frame->msg_type;
    raw[5] = frame->flags;
    sbmc_write_le16(&raw[6], frame->seq);
    sbmc_write_le16(&raw[8], frame->ack);
    sbmc_write_le16(&raw[10], frame->len);

    if (frame->len > 0u) {
        sbmc_copy(&raw[SBMC_HEADER_LEN], frame->payload, frame->len);
    }

    size_t body_len = SBMC_HEADER_LEN + (size_t)frame->len;
    uint32_t crc = sbmc_crc32(raw, body_len);
    sbmc_write_le32(&raw[body_len], crc);

    wire_out[0] = 0x00u; /* Leading SOF flush delimiter */
    size_t cobs_len = sbmc_cobs_encode(raw, body_len + SBMC_CRC_LEN, &wire_out[1], wire_cap - 2u);
    if (cobs_len == 0u) {
        return 0u;
    }
    wire_out[1u + cobs_len] = 0x00u; /* Trailing EOF delimiter */
    return cobs_len + 2u;
}

bool sbmc_decode_body(const uint8_t *cobs_body, size_t body_len, sbmc_frame_t *out_frame, bool *crc_err) {
    if (crc_err) {
        *crc_err = false;
    }
    if (!cobs_body || !out_frame || body_len == 0u || body_len > SBMC_MAX_WIRE_BODY) {
        return false;
    }

    uint8_t raw[SBMC_MAX_DECODED_LEN];
    bool cobs_ok = false;
    size_t raw_len = sbmc_cobs_decode(cobs_body, body_len, raw, sizeof(raw), &cobs_ok);
    if (!cobs_ok || raw_len < SBMC_MIN_DECODED_LEN || raw_len > SBMC_MAX_DECODED_LEN) {
        return false;
    }

    if (raw[0] != SBMC_MAGIC_0 || raw[1] != SBMC_MAGIC_1 || raw[2] != SBMC_VERSION) {
        return false;
    }

    uint16_t payload_len = sbmc_read_le16(&raw[10]);
    if (payload_len > SBMC_MAX_PAYLOAD || (size_t)(SBMC_HEADER_LEN + payload_len + SBMC_CRC_LEN) != raw_len) {
        return false;
    }

    size_t crc_offset = SBMC_HEADER_LEN + (size_t)payload_len;
    uint32_t expected_crc = sbmc_read_le32(&raw[crc_offset]);
    uint32_t actual_crc = sbmc_crc32(raw, crc_offset);
    if (actual_crc != expected_crc) {
        if (crc_err) {
            *crc_err = true;
        }
        return false;
    }

    out_frame->channel  = raw[3];
    out_frame->msg_type = raw[4];
    out_frame->flags    = raw[5];
    out_frame->seq      = sbmc_read_le16(&raw[6]);
    out_frame->ack      = sbmc_read_le16(&raw[8]);
    out_frame->len      = payload_len;
    if (payload_len > 0u) {
        sbmc_copy(out_frame->payload, &raw[SBMC_HEADER_LEN], payload_len);
    }
    return true;
}

void sbmc_decoder_init(sbmc_decoder_t *dec) {
    if (!dec) {
        return;
    }
    dec->wire_len = 0u;
    dec->overflow = false;
    dec->rx_frames = 0u;
    dec->rx_bad_frames = 0u;
    dec->rx_crc_errors = 0u;
    dec->rx_noise_bytes = 0u;
}

sbmc_feed_result_t sbmc_decoder_feed(sbmc_decoder_t *dec, uint8_t byte, sbmc_frame_t *out_frame) {
    if (!dec || !out_frame) {
        return SBMC_FEED_NONE;
    }

    if (byte == 0x00u) {
        if (dec->overflow) {
            dec->overflow = false;
            dec->wire_len = 0u;
            dec->rx_bad_frames++;
            return SBMC_FEED_BAD_FRAME;
        }
        if (dec->wire_len == 0u) {
            return SBMC_FEED_NONE;
        }

        uint16_t seg_len = dec->wire_len;
        dec->wire_len = 0u;

        bool crc_err = false;
        if (sbmc_decode_body(dec->wire_buf, seg_len, out_frame, &crc_err)) {
            dec->rx_frames++;
            return SBMC_FEED_FRAME;
        }

        dec->rx_bad_frames++;
        if (crc_err) {
            dec->rx_crc_errors++;
        }
        dec->rx_noise_bytes += (uint32_t)seg_len;
        return SBMC_FEED_BAD_FRAME;
    }

    if (dec->overflow) {
        dec->rx_noise_bytes++;
        return SBMC_FEED_NONE;
    }

    if (dec->wire_len < SBMC_MAX_WIRE_BODY) {
        dec->wire_buf[dec->wire_len++] = byte;
        return SBMC_FEED_NONE;
    }

    dec->rx_noise_bytes += (uint32_t)dec->wire_len + 1u;
    dec->wire_len = 0u;
    dec->overflow = true;
    return SBMC_FEED_NONE;
}
