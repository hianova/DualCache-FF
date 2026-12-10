/* SPDX-License-Identifier: MIT */
#include "dc_kv_superpos.h"
#include "info_superpos_ring0.h"

#include <math.h>
#include <string.h>

size_t dc_kv_head_pack_isp1(const int16_t *kv_heads, size_t n_samples, uint8_t *dst,
                             size_t dst_cap, uint32_t *out_blocks_comb) {
    info_dualbasis_stats_t st;
    memset(&st, 0, sizeof(st));
    size_t n = info_dualbasis_encode(kv_heads, n_samples, dst, dst_cap, &st);
    if (out_blocks_comb != NULL) {
        *out_blocks_comb = st.blocks_comb;
    }
    return n;
}

size_t dc_kv_head_unpack_isp1(const uint8_t *src, size_t src_len, int16_t *dst,
                               size_t dst_cap_samples) {
    return info_dualbasis_decode(src, src_len, dst, dst_cap_samples);
}

size_t dc_kv_head_pack_isc1(const int16_t *kv_heads, size_t n_samples, uint64_t seed,
                             uint32_t n_stages, uint32_t log2_m, uint8_t *dst, size_t dst_cap,
                             uint64_t *out_raw_l2, uint64_t *out_resid_l2,
                             bool *out_monotone_ok) {
    info_codebook_stats_t st;
    memset(&st, 0, sizeof(st));
    size_t n = info_codebook_encode(kv_heads, n_samples, seed, n_stages, log2_m,
                                    dst, dst_cap, &st);
    if (out_raw_l2 != NULL) {
        *out_raw_l2 = st.raw_energy_l2;
    }
    if (out_resid_l2 != NULL) {
        *out_resid_l2 = st.resid_energy_l2;
    }
    if (out_monotone_ok != NULL) {
        *out_monotone_ok = st.energy_monotone_ok;
    }
    return n;
}

size_t dc_kv_head_unpack_isc1(const uint8_t *src, size_t src_len, int16_t *dst,
                               size_t dst_cap_samples) {
    return info_codebook_decode(src, src_len, dst, dst_cap_samples);
}

static void dc_compute_snr_cos(const int16_t *ref, const int16_t *hat, size_t n,
                               double *out_snr_db, double *out_cos) {
    double sig_e = 0.0;
    double err_e = 0.0;
    double hat_e = 0.0;
    double dot = 0.0;
    for (size_t i = 0U; i < n; i++) {
        double a = (double)ref[i];
        double b = (double)hat[i];
        double d = a - b;
        sig_e += a * a;
        hat_e += b * b;
        err_e += d * d;
        dot += a * b;
    }
    if (out_snr_db != NULL) {
        if (err_e > 0.0 && sig_e > 0.0) {
            *out_snr_db = 10.0 * log10(sig_e / err_e);
        } else {
            *out_snr_db = (sig_e > 0.0) ? 99.99 : 0.0;
        }
    }
    if (out_cos != NULL) {
        double denom = sqrt(sig_e * hat_e);
        *out_cos = (denom > 0.0) ? (dot / denom) : 0.0;
    }
}

bool dc_kv_superpos_bench(dc_kv_superpos_stats_t *out_stats) {
    enum { N_HEADS = 16U, HEAD_DIM = 64U, N_SAMPLES = 1024U, WIRE_CAP = 4096U };
    int16_t raw[N_SAMPLES];
    int16_t dec_isp1[N_SAMPLES];
    int16_t dec_s2[N_SAMPLES];
    int16_t dec_s4[N_SAMPLES];
    int16_t dec_s8[N_SAMPLES];
    int16_t dec_cached[N_SAMPLES];
    uint8_t wire_isp1[WIRE_CAP];
    uint8_t wire_s2[WIRE_CAP];
    uint8_t wire_s4[WIRE_CAP];
    uint8_t wire_s8[WIRE_CAP];

    memset(dec_isp1, 0, sizeof(dec_isp1));
    memset(dec_s2, 0, sizeof(dec_s2));
    memset(dec_s4, 0, sizeof(dec_s4));
    memset(dec_s8, 0, sizeof(dec_s8));
    memset(dec_cached, 0, sizeof(dec_cached));
    memset(wire_isp1, 0, sizeof(wire_isp1));
    memset(wire_s2, 0, sizeof(wire_s2));
    memset(wire_s4, 0, sizeof(wire_s4));
    memset(wire_s8, 0, sizeof(wire_s8));

    /* Deterministic 16-head x 64-dim rotary KV tensor + sparse outlier activations. */
    for (uint32_t h = 0U; h < N_HEADS; h++) {
        for (uint32_t j = 0U; j < HEAD_DIM; j++) {
            uint32_t idx = (h * HEAD_DIM) + j;
            int32_t w1 = ((j & 16U) != 0U) ? 480 : -480;
            int32_t w2 = ((j & 8U) != 0U) ? 240 : -240;
            int32_t rot = (((j & 4U) ^ ((h & 1U) << 2U)) != 0U) ? 140 : -140;
            int32_t outlier = (j == 3U || j == 27U) ? ((int32_t)(h + 1U) * 110) : 0;
            int32_t val = w1 + w2 + rot + outlier;
            if (val > 32000) {
                val = 32000;
            }
            if (val < -32000) {
                val = -32000;
            }
            raw[idx] = (int16_t)val;
        }
    }

    uint32_t blocks_comb = 0U;
    size_t isp1_len = dc_kv_head_pack_isp1(raw, N_SAMPLES, wire_isp1, sizeof(wire_isp1), &blocks_comb);
    size_t isp1_dec = dc_kv_head_unpack_isp1(wire_isp1, isp1_len, dec_isp1, N_SAMPLES);
    bool isp1_ok = (isp1_len > 0U && isp1_dec == N_SAMPLES &&
                    memcmp(raw, dec_isp1, sizeof(raw)) == 0);

    const uint64_t seed = UINT64_C(0x44434B5653555031);
    uint64_t raw_l2 = 0U, res_s2 = 0U, res_s4 = 0U, res_s8 = 0U;
    bool m2 = false, m4 = false, m8 = false;
    size_t len_s2 = dc_kv_head_pack_isc1(raw, N_SAMPLES, seed, 2U, 3U, wire_s2, sizeof(wire_s2),
                                         &raw_l2, &res_s2, &m2);
    size_t len_s4 = dc_kv_head_pack_isc1(raw, N_SAMPLES, seed, 4U, 3U, wire_s4, sizeof(wire_s4),
                                         &raw_l2, &res_s4, &m4);
    size_t len_s8 = dc_kv_head_pack_isc1(raw, N_SAMPLES, seed, 8U, 3U, wire_s8, sizeof(wire_s8),
                                         &raw_l2, &res_s8, &m8);

    size_t d2 = dc_kv_head_unpack_isc1(wire_s2, len_s2, dec_s2, N_SAMPLES);
    size_t d4 = dc_kv_head_unpack_isc1(wire_s4, len_s4, dec_s4, N_SAMPLES);
    size_t d8 = dc_kv_head_unpack_isc1(wire_s8, len_s8, dec_s8, N_SAMPLES);

    bool isc1_ok = (len_s2 > 0U && len_s4 > 0U && len_s8 > 0U &&
                    d2 == N_SAMPLES && d4 == N_SAMPLES && d8 == N_SAMPLES &&
                    m2 && m4 && m8 &&
                    res_s8 <= res_s4 && res_s4 <= res_s2 && res_s2 < raw_l2);

    double snr2 = 0.0, snr4 = 0.0, snr8 = 0.0, cos8 = 0.0;
    dc_compute_snr_cos(raw, dec_s2, N_SAMPLES, &snr2, NULL);
    dc_compute_snr_cos(raw, dec_s4, N_SAMPLES, &snr4, NULL);
    dc_compute_snr_cos(raw, dec_s8, N_SAMPLES, &snr8, &cos8);

    /* Live DualCache-FF storage roundtrip using tenant + prefix hash key */
    bool cache_ok = false;
    if (len_s8 > 0U && len_s8 <= sizeof(((dc_kv_packed_page_t *)0)->wire)) {
        dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(dc_kv_packed_page_t));
        cfg.sets = 16U;
        cfg.ways = 4U;
        cfg.tls_cap = 16U;
        cfg.total_cap = 128U;
        cfg.max_threads = 4U;
        dc_cache_t cache;
        if (dc_cache_init(&cache, &cfg)) {
            dc_tls_handle_t *th = dc_cache_register_thread(&cache);
            if (th != NULL) {
                const uint32_t tok_seq[4] = {101U, 202U, 303U, 404U};
                uint64_t rh = dc_kv_tenant_root_hash(7ULL);
                uint64_t key = dc_kv_extend_prefix_hash(rh, tok_seq, 4U);
                dc_kv_packed_page_t page_in;
                dc_kv_packed_page_t page_out;
                memset(&page_in, 0, sizeof(page_in));
                memset(&page_out, 0, sizeof(page_out));
                page_in.wire_len = (uint32_t)len_s8;
                memcpy(page_in.wire, wire_s8, len_s8);

                if (dc_cache_insert(&cache, &key, &page_in, th) &&
                    dc_cache_get(&cache, &key, th, &page_out) &&
                    page_out.wire_len == (uint32_t)len_s8) {
                    size_t dc_n = dc_kv_head_unpack_isc1(
                        page_out.wire, page_out.wire_len, dec_cached, N_SAMPLES);
                    if (dc_n == N_SAMPLES && memcmp(dec_s8, dec_cached, sizeof(dec_s8)) == 0) {
                        cache_ok = true;
                    }
                }
                dc_cache_unregister_thread(th);
            }
            dc_cache_destroy(&cache);
        }
    }

    if (out_stats != NULL) {
        memset(out_stats, 0, sizeof(*out_stats));
        out_stats->n_heads = N_HEADS;
        out_stats->head_dim = HEAD_DIM;
        out_stats->raw_bytes = (uint32_t)(N_SAMPLES * sizeof(int16_t));
        out_stats->isp1_bytes = (uint32_t)isp1_len;
        out_stats->isc1_s2_bytes = (uint32_t)len_s2;
        out_stats->isc1_s4_bytes = (uint32_t)len_s4;
        out_stats->isc1_s8_bytes = (uint32_t)len_s8;
        out_stats->raw_l2 = raw_l2;
        out_stats->resid_s2_l2 = res_s2;
        out_stats->resid_s4_l2 = res_s4;
        out_stats->resid_s8_l2 = res_s8;
        out_stats->isc1_s2_snr_db = snr2;
        out_stats->isc1_s4_snr_db = snr4;
        out_stats->isc1_s8_snr_db = snr8;
        out_stats->isc1_s8_cos = cos8;
        out_stats->isp1_exact_ok = isp1_ok;
        out_stats->isc1_monotone_ok = isc1_ok;
        out_stats->cache_roundtrip_ok = cache_ok;
    }
    return isp1_ok && isc1_ok && cache_ok;
}
