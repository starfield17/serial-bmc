#ifndef SBMC_RESPONDER_H
#define SBMC_RESPONDER_H

/*
 * Pure freestanding C99 target responder state machine for Serial-BMC (SBMC/1).
 * Zero libc dependencies, zero heap allocations, tiny stack footprint.
 */

#include "sbmc_proto.h"

#ifdef __cplusplus
extern "C" {
#endif

#define SBMC_XFER_NAME_MAX 64u

typedef struct {
    void *ctx;
    void (*write_bytes)(void *ctx, const uint8_t *data, size_t len);
    uint32_t (*uptime_ms)(void *ctx);
    void (*on_noise)(void *ctx, uint32_t burst_bytes);
    void (*on_hang)(void *ctx);
    void (*on_panic)(void *ctx);
    int (*on_custom_cmd)(void *ctx, const char *cmd, size_t cmd_len,
                         uint8_t *out_resp, size_t resp_cap, bool *is_err);
} sbmc_target_ops_t;

typedef struct {
    sbmc_decoder_t    dec;
    sbmc_target_ops_t ops;
    const char       *banner;
    uint8_t          *xfer_buf;
    uint32_t          xfer_cap;
    uint32_t          xfer_expected_len;
    uint32_t          xfer_expected_crc;
    uint8_t           xfer_expected_sha256[SBMC_SHA256_LEN];
    bool              xfer_has_expected_sha256;
    uint16_t          xfer_begin_seq;
    uint32_t          xfer_written_max;
    uint32_t          xfer_stored_len;
    uint32_t          xfer_stored_crc;
    uint8_t           xfer_stored_sha256[SBMC_SHA256_LEN];
    bool              xfer_active;
    bool              xfer_complete;
    char              xfer_name[SBMC_XFER_NAME_MAX + 1u];
    uint16_t          tx_seq;
    uint32_t          tx_frames;
    bool              has_last_cmd;
    uint16_t          last_cmd_seq;
    uint32_t          last_cmd_crc;
    uint8_t           last_cmd_flags;
    uint16_t          last_cmd_resp_len;
    uint8_t           last_cmd_resp[SBMC_MAX_PAYLOAD];
    sbmc_frame_t      rx_frame;
    sbmc_frame_t      tx_frame;
    uint8_t           tx_wire[SBMC_MAX_WIRE_FRAME];
} sbmc_responder_t;

void sbmc_responder_init(sbmc_responder_t *r,
                         const sbmc_target_ops_t *ops,
                         const char *banner,
                         uint8_t *xfer_buf,
                         uint32_t xfer_cap);

/* Feed one incoming UART byte; handles complete frames automatically. */
void sbmc_responder_feed_byte(sbmc_responder_t *r, uint8_t byte);

/* Feed a buffer of incoming UART bytes. */
void sbmc_responder_feed_bytes(sbmc_responder_t *r, const uint8_t *data, size_t len);

/* Emit an unsolicited SBMC_MSG_EVENT frame on SBMC_CH_EVENT. */
void sbmc_responder_emit_event(sbmc_responder_t *r, const char *event_str);

#ifdef __cplusplus
}
#endif

#endif /* SBMC_RESPONDER_H */
