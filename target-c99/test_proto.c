#include "sbmc_proto.h"
#include "sbmc_responder.h"

#include <assert.h>
#include <stdio.h>
#include <string.h>

static void test_crc32_vector(void) {
    const uint8_t msg[] = "123456789";
    uint32_t crc = sbmc_crc32(msg, 9u);
    assert(crc == 0xCBF43926u);

    /* Streaming update matches single-shot */
    uint32_t s = sbmc_crc32_init();
    s = sbmc_crc32_update(s, msg, 4u);
    s = sbmc_crc32_update(s, msg + 4u, 5u);
    assert(sbmc_crc32_final(s) == 0xCBF43926u);
}

static void test_sha256_vectors(void) {
    static const uint8_t expect_empty[32] = {
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14,
        0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
        0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c,
        0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55
    };
    static const uint8_t expect_abc[32] = {
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea,
        0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
        0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c,
        0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad
    };
    static const uint8_t expect_56[32] = {
        0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8,
        0xe5, 0xc0, 0x26, 0x93, 0x0c, 0x3e, 0x60, 0x39,
        0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67,
        0xf6, 0xec, 0xed, 0xd4, 0x19, 0xdb, 0x06, 0xc1
    };

    uint8_t digest[SBMC_SHA256_LEN];
    sbmc_sha256((const uint8_t *)"", 0u, digest);
    assert(memcmp(digest, expect_empty, 32u) == 0);

    sbmc_sha256((const uint8_t *)"abc", 3u, digest);
    assert(memcmp(digest, expect_abc, 32u) == 0);

    const char *msg56 = "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    sbmc_sha256((const uint8_t *)msg56, 56u, digest);
    assert(memcmp(digest, expect_56, 32u) == 0);

    /* Streaming update with odd chunk sizes matches single-shot */
    sbmc_sha256_ctx_t ctx;
    sbmc_sha256_init(&ctx);
    sbmc_sha256_update(&ctx, (const uint8_t *)msg56, 7u);
    sbmc_sha256_update(&ctx, (const uint8_t *)(msg56 + 7u), 23u);
    sbmc_sha256_update(&ctx, (const uint8_t *)(msg56 + 30u), 26u);
    sbmc_sha256_final(&ctx, digest);
    assert(memcmp(digest, expect_56, 32u) == 0);
}

static void test_cobs_roundtrip(void) {
    uint8_t in[272];
    uint8_t enc[288];
    uint8_t dec[272];

    /* All zeros */
    memset(in, 0, 16u);
    size_t elen = sbmc_cobs_encode(in, 16u, enc, sizeof(enc));
    assert(elen > 0u);
    for (size_t i = 0; i < elen; i++) {
        assert(enc[i] != 0u);
    }
    bool ok = false;
    size_t dlen = sbmc_cobs_decode(enc, elen, dec, sizeof(dec), &ok);
    assert(ok && dlen == 16u && memcmp(in, dec, 16u) == 0);

    /* Exactly 254 non-zero bytes */
    for (size_t i = 0; i < 254u; i++) {
        in[i] = (uint8_t)((i % 253u) + 1u);
    }
    elen = sbmc_cobs_encode(in, 254u, enc, sizeof(enc));
    assert(elen == 256u);
    dlen = sbmc_cobs_decode(enc, elen, dec, sizeof(dec), &ok);
    assert(ok && dlen == 254u && memcmp(in, dec, 254u) == 0);

    /* 254 non-zero bytes + trailing 0 */
    in[254] = 0u;
    elen = sbmc_cobs_encode(in, 255u, enc, sizeof(enc));
    assert(elen > 0u);
    dlen = sbmc_cobs_decode(enc, elen, dec, sizeof(dec), &ok);
    assert(ok && dlen == 255u && memcmp(in, dec, 255u) == 0);

    /* 272 non-zero bytes (max decoded frame size) */
    for (size_t i = 0; i < 272u; i++) {
        in[i] = (uint8_t)((i % 250u) + 1u);
    }
    elen = sbmc_cobs_encode(in, 272u, enc, sizeof(enc));
    assert(elen > 0u && elen <= SBMC_MAX_WIRE_BODY);
    dlen = sbmc_cobs_decode(enc, elen, dec, sizeof(dec), &ok);
    assert(ok && dlen == 272u && memcmp(in, dec, 272u) == 0);
}

static void test_frame_and_noise_resync(void) {
    sbmc_frame_t tx;
    memset(&tx, 0, sizeof(tx));
    tx.channel = SBMC_CH_CTRL;
    tx.msg_type = SBMC_MSG_CMD;
    tx.flags = SBMC_FLAG_ACK_REQ;
    tx.seq = 42u;
    tx.ack = 0u;
    const char *cmd = "info";
    tx.len = 4u;
    memcpy(tx.payload, cmd, 4u);

    uint8_t wire[SBMC_MAX_WIRE_FRAME];
    size_t wlen = sbmc_encode_frame(&tx, wire, sizeof(wire));
    assert(wlen >= 18u && wire[0] == 0x00u && wire[wlen - 1u] == 0x00u);

    sbmc_decoder_t dec;
    sbmc_decoder_init(&dec);
    sbmc_frame_t rx;

    /* Feed 2000 bytes of continuous non-NUL printk noise (triggers overflow) */
    for (size_t i = 0; i < 2000u; i++) {
        uint8_t ch = (uint8_t)('A' + (i % 26u));
        assert(sbmc_decoder_feed(&dec, ch, &rx) == SBMC_FEED_NONE);
    }
    assert(dec.overflow);

    /* Immediately feed a valid frame (its leading 0x00 clears overflow!) */
    int got_frames = 0;
    for (size_t i = 0; i < wlen; i++) {
        if (sbmc_decoder_feed(&dec, wire[i], &rx) == SBMC_FEED_FRAME) {
            got_frames++;
        }
    }
    assert(got_frames == 1);
    assert(rx.channel == SBMC_CH_CTRL);
    assert(rx.msg_type == SBMC_MSG_CMD);
    assert(rx.seq == 42u);
    assert(rx.len == 4u && memcmp(rx.payload, "info", 4u) == 0);

    /* Flip 1 bit in encoded wire body and verify rejection */
    wire[5] ^= 0x01u;
    got_frames = 0;
    for (size_t i = 0; i < wlen; i++) {
        if (sbmc_decoder_feed(&dec, wire[i], &rx) == SBMC_FEED_FRAME) {
            got_frames++;
        }
    }
    assert(got_frames == 0);
    assert(dec.rx_crc_errors >= 1u || dec.rx_bad_frames >= 2u);
}

typedef struct {
    uint8_t tx_buf[4096];
    size_t  tx_len;
    uint32_t noise_called;
    bool    hang_called;
    bool    panic_called;
} test_sink_t;

static void sink_write(void *ctx, const uint8_t *data, size_t len) {
    test_sink_t *s = (test_sink_t *)ctx;
    assert(s->tx_len + len <= sizeof(s->tx_buf));
    memcpy(s->tx_buf + s->tx_len, data, len);
    s->tx_len += len;
}

static uint32_t sink_uptime(void *ctx) {
    (void)ctx;
    return 12345u;
}

static void sink_noise(void *ctx, uint32_t burst) {
    test_sink_t *s = (test_sink_t *)ctx;
    s->noise_called += burst;
}

static void sink_hang(void *ctx) {
    test_sink_t *s = (test_sink_t *)ctx;
    s->hang_called = true;
}

static void sink_panic(void *ctx) {
    test_sink_t *s = (test_sink_t *)ctx;
    s->panic_called = true;
}

static bool extract_one_frame(test_sink_t *s, sbmc_frame_t *out) {
    sbmc_decoder_t dec;
    sbmc_decoder_init(&dec);
    for (size_t i = 0; i < s->tx_len; i++) {
        if (sbmc_decoder_feed(&dec, s->tx_buf[i], out) == SBMC_FEED_FRAME) {
            s->tx_len = 0u;
            return true;
        }
    }
    s->tx_len = 0u;
    return false;
}

static void send_to_responder(sbmc_responder_t *r, const sbmc_frame_t *f) {
    uint8_t wire[SBMC_MAX_WIRE_FRAME];
    size_t n = sbmc_encode_frame(f, wire, sizeof(wire));
    assert(n > 0u);
    /* Inject printk noise before every request */
    const char *noise = "[ 1.234] printk: spurious irq\n";
    sbmc_responder_feed_bytes(r, (const uint8_t *)noise, strlen(noise));
    sbmc_responder_feed_bytes(r, wire, n);
}

static void test_responder_end_to_end(void) {
    uint8_t xfer_storage[2048];
    test_sink_t sink;
    memset(&sink, 0, sizeof(sink));

    sbmc_target_ops_t ops;
    memset(&ops, 0, sizeof(ops));
    ops.ctx = &sink;
    ops.write_bytes = sink_write;
    ops.uptime_ms = sink_uptime;
    ops.on_noise = sink_noise;
    ops.on_hang = sink_hang;
    ops.on_panic = sink_panic;

    sbmc_responder_t resp;
    sbmc_responder_init(&resp, &ops, "test-board", xfer_storage, sizeof(xfer_storage));

    /* 1. PING -> PONG */
    sbmc_frame_t req, reply;
    memset(&req, 0, sizeof(req));
    req.channel = SBMC_CH_CTRL;
    req.msg_type = SBMC_MSG_PING;
    req.flags = SBMC_FLAG_ACK_REQ;
    req.seq = 1u;
    req.len = 4u;
    memcpy(req.payload, "ping", 4u);
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_PONG && reply.ack == 1u && reply.len == 4u);
    assert(memcmp(reply.payload, "ping", 4u) == 0);

    /* 2. CMD uptime + echo + duplicate seq idempotency */
    req.msg_type = SBMC_MSG_CMD;
    req.seq = 2u;
    req.len = 6u;
    memcpy(req.payload, "uptime", 6u);
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_RESP && reply.ack == 2u);
    assert(reply.len == 15u && memcmp(reply.payload, "uptime_ms=12345", 15u) == 0);

    /* Duplicate seq=2 must replay cached response */
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.ack == 2u && memcmp(reply.payload, "uptime_ms=12345", 15u) == 0);

    /* 3. Chunked file transfer PUT (with SHA-256 + out-of-order window) + STAT + READ back */
    uint8_t blob[512];
    for (size_t i = 0; i < sizeof(blob); i++) {
        blob[i] = (uint8_t)((i * 37u + 13u) & 0xFFu);
    }
    uint32_t blob_crc = sbmc_crc32(blob, sizeof(blob));
    uint8_t blob_sha[SBMC_SHA256_LEN];
    sbmc_sha256(blob, sizeof(blob), blob_sha);

    /* XFER_BEGIN with trailing SHA-256 */
    req.channel = SBMC_CH_XFER;
    req.msg_type = SBMC_MSG_XFER_BEGIN;
    req.seq = 10u;
    sbmc_write_le32(&req.payload[0], (uint32_t)sizeof(blob));
    sbmc_write_le32(&req.payload[4], blob_crc);
    req.payload[8] = 8u;
    memcpy(&req.payload[9], "blob.bin", 8u);
    memcpy(&req.payload[17], blob_sha, SBMC_SHA256_LEN);
    req.len = (uint16_t)(17u + SBMC_SHA256_LEN);
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_ACK && reply.ack == 10u);

    /* XFER_DATA out-of-order (chunk 1, then chunk 0 + retransmit, then chunk 2) */
    uint16_t seq = 11u;
    const uint32_t offsets[3] = { 200u, 0u, 400u };
    const uint32_t lens[3] = { 200u, 200u, 112u };
    for (size_t idx = 0u; idx < 3u; idx++) {
        uint32_t off = offsets[idx];
        uint32_t chunk = lens[idx];
        req.msg_type = SBMC_MSG_XFER_DATA;
        req.seq = seq++;
        sbmc_write_le32(&req.payload[0], off);
        memcpy(&req.payload[4], blob + off, chunk);
        req.len = (uint16_t)(4u + chunk);
        send_to_responder(&resp, &req);
        assert(extract_one_frame(&sink, &reply));
        assert(reply.msg_type == SBMC_MSG_ACK && reply.ack == req.seq);
        assert(reply.len == 4u && sbmc_read_le32(&reply.payload[0]) == off);
        if (off == 0u) {
            /* Retransmit chunk 0 to verify idempotency */
            send_to_responder(&resp, &req);
            assert(extract_one_frame(&sink, &reply));
            assert(reply.msg_type == SBMC_MSG_ACK);
        }
    }

    /* XFER_END with wrong SHA-256 must NACK with SBMC_ERR_SHA256_MISMATCH */
    req.msg_type = SBMC_MSG_XFER_END;
    req.seq = seq++;
    sbmc_write_le32(&req.payload[0], blob_crc);
    memcpy(&req.payload[4], blob_sha, SBMC_SHA256_LEN);
    req.payload[4] ^= 0xFFu;
    req.len = (uint16_t)(4u + SBMC_SHA256_LEN);
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_NACK && reply.len >= 1u);
    assert(reply.payload[0] == SBMC_ERR_SHA256_MISMATCH);

    /* XFER_END with correct CRC32 + SHA-256 */
    req.msg_type = SBMC_MSG_XFER_END;
    req.seq = seq++;
    sbmc_write_le32(&req.payload[0], blob_crc);
    memcpy(&req.payload[4], blob_sha, SBMC_SHA256_LEN);
    req.len = (uint16_t)(4u + SBMC_SHA256_LEN);
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_ACK && reply.len == (8u + SBMC_SHA256_LEN));
    assert(sbmc_read_le32(&reply.payload[0]) == sizeof(blob));
    assert(sbmc_read_le32(&reply.payload[4]) == blob_crc);
    assert(memcmp(&reply.payload[8], blob_sha, SBMC_SHA256_LEN) == 0);

    /* XFER_STAT returns stored len, crc32, sha256, and filename */
    req.msg_type = SBMC_MSG_XFER_STAT;
    req.seq = seq++;
    req.len = 0u;
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(reply.msg_type == SBMC_MSG_ACK && reply.len == (9u + SBMC_SHA256_LEN + 8u));
    assert(sbmc_read_le32(&reply.payload[0]) == sizeof(blob));
    assert(sbmc_read_le32(&reply.payload[4]) == blob_crc);
    assert(memcmp(&reply.payload[8], blob_sha, SBMC_SHA256_LEN) == 0);
    assert(reply.payload[40] == 8u && memcmp(&reply.payload[41], "blob.bin", 8u) == 0);

    /* XFER_READ_REQ verify round-trip */
    uint8_t readback[512];
    uint32_t roff = 0u;
    for (;;) {
        req.msg_type = SBMC_MSG_XFER_READ_REQ;
        req.seq = seq++;
        sbmc_write_le32(&req.payload[0], roff);
        sbmc_write_le16(&req.payload[4], 200u);
        req.len = 6u;
        send_to_responder(&resp, &req);
        assert(extract_one_frame(&sink, &reply));
        assert(reply.msg_type == SBMC_MSG_XFER_READ_RESP && reply.len >= 4u);
        assert(sbmc_read_le32(&reply.payload[0]) == roff);
        uint32_t got = (uint32_t)(reply.len - 4u);
        memcpy(readback + roff, &reply.payload[4], got);
        roff += got;
        if (reply.flags & SBMC_FLAG_FINAL) {
            break;
        }
    }
    assert(roff == sizeof(blob) && memcmp(readback, blob, sizeof(blob)) == 0);

    /* 4. noise + panic + hang callbacks */
    req.channel = SBMC_CH_CTRL;
    req.msg_type = SBMC_MSG_CMD;
    req.seq = seq++;
    memcpy(req.payload, "noise 128", 9u);
    req.len = 9u;
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(sink.noise_called == 128u);

    req.seq = seq++;
    memcpy(req.payload, "panic", 5u);
    req.len = 5u;
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(sink.panic_called);

    req.seq = seq++;
    memcpy(req.payload, "hang", 4u);
    req.len = 4u;
    send_to_responder(&resp, &req);
    assert(extract_one_frame(&sink, &reply));
    assert(sink.hang_called);
}

int main(void) {
    test_crc32_vector();
    test_sha256_vectors();
    test_cobs_roundtrip();
    test_frame_and_noise_resync();
    test_responder_end_to_end();
    printf("target-c99 unit tests passed (5/5)\n");
    return 0;
}
