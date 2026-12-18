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
