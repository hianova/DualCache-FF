#include "dualcache.h"
#include "dc_kv_superpos.h"
#include <stdio.h>

static void print_usage(void) {
    puts("DualCache-FF C17 CLI v6.0.0\n"
         "Usage: dualcache_cli <command> [options]\n"
         "  selftest                  Run deterministic C17 kernel & primitive self-tests\n"
         "  oracle-vectors --json     Emit deterministic policy/prefix/codec oracle vectors\n"
         "  sim-bench [--json]        Run deterministic Zipf + scan resistance benchmark\n"
         "  kv-superpos-bench [--json] Run INFO ISP1/ISC1 LLM KV-Cache superposition bench\n"
         "  help | --help | -h        Show this help message");
}

static int cmd_selftest(void) {
    uint64_t m = dc_pack_meta(0xABCDu, false, 2u, 1u, 100u);
    if (dc_meta_tag(m) != 0xABCDu || dc_meta_visited(m) || dc_meta_priority(m) != 2u ||
        dc_meta_pin_count(m) != 1u || dc_meta_dist(m) != 100u) return 1;
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 16u; cfg.ways = 4u; cfg.tls_cap = 32u; cfg.total_cap = 256u; cfg.max_threads = 8u;
    dc_cache_t cache;
    if (!dc_cache_init(&cache, &cfg)) return 1;
    dc_tls_handle_t *h = dc_cache_register_thread(&cache);
    uint64_t k = 42ULL, v = 9001ULL, out = 0ULL;
    bool ok = h && dc_cache_insert(&cache, &k, &v, h) && dc_cache_get(&cache, &k, h, &out) && out == v;
    dc_cache_unregister_thread(h); dc_cache_destroy(&cache);
    uint32_t col[8] = { 10u, 20u, 30u, 40u, 50u, 60u, 70u, 80u };
    uint64_t valid[1] = { 0xFFULL };
    if (!ok || dc_simd_count_cmp_u32(col, 8u, valid, 1u, DC_CMP_GT, 30u) != 5u ||
        dc_simd_sum_cmp_u32(col, 8u, valid, 1u, DC_CMP_GT, 30u) != 300ULL) return 1;
    printf("SELFTEST_PASS: simd=%s cache_line=%uB\n", dc_simd_backend_name(), DC_CACHE_LINE_BYTES);
    return 0;
}

static void print_victim_case(
    const uint64_t *metas, size_t ways, size_t hand, uint8_t prio, bool strict, bool comma) {
    dc_victim_decision_t dec;
    bool ok = dc_select_victim_in_set(metas, ways, hand, prio, strict, &dec);
    printf("    {\"metas\": [");
    for (size_t i = 0; i < ways; i++) printf("%llu%s", (unsigned long long)metas[i], i + 1u < ways ? ", " : "");
    printf("], \"hand\": %zu, \"incoming_prio\": %u, \"strict\": %s, \"decision\": ", hand, prio, strict ? "true" : "false");
    if (ok) printf("{\"way\": %zu, \"next_hand\": %zu, \"clear_visited_mask\": %u}}%s\n",
                   dec.way, dec.next_hand, dec.clear_visited_mask, comma ? "," : "");
    else printf("null}%s\n", comma ? "," : "");
}

static void fill_metas(uint64_t *vm, size_t ways, uint16_t base, bool vis, uint16_t pin, const uint32_t *d) {
    for (size_t i = 0; i < ways; i++) vm[i] = dc_pack_meta((uint16_t)(base + i), vis, 1u, pin, d ? d[i] : 0u);
}

static int cmd_oracle_vectors(void) {
    static const struct { uint16_t tag; bool vis; uint8_t prio; uint16_t pin; uint32_t dist; } mv[4] = {
        { 0x1234u, false, 1u, 0u, 0u }, { 0xFFFFu, true, 127u, 65535u, 0x00FFFFFFu },
        { 0x0000u, true, 0u, 1u, 42u }, { 0xBEEFu, false, 2u, 3u, 500u }
    };
    printf("{\n  \"meta_vectors\": [\n");
    for (size_t i = 0; i < 4u; i++) {
        printf("    {\"tag\": %u, \"visited\": %s, \"priority\": %u, \"pin\": %u, \"dist\": %u, \"packed\": %llu}%s\n",
               mv[i].tag, mv[i].vis ? "true" : "false", mv[i].prio, mv[i].pin, mv[i].dist,
               (unsigned long long)dc_pack_meta(mv[i].tag, mv[i].vis, mv[i].prio, mv[i].pin, mv[i].dist),
               i < 3u ? "," : "");
    }
    printf("  ],\n  \"victim_vectors\": [\n");
    uint64_t vm[8];
    const uint32_t bd[4] = { 5u, 100u, 12u, 25u };
    fill_metas(vm, 4u, 1u, false, 1u, NULL); print_victim_case(vm, 4u, 0u, 1u, false, true);
    fill_metas(vm, 4u, 1u, false, 0u, NULL); print_victim_case(vm, 4u, 1u, 0u, true, true);
    fill_metas(vm, 4u, 1u, true, 0u, bd);    print_victim_case(vm, 4u, 0u, 1u, false, true);
    for (size_t i = 0; i < 4u; i++) vm[i] = dc_pack_meta((uint16_t)(i + 1u), i != 2u, 1u, 0u, 0u);
    print_victim_case(vm, 4u, 0u, 1u, false, true);
    fill_metas(vm, 8u, 10u, true, 0u, NULL); print_victim_case(vm, 8u, 3u, 1u, false, false);

    const uint64_t tids[4] = { 1ULL, 7ULL, 101ULL, 202ULL };
    const uint32_t b0[4] = { 1u, 2u, 3u, 4u }, b1[4] = { 5u, 6u, 7u, 8u };
    printf("  ],\n  \"prefix_vectors\": [\n");
    for (size_t i = 0; i < 4u; i++) {
        uint64_t rh = dc_kv_tenant_root_hash(tids[i]), h1 = dc_kv_extend_prefix_hash(rh, b0, 4u), h2 = dc_kv_extend_prefix_hash(h1, b1, 4u);
        printf("    {\"tenant_id\": %llu, \"root_hash\": %llu, \"b0_hash\": %llu, \"b1_hash\": %llu}%s\n",
               (unsigned long long)tids[i], (unsigned long long)rh, (unsigned long long)h1, (unsigned long long)h2, i < 3u ? "," : "");
    }
    const uint64_t f64_bits[16] = {
        0ULL, 0x8000000000000000ULL, 0ULL, 1ULL, 0x8000000000000001ULL, 0x000FFFFFFFFFFFFFULL,
        0x800FFFFFFFFFFFFFULL, 0x7FF0000000000000ULL, 0xFFF0000000000000ULL,
        0x7FF8000000000000ULL, 0xFFF8123456789ABCULL, 0x7FFFFFFFFFFFFFFFULL,
        0x7FF0000000000001ULL, 0x7FF0DEADBEEFCAFEULL, 0xFFF0000000000001ULL, 0xFFF7FFFFFFFFFFFFULL
    };
    const uint32_t f32_bits[11] = {
        0u, 0x80000000u, 1u, 0x80000001u, 0x007FFFFFu, 0x7F800000u, 0xFF800000u, 0x7FC00000u, 0x7F800001u, 0x7FBFCAFEu, 0xFF801337u
    };
    double f64_out[16]; float f32_out[11];
    dc_lossless_f64_page_t f64p; dc_lossless_f32_page_t f32p;
    if (!dc_lossless_f64_encode(&f64p, f64_bits, 16u)) return 1;
    if (!dc_lossless_f32_encode(&f32p, f32_bits, 11u)) { dc_lossless_f64_destroy(&f64p); return 1; }
    bool ok = dc_lossless_f64_decode_all(&f64p, f64_out) && dc_lossless_f32_decode_all(&f32p, f32_out);
    dc_lossless_f64_destroy(&f64p); dc_lossless_f32_destroy(&f32p);
    if (!ok) return 1;

    printf("  ],\n  \"cold_vectors\": {\n    \"minimal_bit_width\": {");
    const uint64_t mvals[6] = { 0ULL, 1ULL, 2ULL, 255ULL, 256ULL, UINT64_MAX };
    for (size_t i = 0; i < 6u; i++) printf("\"%llu\": %u%s", (unsigned long long)mvals[i], dc_minimal_bit_width(mvals[i]), i < 5u ? ", " : "");
    printf("},\n    \"bit_packed_byte_len\": {");
    const size_t bpl[6][2] = { {0,0}, {10,0}, {1,1}, {8,1}, {9,1}, {10,64} };
    for (size_t i = 0; i < 6u; i++)
        printf("\"%zu_%zu\": %zu%s", bpl[i][0], bpl[i][1], dc_bit_packed_byte_len(bpl[i][0], (uint8_t)bpl[i][1]), i < 5u ? ", " : "");
    printf("},\n    \"f64_special_bits\": [");
    for (size_t i = 0; i < 16u; i++) { uint64_t b = 0; memcpy(&b, &f64_out[i], 8); printf("%llu%s", (unsigned long long)b, i < 15u ? ", " : ""); }
    printf("],\n    \"f32_special_bits\": [");
    for (size_t i = 0; i < 11u; i++) { uint32_t b = 0; memcpy(&b, &f32_out[i], 4); printf("%u%s", b, i < 10u ? ", " : ""); }
    printf("]\n  }\n}\n");
    return 0;
}

static int cmd_sim_bench(bool as_json) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 64u; cfg.ways = 4u; cfg.tls_cap = 64u; cfg.total_cap = 1024u; cfg.max_threads = 4u;
    dc_cache_t cache;
    if (!dc_cache_init(&cache, &cfg)) return 1;
    dc_tls_handle_t *h = dc_cache_register_thread(&cache);
    if (!h) { dc_cache_destroy(&cache); return 1; }
    uint64_t st_rng = 0x517CC1B727220A95ULL;
    for (size_t i = 0; i < 4000u; i++) {
        st_rng ^= st_rng >> 12; st_rng ^= st_rng << 25; st_rng ^= st_rng >> 27;
        uint64_t key = (i % 5u == 0u) ? (10000ULL + i) : (((st_rng * 0x2545F4914F6CDD1DULL) >> 56) % 180ULL);
        uint64_t val = key ^ 0xA5A5ULL, out = 0ULL;
        if (!dc_cache_get(&cache, &key, h, &out))
            (void)dc_cache_insert_with_control(&cache, &key, &val, i % 5u ? dc_ctrl_standard() : dc_ctrl_ephemeral(), h);
    }
    dc_tls_handle_flush_stats(h);
    dc_cache_stats_t st = dc_cache_stats(&cache);
    if (as_json) printf("{\"tls_hits\": %llu, \"global_hits\": %llu, \"misses\": %llu, \"inserts\": %llu, \"evictions\": %llu, \"pin_rejects\": %llu, \"hit_rate\": %.4f}\n",
                        (unsigned long long)st.tls_hits, (unsigned long long)st.global_hits, (unsigned long long)st.misses,
                        (unsigned long long)st.inserts, (unsigned long long)st.evictions, (unsigned long long)st.pin_rejects, dc_stats_hit_rate(&st));
    else printf("SIM_BENCH: hits=%llu/%llu (rate=%.4f) inserts=%llu evictions=%llu pin_rejects=%llu\n",
                (unsigned long long)dc_stats_total_hits(&st), (unsigned long long)(dc_stats_total_hits(&st) + st.misses),
                dc_stats_hit_rate(&st), (unsigned long long)st.inserts, (unsigned long long)st.evictions, (unsigned long long)st.pin_rejects);
    dc_cache_unregister_thread(h); dc_cache_destroy(&cache);
    return 0;
}

static int cmd_kv_superpos_bench(bool as_json) {
    dc_kv_superpos_stats_t st;
    if (!dc_kv_superpos_bench(&st)) {
        fprintf(stderr, "KV_SUPERPOS_BENCH_FAIL\n");
        return 1;
    }
    if (as_json) {
        printf("{\"ok\":true,\"n_heads\":%u,\"head_dim\":%u,\"raw_bytes\":%u,"
               "\"isp1\":{\"bytes\":%u,\"ratio\":%.2f,\"exact\":%s},"
               "\"isc1\":[{\"stages\":2,\"bytes\":%u,\"ratio\":%.2f,\"snr_db\":%.2f,\"resid_l2\":%llu},"
               "{\"stages\":4,\"bytes\":%u,\"ratio\":%.2f,\"snr_db\":%.2f,\"resid_l2\":%llu},"
               "{\"stages\":8,\"bytes\":%u,\"ratio\":%.2f,\"snr_db\":%.2f,\"cos\":%.5f,\"resid_l2\":%llu}],"
               "\"raw_l2\":%llu,\"cache_roundtrip\":%s}\n",
               st.n_heads, st.head_dim, st.raw_bytes,
               st.isp1_bytes, (double)st.raw_bytes / (double)st.isp1_bytes, st.isp1_exact_ok ? "true" : "false",
               st.isc1_s2_bytes, (double)st.raw_bytes / (double)st.isc1_s2_bytes, st.isc1_s2_snr_db, (unsigned long long)st.resid_s2_l2,
               st.isc1_s4_bytes, (double)st.raw_bytes / (double)st.isc1_s4_bytes, st.isc1_s4_snr_db, (unsigned long long)st.resid_s4_l2,
               st.isc1_s8_bytes, (double)st.raw_bytes / (double)st.isc1_s8_bytes, st.isc1_s8_snr_db, st.isc1_s8_cos, (unsigned long long)st.resid_s8_l2,
               (unsigned long long)st.raw_l2, st.cache_roundtrip_ok ? "true" : "false");
    } else {
        printf("KV_SUPERPOS_BENCH_PASS: heads=%ux%u raw=%uB | ISP1=%uB (%.2fx exact=%d) | "
               "ISC1(s2=%uB/%.1fdB, s4=%uB/%.1fdB, s8=%uB/%.1fdB cos=%.4f) | cache_rt=PASS\n",
               st.n_heads, st.head_dim, st.raw_bytes,
               st.isp1_bytes, (double)st.raw_bytes / (double)st.isp1_bytes, st.isp1_exact_ok ? 1 : 0,
               st.isc1_s2_bytes, st.isc1_s2_snr_db,
               st.isc1_s4_bytes, st.isc1_s4_snr_db,
               st.isc1_s8_bytes, st.isc1_s8_snr_db, st.isc1_s8_cos);
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) { print_usage(); return 1; }
    const char *cmd = argv[1];
    if (!strcmp(cmd, "help") || !strcmp(cmd, "--help") || !strcmp(cmd, "-h")) { print_usage(); return 0; }
    if (!strcmp(cmd, "selftest")) return cmd_selftest();
    if (!strcmp(cmd, "oracle-vectors")) return (argc >= 3 && !strcmp(argv[2], "--json")) ? cmd_oracle_vectors() : 1;
    if (!strcmp(cmd, "sim-bench")) return cmd_sim_bench(argc >= 3 && !strcmp(argv[2], "--json"));
    if (!strcmp(cmd, "kv-superpos-bench")) return cmd_kv_superpos_bench(argc >= 3 && !strcmp(argv[2], "--json"));
    fprintf(stderr, "Unknown command: %s\n", cmd);
    return 1;
}
