/* SPDX-License-Identifier: MIT */
#ifndef DC_KV_SUPERPOS_H
#define DC_KV_SUPERPOS_H

#include "dualcache.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    uint32_t n_heads;
    uint32_t head_dim;
    uint32_t raw_bytes;
    uint32_t isp1_bytes;
    uint32_t isc1_s2_bytes;
    uint32_t isc1_s4_bytes;
    uint32_t isc1_s8_bytes;
    uint64_t raw_l2;
    uint64_t resid_s2_l2;
    uint64_t resid_s4_l2;
    uint64_t resid_s8_l2;
    double isc1_s2_snr_db;
    double isc1_s4_snr_db;
    double isc1_s8_snr_db;
    double isc1_s8_cos;
    bool isp1_exact_ok;
    bool isc1_monotone_ok;
    bool cache_roundtrip_ok;
} dc_kv_superpos_stats_t;

typedef struct {
    uint32_t wire_len;
    uint8_t wire[1024];
} dc_kv_packed_page_t;

size_t dc_kv_head_pack_isp1(const int16_t *kv_heads, size_t n_samples, uint8_t *dst,
                             size_t dst_cap, uint32_t *out_blocks_comb);

size_t dc_kv_head_unpack_isp1(const uint8_t *src, size_t src_len, int16_t *dst,
                               size_t dst_cap_samples);

size_t dc_kv_head_pack_isc1(const int16_t *kv_heads, size_t n_samples, uint64_t seed,
                             uint32_t n_stages, uint32_t log2_m, uint8_t *dst, size_t dst_cap,
                             uint64_t *out_raw_l2, uint64_t *out_resid_l2,
                             bool *out_monotone_ok);

size_t dc_kv_head_unpack_isc1(const uint8_t *src, size_t src_len, int16_t *dst,
                               size_t dst_cap_samples);

bool dc_kv_superpos_bench(dc_kv_superpos_stats_t *out_stats);

#ifdef __cplusplus
}
#endif

#endif /* DC_KV_SUPERPOS_H */
