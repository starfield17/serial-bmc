#ifndef SBMC_PROTO_H
#define SBMC_PROTO_H

/*
 * Pure freestanding C99 wire protocol core for Serial-BMC (SBMC/1).
 * Zero libc dependencies: only <stdint.h>, <stddef.h>, <stdbool.h>.
 * Safe for bare-metal 32-bit/64-bit targets (-ffreestanding -nostdlib).
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SBMC_MAGIC_0          0x53u /* 'S' */
#define SBMC_MAGIC_1          0x42u /* 'B' */
#define SBMC_VERSION          0x01u

#define SBMC_HEADER_LEN       12u
#define SBMC_CRC_LEN          4u
#define SBMC_SHA256_LEN       32u
#define SBMC_MIN_DECODED_LEN  (SBMC_HEADER_LEN + SBMC_CRC_LEN)
#define SBMC_MAX_PAYLOAD      256u
#define SBMC_MAX_DECODED_LEN  (SBMC_HEADER_LEN + SBMC_MAX_PAYLOAD + SBMC_CRC_LEN) /* 272 */
#define SBMC_MAX_WIRE_BODY    280u
#define SBMC_MAX_WIRE_FRAME   288u

/* Channels */
#define SBMC_CH_CONSOLE       0u
#define SBMC_CH_CTRL          1u
#define SBMC_CH_XFER          2u
#define SBMC_CH_EVENT         3u

/* Message types */
#define SBMC_MSG_PING            0x01u
#define SBMC_MSG_PONG            0x02u
#define SBMC_MSG_ACK             0x03u
#define SBMC_MSG_NACK            0x04u
#define SBMC_MSG_CMD             0x10u
#define SBMC_MSG_RESP            0x11u
#define SBMC_MSG_XFER_BEGIN      0x20u
#define SBMC_MSG_XFER_DATA       0x21u
#define SBMC_MSG_XFER_END        0x22u
#define SBMC_MSG_XFER_READ_REQ   0x23u
#define SBMC_MSG_XFER_READ_RESP  0x24u
#define SBMC_MSG_XFER_STAT       0x25u
#define SBMC_MSG_CONSOLE_DATA    0x30u
#define SBMC_MSG_EVENT           0x31u

/* Flags */
#define SBMC_FLAG_ACK_REQ     0x01u
#define SBMC_FLAG_MORE        0x02u
#define SBMC_FLAG_ERR         0x04u
#define SBMC_FLAG_FINAL       0x08u

/* NACK error codes */
#define SBMC_ERR_UNKNOWN_CMD   0x01u
#define SBMC_ERR_BAD_ARGS      0x02u
#define SBMC_ERR_TOO_LARGE     0x03u
#define SBMC_ERR_OUT_OF_RANGE  0x04u
#define SBMC_ERR_CRC_MISMATCH  0x05u
#define SBMC_ERR_NO_XFER       0x06u
#define SBMC_ERR_BUSY          0x07u
#define SBMC_ERR_SHA256_MISMATCH 0x08u

typedef struct {
    uint8_t  channel;
    uint8_t  msg_type;
    uint8_t  flags;
    uint16_t seq;
    uint16_t ack;
    uint16_t len;
    uint8_t  payload[SBMC_MAX_PAYLOAD];
} sbmc_frame_t;

typedef struct {
    uint8_t  wire_buf[SBMC_MAX_WIRE_BODY];
    uint16_t wire_len;
    bool     overflow;
    uint32_t rx_frames;
    uint32_t rx_bad_frames;
    uint32_t rx_crc_errors;
    uint32_t rx_noise_bytes;
} sbmc_decoder_t;

typedef enum {
    SBMC_FEED_NONE = 0,
    SBMC_FEED_FRAME = 1,
    SBMC_FEED_BAD_FRAME = 2
} sbmc_feed_result_t;

typedef struct {
    uint32_t state[8];
    uint32_t total_lo;
    uint32_t total_hi;
    uint8_t  buf[64];
    size_t   buf_len;
} sbmc_sha256_ctx_t;

/* IEEE 802.3 CRC-32 (poly 0xEDB88320, init 0xFFFFFFFF, xorout 0xFFFFFFFF) */
uint32_t sbmc_crc32_init(void);
uint32_t sbmc_crc32_update(uint32_t crc, const uint8_t *data, size_t len);
uint32_t sbmc_crc32_final(uint32_t crc);
uint32_t sbmc_crc32(const uint8_t *data, size_t len);

/* Freestanding FIPS 180-4 SHA-256 (zero libc, zero 64-bit division) */
void sbmc_sha256_init(sbmc_sha256_ctx_t *ctx);
void sbmc_sha256_update(sbmc_sha256_ctx_t *ctx, const uint8_t *data, size_t len);
void sbmc_sha256_final(sbmc_sha256_ctx_t *ctx, uint8_t out[SBMC_SHA256_LEN]);
void sbmc_sha256(const uint8_t *data, size_t len, uint8_t out[SBMC_SHA256_LEN]);

/* Standard COBS encode/decode (0 on capacity/format error) */
size_t sbmc_cobs_encode(const uint8_t *in, size_t in_len, uint8_t *out, size_t out_cap);
size_t sbmc_cobs_decode(const uint8_t *in, size_t in_len, uint8_t *out, size_t out_cap, bool *ok);

/* Encode frame to [0x00][COBS(header||payload||crc32)][0x00]. Returns wire bytes or 0 on error. */
size_t sbmc_encode_frame(const sbmc_frame_t *frame, uint8_t *wire_out, size_t wire_cap);

/* Decode a raw COBS body (between 0x00 delimiters) into out_frame. */
bool sbmc_decode_body(const uint8_t *cobs_body, size_t body_len, sbmc_frame_t *out_frame, bool *crc_err);

/* Streaming byte-by-byte anti-printk decoder. */
void sbmc_decoder_init(sbmc_decoder_t *dec);
sbmc_feed_result_t sbmc_decoder_feed(sbmc_decoder_t *dec, uint8_t byte, sbmc_frame_t *out_frame);

/* Little-endian helpers */
static inline uint16_t sbmc_read_le16(const uint8_t *p) {
    return (uint16_t)((uint16_t)p[0] | ((uint16_t)p[1] << 8));
}

static inline uint32_t sbmc_read_le32(const uint8_t *p) {
    return (uint32_t)p[0]
         | ((uint32_t)p[1] << 8)
         | ((uint32_t)p[2] << 16)
         | ((uint32_t)p[3] << 24);
}

static inline void sbmc_write_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static inline void sbmc_write_le32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
    p[2] = (uint8_t)((v >> 16) & 0xFFu);
    p[3] = (uint8_t)((v >> 24) & 0xFFu);
}

#ifdef __cplusplus
}
#endif

#endif /* SBMC_PROTO_H */
