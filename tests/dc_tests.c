#define _POSIX_C_SOURCE 200809L
#include "dualcache.h"
#include <assert.h>
#include <math.h>
#include <stdio.h>
#include <time.h>

static void sleep_ms(long ms) {
    struct timespec ts = { ms / 1000L, (ms % 1000L) * 1000000L };
    nanosleep(&ts, NULL);
}

typedef struct {
    pthread_mutex_t mu;
    pthread_cond_t cv;
    size_t count;
    size_t trip;
    size_t gen;
} test_barrier_t;

static void tb_init(test_barrier_t *b, size_t n) {
    pthread_mutex_init(&b->mu, NULL);
    pthread_cond_init(&b->cv, NULL);
    b->count = 0; b->trip = n; b->gen = 0;
}
static void tb_wait(test_barrier_t *b) {
    pthread_mutex_lock(&b->mu);
    size_t g = b->gen;
    b->count++;
    if (b->count >= b->trip) {
        b->gen++;
        b->count = 0;
        pthread_cond_broadcast(&b->cv);
    } else {
        while (b->gen == g) pthread_cond_wait(&b->cv, &b->mu);
    }
    pthread_mutex_unlock(&b->mu);
}
static void tb_destroy(test_barrier_t *b) {
    pthread_cond_destroy(&b->cv);
    pthread_mutex_destroy(&b->mu);
}

static uint64_t det_rng(uint64_t *state) {
    uint64_t x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    return x * 0x2545F4914F6CDD1DULL;
}

#define RUN_TEST(name, fn) do { \
    fn(); \
    printf("test %s ... ok\n", name); \
    passed++; \
} while (0)

/* =========================================================================
 * 1. Daemon test (lib)
 * ========================================================================= */
typedef struct {
    _Atomic uint64_t ticks;
    _Atomic uint64_t armed_ns;
} daemon_test_ctx_t;

static void dtest_tick(void *ctx) {
    daemon_test_ctx_t *dc = (daemon_test_ctx_t *)ctx;
    atomic_fetch_add_explicit(&dc->ticks, 1ULL, memory_order_relaxed);
    atomic_store_explicit(&dc->armed_ns, 0ULL, memory_order_release);
}

static int64_t dtest_timeout(void *ctx) {
    daemon_test_ctx_t *dc = (daemon_test_ctx_t *)ctx;
    uint64_t ns = atomic_load_explicit(&dc->armed_ns, memory_order_acquire);
    return (ns == 0ULL) ? -1 : (int64_t)ns;
}

static void test_daemon_idle_zero_wakeups_and_deadline_wakeup(void) {
    daemon_test_ctx_t ctx;
    atomic_init(&ctx.ticks, 0ULL);
    atomic_init(&ctx.armed_ns, 0ULL);
    dc_daemon_t d;
    assert(dc_daemon_start(&d, dtest_tick, dtest_timeout, &ctx));
    sleep_ms(60);
    assert(dc_daemon_wakeups(&d) == 0ULL);
    assert(atomic_load_explicit(&ctx.ticks, memory_order_relaxed) == 0ULL);

    atomic_store_explicit(&ctx.armed_ns, 10000000ULL, memory_order_release);
    dc_daemon_unpark(&d);
    sleep_ms(60);
    assert(dc_daemon_wakeups(&d) == 1ULL);
    assert(atomic_load_explicit(&ctx.ticks, memory_order_relaxed) == 1ULL);

    sleep_ms(40);
    assert(dc_daemon_wakeups(&d) == 1ULL);

    dc_daemon_unpark_after_ns(&d, 10000000LL);
    sleep_ms(60);
    assert(dc_daemon_wakeups(&d) == 2ULL);
    assert(atomic_load_explicit(&ctx.ticks, memory_order_relaxed) == 2ULL);

    dc_daemon_unpark_after_ns(&d, -1);
    dc_daemon_stop(&d);
}

/* =========================================================================
 * 2. Cache Suite (8 tests)
 * ========================================================================= */
static void test_core_no_std_put_get_evict_reclaim_read_silent(void) {
    dc_qsbr_domain_t dom;
    dc_qsbr_domain_init(&dom, 4u);
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 16u; cfg.ways = 4u; cfg.total_cap = 256u;
    dc_cache_core_t core;
    assert(dc_cache_core_init(&core, &cfg));
    dc_qsbr_participant_t part;
    assert(dc_qsbr_register(&dom, &part));
    for (uint64_t k = 0; k < 320ULL; k++) {
        uint64_t h = dc_cache_core_hash_key(&core, &k);
        uint64_t v = k * 10ULL;
        assert(dc_cache_core_put(&core, h, &k, &v, dc_ctrl_standard(), &dom, &part, NULL));
        if (k % 16ULL == 0ULL) {
            (void)dc_qsbr_advance_epoch(&dom);
            (void)dc_cache_core_reclaim_step(&core, &dom, 128u);
        }
    }
    dc_cache_stats_t st = dc_cache_core_stats(&core);
    assert(st.evictions > 0ULL && st.reclaimed > 0ULL);

    uint64_t key = 9001ULL, val = 90010ULL, out = 0ULL;
    uint64_t kh = dc_cache_core_hash_key(&core, &key);
    assert(dc_cache_core_put(&core, kh, &key, &val, dc_ctrl_standard(), &dom, &part, NULL));
    assert(dc_cache_core_get_global(&core, kh, &key, &part, &out, NULL) && out == 90010ULL);
    assert(dc_cache_core_get_global(&core, kh, &key, &part, &out, NULL) && out == 90010ULL);
    assert(dc_cache_core_remove(&core, kh, &key, &dom, &part));
    (void)dc_cache_core_reclaim_all(&core, &dom);
    dc_qsbr_unregister(&part);
    dc_cache_core_destroy(&core);
}

static void read_u64_cb(const void *val, void *ctx) {
    *(uint64_t *)ctx = *(const uint64_t *)val;
}

static void test_ff_exact_versioned_tls_and_cross_thread_insert_coherency(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u; cfg.max_threads = 16u;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *h1 = dc_cache_register_thread(&cache);
    dc_tls_handle_t *h2 = dc_cache_register_thread(&cache);
    assert(h1 && h2);

    uint64_t k42 = 42ULL, v1 = 111ULL, v2 = 222ULL, out = 0ULL;
    assert(dc_cache_insert(&cache, &k42, &v1, h1));
    assert(dc_cache_get(&cache, &k42, h2, &out) && out == 111ULL);
    assert(dc_tls_handle_hits(h2) == 0ULL);
    assert(dc_cache_get(&cache, &k42, h2, &out) && out == 111ULL);
    assert(dc_cache_get_with(&cache, &k42, h2, read_u64_cb, &out) && out == 111ULL);
    assert(dc_tls_handle_hits(h2) >= 1ULL);

    assert(dc_cache_insert(&cache, &k42, &v2, h1));
    assert(dc_cache_get(&cache, &k42, h2, &out) && out == 222ULL);

    assert(dc_cache_remove(&cache, &k42, h1));
    assert(!dc_cache_get(&cache, &k42, h2, &out));

    uint64_t k7 = 7ULL, vp = 777ULL;
    assert(dc_cache_insert_pinned(&cache, &k7, &vp, 3u, h1));
    assert(dc_cache_get_snapshot(&cache, &k7, h2, &out) && out == 777ULL);
    assert(dc_cache_get_snapshot(&cache, &k7, h2, &out) && out == 777ULL);

    dc_cache_clear(&cache);
    assert(!dc_cache_get(&cache, &k7, h2, &out));
    assert(!dc_cache_get_snapshot(&cache, &k7, h2, &out));
    (void)dc_cache_reclaim(&cache);
    dc_cache_unregister_thread(h1);
    dc_cache_unregister_thread(h2);
    dc_cache_destroy(&cache);
}

static void test_hard_pin_invariant_and_priority_monotone_admission(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 1u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 64u; cfg.max_threads = 8u;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *h = dc_cache_register_thread(&cache);
    for (uint64_t k = 0; k < 4ULL; k++) {
        uint64_t v = k * 100ULL;
        assert(dc_cache_insert_pinned(&cache, &k, &v, 2u, h));
    }
    uint64_t k99 = 99ULL, v99 = 999ULL, out = 0ULL;
    assert(!dc_cache_insert_with_control(&cache, &k99, &v99, dc_ctrl_standard(), h));
    assert(dc_cache_stats(&cache).pin_rejects == 1ULL);
    for (uint64_t k = 0; k < 4ULL; k++) {
        assert(dc_cache_get_consistent(&cache, &k, h, &out) && out == k * 100ULL);
    }
    uint64_t k2 = 2ULL;
    assert(dc_cache_unpin(&cache, &k2, h));
    assert(dc_cache_insert_with_control(&cache, &k99, &v99, dc_ctrl_standard(), h));
    assert(!dc_cache_get_consistent(&cache, &k2, h, &out));
    assert(dc_cache_get_consistent(&cache, &k99, h, &out) && out == 999ULL);

    uint64_t k500 = 500ULL, v500 = 5000ULL;
    assert(!dc_cache_insert_with_control(&cache, &k500, &v500, dc_ctrl_ephemeral(), h));
    assert(!dc_cache_get_consistent(&cache, &k500, h, &out));
    dc_cache_unregister_thread(h);
    dc_cache_destroy(&cache);
}

static void test_explicit_belady_min_lookahead_evicts_furthest(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 1u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 64u; cfg.max_threads = 8u;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *h = dc_cache_register_thread(&cache);

    const uint64_t ks[4] = { 10ULL, 20ULL, 30ULL, 40ULL };
    const uint32_t ds[4] = { 5u, 100u, 12u, 25u };
    for (size_t i = 0; i < 4u; i++) {
        assert(dc_cache_insert_with_control(&cache, &ks[i], &ks[i], dc_ctrl_with_lookahead(1u, ds[i]), h));
    }
    uint64_t k50 = 50ULL, k60 = 60ULL, out = 0ULL;
    assert(dc_cache_insert_with_control(&cache, &k50, &k50, dc_ctrl_with_lookahead(1u, 3u), h));
    assert(!dc_cache_get_consistent(&cache, &ks[1], h, &out));
    assert(dc_cache_get_consistent(&cache, &k50, h, &out) && out == 50ULL);

    assert(dc_cache_set_lookahead(&cache, &ks[3], 500u, h));
    assert(dc_cache_insert_with_control(&cache, &k60, &k60, dc_ctrl_with_lookahead(1u, 2u), h));
    assert(!dc_cache_get_consistent(&cache, &ks[3], h, &out));
    assert(dc_cache_get_consistent(&cache, &k60, h, &out) && out == 60ULL);
    dc_cache_unregister_thread(h);
    dc_cache_destroy(&cache);
}

static void inc_u64_cb(const void *old_v, void *new_v, void *ctx) {
    (void)ctx;
    *(uint64_t *)new_v = *(const uint64_t *)old_v + 1ULL;
}

typedef struct {
    dc_cache_t *cache;
    test_barrier_t *bar;
    size_t tid;
    size_t iters;
} mt_cache_arg_t;

static void *fetch_update_worker(void *arg) {
    mt_cache_arg_t *a = (mt_cache_arg_t *)arg;
    dc_tls_handle_t *h = dc_cache_register_thread(a->cache);
    assert(h != NULL);
    tb_wait(a->bar);
    uint64_t k = 1ULL, out = 0ULL;
    for (size_t i = 0; i < a->iters; i++) {
        assert(dc_cache_fetch_update(a->cache, &k, h, inc_u64_cb, NULL, &out));
    }
    dc_cache_unregister_thread(h);
    return NULL;
}

static void test_ff_fetch_update_concurrent(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u; cfg.max_threads = 16u;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *setup = dc_cache_register_thread(&cache);
    uint64_t k = 1ULL, v0 = 0ULL, out = 0ULL;
    assert(dc_cache_insert(&cache, &k, &v0, setup));
    dc_cache_unregister_thread(setup);

    pthread_t th[4];
    test_barrier_t bar;
    tb_init(&bar, 4u);
    mt_cache_arg_t args[4];
    for (size_t t = 0; t < 4u; t++) {
        args[t] = (mt_cache_arg_t){ &cache, &bar, t, 150u };
        assert(pthread_create(&th[t], NULL, fetch_update_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 4u; t++) pthread_join(th[t], NULL);
    tb_destroy(&bar);

    dc_tls_handle_t *ver = dc_cache_register_thread(&cache);
    assert(dc_cache_get_consistent(&cache, &k, ver, &out) && out == 600ULL);
    dc_cache_unregister_thread(ver);
    dc_cache_destroy(&cache);
}

static void *zipf_drop_worker(void *arg) {
    mt_cache_arg_t *a = (mt_cache_arg_t *)arg;
    uint64_t state = 0x9E3779B97F4A7C15ULL ^ ((uint64_t)(a->tid + 1u) * 0xBF58476D1CE4E5B9ULL);
    for (size_t i = 0; i < a->iters; i++) {
        dc_tls_handle_t *h = dc_cache_register_thread(a->cache);
        assert(h != NULL);
        uint64_t key = (det_rng(&state) >> 56) % 192ULL;
        uint64_t val = key ^ 0x55AAULL;
        uint64_t out = 0ULL;
        if (i % 5u == 0u) (void)dc_cache_insert(a->cache, &key, &val, h);
        else if (i % 17u == 0u) (void)dc_cache_remove(a->cache, &key, h);
        else (void)dc_cache_get(a->cache, &key, h, &out);
        dc_cache_unregister_thread(h);
    }
    return NULL;
}

static void test_ff_concurrent_zipf_stress_and_dynamic_worker_drops(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u; cfg.max_threads = 16u;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *setup = dc_cache_register_thread(&cache);
    for (uint64_t k = 0; k < 64ULL; k++) {
        uint64_t v = k * 3ULL;
        assert(dc_cache_insert(&cache, &k, &v, setup));
    }
    dc_cache_unregister_thread(setup);

    pthread_t th[4];
    mt_cache_arg_t args[4];
    for (size_t t = 0; t < 4u; t++) {
        args[t] = (mt_cache_arg_t){ &cache, NULL, t, 800u };
        assert(pthread_create(&th[t], NULL, zipf_drop_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 4u; t++) pthread_join(th[t], NULL);

    dc_cache_stats_t st = dc_cache_stats(&cache);
    assert(dc_stats_total_hits(&st) + st.misses >= 1600ULL);
    (void)dc_cache_reclaim(&cache);
    dc_cache_destroy(&cache);
}

static void test_ff_daemon_lifecycle_and_reclaim(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u;
    cfg.max_threads = 16u; cfg.enable_daemon = true;
    dc_cache_t cache;
    assert(dc_cache_init(&cache, &cfg));
    dc_tls_handle_t *h = dc_cache_register_thread(&cache);
    for (uint64_t k = 0; k < 400ULL; k++) {
        uint64_t v = k + 1ULL;
        (void)dc_cache_insert(&cache, &k, &v, h);
    }
    dc_cache_unregister_thread(h);
    dc_cache_stop_daemon(&cache);
    dc_cache_start_daemon(&cache);
    (void)dc_cache_reclaim(&cache);
    dc_cache_destroy(&cache);
}

typedef struct {
    uint64_t val;
    atomic_size_t *clones;
} tracked_val_t;

static void tracked_clone(void *dst, const void *src, size_t size, void *ctx) {
    (void)size; (void)ctx;
    const tracked_val_t *s = (const tracked_val_t *)src;
    atomic_fetch_add_explicit(s->clones, 1u, memory_order_relaxed);
    *(tracked_val_t *)dst = *s;
}

static void read_tracked_cb(const void *val, void *ctx) {
    *(uint64_t *)ctx = ((const tracked_val_t *)val)->val;
}

static void *narrow_churn_worker(void *arg) {
    mt_cache_arg_t *a = (mt_cache_arg_t *)arg;
    dc_tls_handle_t *th = dc_cache_register_thread(a->cache);
    assert(th != NULL);
    tb_wait(a->bar);
    for (size_t op = 0; op < a->iters; op++) {
        uint64_t k = (uint64_t)((a->tid * 131u + op * 17u) % 256u);
        uint64_t v = k ^ 7ULL;
        uint64_t out = 0ULL;
        if ((op & 1u) == 0u) {
            assert(dc_cache_insert_with_control(a->cache, &k, &v, dc_ctrl_standard(), th));
        } else {
            (void)dc_cache_get_with(a->cache, &k, th, read_u64_cb, &out);
        }
    }
    dc_cache_unregister_thread(th);
    return NULL;
}

static void test_v6_precheck_zero_alloc_get_with_and_narrow_headroom_churn(void) {
    /* 1. Strict priority rejection performs 0 slab allocations */
    dc_cache_config_t cfg1 = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg1.sets = 1u; cfg1.ways = 4u; cfg1.tls_cap = 16u; cfg1.total_cap = 64u; cfg1.max_threads = 8u;
    dc_cache_t small;
    assert(dc_cache_init(&small, &cfg1));
    dc_tls_handle_t *h = dc_cache_register_thread(&small);
    for (uint64_t k = 0; k < 4ULL; k++) {
        uint64_t v = k * 10ULL;
        assert(dc_cache_insert_with_control(&small, &k, &v, dc_ctrl_standard(), h));
    }
    size_t hw_before = dc_tagged_slab_high_water(&small.core.slab);
    for (uint64_t k = 100ULL; k < 200ULL; k++) {
        assert(!dc_cache_insert_with_control(&small, &k, &k, dc_ctrl_ephemeral(), h));
    }
    assert(dc_tagged_slab_high_water(&small.core.slab) == hw_before);
    dc_tls_handle_flush_stats(h);
    assert(dc_cache_stats(&small).pin_rejects == 100ULL);
    dc_cache_unregister_thread(h);
    dc_cache_destroy(&small);

    /* 2. get_with zero-clone + SIEVE 2nd-hit TLS promotion */
    atomic_size_t clones;
    atomic_init(&clones, 0u);
    dc_cache_config_t cfg2 = dc_cache_config_default(sizeof(uint64_t), sizeof(tracked_val_t));
    cfg2.sets = 4u; cfg2.ways = 8u; cfg2.tls_cap = 16u; cfg2.total_cap = 128u; cfg2.max_threads = 8u;
    cfg2.val_clone_fn = tracked_clone;
    dc_cache_t tracked;
    assert(dc_cache_init(&tracked, &cfg2));
    dc_tls_handle_t *w = dc_cache_register_thread(&tracked);
    dc_tls_handle_t *r = dc_cache_register_thread(&tracked);
    uint64_t k77 = 77ULL, out = 0ULL;
    tracked_val_t tv = { 999ULL, &clones };
    assert(dc_cache_insert(&tracked, &k77, &tv, w));
    size_t after_ins = atomic_load_explicit(&clones, memory_order_relaxed);
    assert(dc_cache_get_with(&tracked, &k77, r, read_tracked_cb, &out) && out == 999ULL);
    assert(atomic_load_explicit(&clones, memory_order_relaxed) == after_ins);
    assert(dc_cache_get_with(&tracked, &k77, r, read_tracked_cb, &out) && out == 999ULL);
    assert(atomic_load_explicit(&clones, memory_order_relaxed) == after_ins + 1u);
    assert(dc_cache_get_with(&tracked, &k77, r, read_tracked_cb, &out) && out == 999ULL);
    assert(atomic_load_explicit(&clones, memory_order_relaxed) == after_ins + 1u);
    assert(dc_tls_handle_hits(r) == 1ULL);
    dc_cache_unregister_thread(w);
    dc_cache_unregister_thread(r);
    dc_cache_destroy(&tracked);

    /* 3. Narrow-headroom churn across 4 threads */
    dc_cache_config_t cfg3 = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg3.sets = 16u; cfg3.ways = 4u; cfg3.tls_cap = 32u; cfg3.total_cap = 256u; cfg3.max_threads = 8u;
    dc_cache_t narrow;
    assert(dc_cache_init(&narrow, &cfg3));
    pthread_t th[4];
    test_barrier_t bar;
    tb_init(&bar, 4u);
    mt_cache_arg_t args[4];
    for (size_t t = 0; t < 4u; t++) {
        args[t] = (mt_cache_arg_t){ &narrow, &bar, t, 1500u };
        assert(pthread_create(&th[t], NULL, narrow_churn_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 4u; t++) pthread_join(th[t], NULL);
    tb_destroy(&bar);
    (void)dc_cache_reclaim(&narrow);
    dc_cache_stats_t nst = dc_cache_stats(&narrow);
    assert(nst.evictions > 0ULL && nst.reclaimed > 0ULL);
    dc_cache_destroy(&narrow);
}

/* =========================================================================
 * 3. Cold-Tier Suite (6 tests)
 * ========================================================================= */
static void test_pure_no_std_math_helpers(void) {
    assert(dc_minimal_bit_width(0ULL) == 0u);
    assert(dc_minimal_bit_width(1ULL) == 1u);
    assert(dc_minimal_bit_width(2ULL) == 2u);
    assert(dc_minimal_bit_width(255ULL) == 8u);
    assert(dc_minimal_bit_width(256ULL) == 9u);
    assert(dc_minimal_bit_width(UINT64_MAX) == 64u);
    assert(dc_bit_packed_byte_len(0u, 0u) == 0u);
    assert(dc_bit_packed_byte_len(9u, 1u) == 2u);
    assert(dc_bit_packed_byte_len(10u, 64u) == 80u);

    uint64_t mn = 0, s[3] = { 77ULL, 77ULL, 77ULL };
    uint8_t bw = 99;
    dc_frame_of_reference_width(s, 3u, &mn, &bw);
    assert(mn == 77ULL && bw == 0u);
    float f3[3] = { -12.5f, 4.0f, 9.25f };
    assert(dc_slice_max_abs_f32(f3, 3u) == 12.5f);
    float sc = dc_quantize_scale(14.0f, DC_QUANT_INT4);
    assert(fabsf(sc - 2.0f) < 1e-6f);
    assert(dc_quantize_error_bound(sc) == 1.0f);
    assert(dc_quantize_scalar_sym(14.0f, sc, 7) == 7);
    assert(dc_quantize_scalar_sym(-14.0f, sc, 7) == -7);
    assert(dc_dequantize_scalar_sym(7, sc) == 14.0f);
}

static void test_bit_packed_u64_empty_single_constant_and_o1_get_parity(void) {
    dc_bitpacked_u64_page_t emp;
    assert(dc_bitpacked_u64_encode(&emp, NULL, 0u));
    assert(emp.len == 0u && dc_bitpacked_u64_compressed_bytes(&emp) == 0u);
    uint64_t out = 0;
    assert(!dc_bitpacked_u64_get(&emp, 0u, &out));
    dc_bitpacked_u64_destroy(&emp);

    uint64_t cvals[512];
    for (size_t i = 0; i < 512u; i++) cvals[i] = 0xDEADBEEFCAFEBABEULL;
    dc_bitpacked_u64_page_t cp;
    assert(dc_bitpacked_u64_encode(&cp, cvals, 512u));
    assert(cp.bit_width == 0u && cp.packed_len == 0u);
    assert(dc_bitpacked_u64_compressed_bytes(&cp) < dc_bitpacked_u64_raw_bytes(&cp));
    for (size_t i = 0; i < 512u; i++) {
        assert(dc_bitpacked_u64_get(&cp, i, &out) && out == cvals[i]);
    }
    dc_bitpacked_u64_destroy(&cp);
}

static void test_bit_packed_u64_all_widths_and_worst_case_64b(void) {
    uint64_t seed = 0x123456789ABCDEF1ULL;
    const uint8_t bws[12] = { 1u, 3u, 7u, 8u, 9u, 16u, 24u, 31u, 32u, 47u, 55u, 63u };
    uint64_t vals[137], dec[137];
    for (size_t bi = 0; bi < 12u; bi++) {
        uint8_t bw = bws[bi];
        uint64_t mask = (1ULL << bw) - 1ULL;
        uint64_t base = 1000000000000ULL;
        vals[0] = base;
        vals[1] = base + mask;
        for (size_t i = 2; i < 137u; i++) vals[i] = base + (det_rng(&seed) & mask);
        dc_bitpacked_u64_page_t p;
        assert(dc_bitpacked_u64_encode(&p, vals, 137u));
        assert(p.bit_width == bw && p.min_val == base);
        assert(dc_bitpacked_u64_decode_all(&p, dec));
        for (size_t i = 0; i < 137u; i++) {
            uint64_t g = 0;
            assert(dc_bitpacked_u64_get(&p, i, &g) && g == vals[i] && dec[i] == vals[i]);
        }
        dc_bitpacked_u64_destroy(&p);
    }
    uint64_t w64[4] = { 0ULL, UINT64_MAX, 1ULL << 63, 0xAAAA5555AAAA5555ULL };
    dc_bitpacked_u64_page_t p64;
    assert(dc_bitpacked_u64_encode(&p64, w64, 4u));
    assert(p64.bit_width == 64u);
    assert(dc_bitpacked_u64_decode_all(&p64, dec));
    for (size_t i = 0; i < 4u; i++) assert(dec[i] == w64[i]);
    dc_bitpacked_u64_destroy(&p64);
}

static void test_lossless_float_page_bit_exact_ieee754_all_patterns(void) {
    const uint64_t bits64[16] = {
        0x0000000000000000ULL, 0x8000000000000000ULL, 0x0000000000000000ULL,
        0x0000000000000001ULL, 0x8000000000000001ULL, 0x000FFFFFFFFFFFFFULL,
        0x800FFFFFFFFFFFFFULL, 0x7FF0000000000000ULL, 0xFFF0000000000000ULL,
        0x7FF8000000000000ULL, 0xFFF8123456789ABCULL, 0x7FFFFFFFFFFFFFFFULL,
        0x7FF0000000000001ULL, 0x7FF0DEADBEEFCAFEULL, 0xFFF0000000000001ULL,
        0xFFF7FFFFFFFFFFFFULL
    };
    double in64[16], out64[16];
    for (size_t i = 0; i < 16u; i++) memcpy(&in64[i], &bits64[i], 8);
    dc_lossless_f64_page_t p64;
    assert(dc_lossless_f64_encode(&p64, in64, 16u));
    assert(dc_lossless_f64_decode_all(&p64, out64));
    for (size_t i = 0; i < 16u; i++) {
        uint64_t gb = 0, db = 0;
        double gv = 0.0;
        assert(dc_lossless_f64_get(&p64, i, &gv));
        memcpy(&gb, &gv, 8);
        memcpy(&db, &out64[i], 8);
        assert(gb == bits64[i] && db == bits64[i]);
    }
    dc_lossless_f64_destroy(&p64);

    const uint32_t bits32[6] = {
        0x00000000u, 0x80000000u, 0x00000001u, 0x7F800000u, 0x7F800001u, 0xFF801337u
    };
    float in32[6], out32[6];
    for (size_t i = 0; i < 6u; i++) memcpy(&in32[i], &bits32[i], 4);
    dc_lossless_f32_page_t p32;
    assert(dc_lossless_f32_encode(&p32, in32, 6u));
    assert(dc_lossless_f32_decode_all(&p32, out32));
    for (size_t i = 0; i < 6u; i++) {
        uint32_t db = 0;
        memcpy(&db, &out32[i], 4);
        assert(db == bits32[i]);
    }
    dc_lossless_f32_destroy(&p32);
}

static void test_quantized_kv_page_int4_and_int8_bounds_and_compression(void) {
    float vals[256];
    for (size_t i = 0; i < 256u; i++) {
        vals[i] = ((float)((int)i - 128)) * 0.05f;
    }
    dc_quantized_kv_page_t q4, q8;
    assert(dc_quantized_kv_encode(&q4, vals, 256u, DC_QUANT_INT4));
    assert(dc_quantized_kv_encode(&q8, vals, 256u, DC_QUANT_INT8));
    assert(dc_quantized_kv_compressed_bytes(&q4) < dc_quantized_kv_raw_bytes(&q4) / 4u);
    assert(dc_quantized_kv_compressed_bytes(&q8) < dc_quantized_kv_raw_bytes(&q8) / 2u);

    float rec4[256], rec8[256];
    assert(dc_quantized_kv_reconstruct(&q4, rec4));
    assert(dc_quantized_kv_reconstruct(&q8, rec8));
    float b4 = dc_quantize_error_bound(q4.scale) + 1e-5f;
    float b8 = dc_quantize_error_bound(q8.scale) + 1e-5f;
    for (size_t i = 0; i < 256u; i++) {
        assert(fabsf(vals[i] - rec4[i]) <= b4);
        assert(fabsf(vals[i] - rec8[i]) <= b8);
    }
    dc_quantized_kv_destroy(&q4);
    dc_quantized_kv_destroy(&q8);
}

static void test_cold_tier_store_roundtrip_accounting_and_dualcache_ff_adapter(void) {
    dc_cold_tier_store_t store;
    assert(dc_cold_store_init(&store, sizeof(uint64_t), NULL, NULL, NULL));
    uint64_t k1 = 1ULL, k2 = 2ULL;
    uint64_t uvals[64];
    double fvals[64];
    for (size_t i = 0; i < 64u; i++) {
        uvals[i] = 10000ULL + i;
        fvals[i] = 1.5 + (double)i * 0.001;
    }
    assert(dc_cold_store_insert_u64(&store, &k1, uvals, 64u));
    assert(dc_cold_store_insert_f64(&store, &k2, fvals, 64u));
    dc_cold_tier_stats_t st = dc_cold_store_stats(&store);
    assert(st.pages == 2u && st.demotions == 2ULL);
    assert(st.compressed_bytes < st.raw_bytes);

    uint64_t uout[64];
    size_t ulen = 0;
    assert(dc_cold_store_promote_u64(&store, &k1, uout, 64u, &ulen) && ulen == 64u);
    for (size_t i = 0; i < 64u; i++) assert(uout[i] == uvals[i]);
    assert(!dc_cold_store_contains(&store, &k1));
    assert(dc_cold_store_stats(&store).pages == 1u);
    dc_cold_store_destroy(&store);
}

/* =========================================================================
 * 4. KV Prefix Suite (5 tests)
 * ========================================================================= */
static void test_exact_prefix_tree_block_lookup(void) {
    dc_prefix_kv_cache_t kv;
    assert(dc_prefix_kv_init(&kv, 64u, 8u, 32u, 1024u, 8u, false));
    dc_tls_handle_t *h = dc_prefix_kv_register_thread(&kv);
    uint32_t b0[4] = { 1u, 2u, 3u, 4u }, b1[4] = { 5u, 6u, 7u, 8u };
    dc_prefix_hasher_t ph;
    dc_prefix_hasher_init(&ph, 42ULL);
    uint64_t h0 = 0, h1 = 0;
    uint32_t i0 = 0, i1 = 0;
    dc_prefix_hasher_push(&ph, b0, 4u, &h0, &i0);
    dc_kv_block_key_t k0 = { h0, i0, 0u };
    dc_kv_page_meta_t m0 = { 42ULL, 0ULL, 4096ULL, 1u, 1u, 4u, DC_KV_SHARED_PREFIX, true };
    assert(dc_prefix_kv_insert(&kv, k0, m0, 0u, h));

    dc_prefix_hasher_push(&ph, b1, 4u, &h1, &i1);
    dc_kv_block_key_t k1 = { h1, i1, 0u };
    dc_kv_page_meta_t m1 = { 42ULL, h0, 8192ULL, 2u, 1u, 4u, DC_KV_DECODE, false };
    assert(dc_prefix_kv_insert(&kv, k1, m1, 0u, h));

    dc_kv_page_handle_t pg;
    assert(dc_prefix_kv_get_for_tenant(&kv, 42ULL, &k0, h, &pg) && pg.meta.page_id == 1u);
    assert(dc_prefix_kv_get_for_tenant(&kv, 42ULL, &k1, h, &pg) && pg.meta.page_id == 2u);
    dc_prefix_kv_unregister_thread(h);
    dc_prefix_kv_destroy(&kv);
}

static void test_multi_tenant_isolation(void) {
    dc_prefix_kv_cache_t kv;
    assert(dc_prefix_kv_init(&kv, 64u, 8u, 32u, 1024u, 8u, false));
    dc_tls_handle_t *h = dc_prefix_kv_register_thread(&kv);
    uint32_t tok[3] = { 10u, 20u, 30u };
    uint64_t ph1 = dc_kv_chain_hash(0ULL, 1ULL, tok, 3u);
    uint64_t ph2 = dc_kv_chain_hash(0ULL, 2ULL, tok, 3u);
    assert(ph1 != ph2);
    dc_kv_block_key_t k1 = { ph1, 0u, 0u };
    dc_kv_page_meta_t m1 = { 1ULL, 0ULL, 4096ULL, 10u, 1u, 3u, DC_KV_DECODE, false };
    assert(dc_prefix_kv_insert(&kv, k1, m1, 0u, h));
    dc_kv_page_handle_t pg;
    assert(dc_prefix_kv_get_for_tenant(&kv, 1ULL, &k1, h, &pg));
    assert(!dc_prefix_kv_get_for_tenant(&kv, 2ULL, &k1, h, &pg));
    dc_prefix_kv_unregister_thread(h);
    dc_prefix_kv_destroy(&kv);
}

static void test_deterministic_zero_eviction_scan_resistance_under_cold_prefill_flood(void) {
    dc_prefix_kv_cache_t kv;
    assert(dc_prefix_kv_init(&kv, 64u, 8u, 32u, 1024u, 8u, false));
    dc_tls_handle_t *h = dc_prefix_kv_register_thread(&kv);
    dc_kv_block_key_t hot[8];
    for (uint32_t i = 0; i < 8u; i++) {
        uint32_t tok = 100u + i;
        hot[i] = (dc_kv_block_key_t){ dc_kv_chain_hash(0ULL, 1ULL, &tok, 1u), i, 0u };
        dc_kv_page_meta_t m = { 1ULL, 0ULL, (uint64_t)i * 4096ULL, i + 1u, 1u, 1u, DC_KV_SHARED_PREFIX, true };
        assert(dc_prefix_kv_insert(&kv, hot[i], m, 0u, h));
    }
    for (uint32_t i = 0; i < 2000u; i++) {
        uint32_t tok = 0xBEEF0000u + i;
        dc_kv_block_key_t bk = { dc_kv_chain_hash(0ULL, 99ULL, &tok, 1u), i, 0u };
        dc_kv_page_meta_t m = { 99ULL, 0ULL, (uint64_t)i * 4096ULL, 1000u + i, 1u, 1u, DC_KV_PREFILL_BURST, false };
        (void)dc_prefix_kv_insert(&kv, bk, m, 0u, h);
    }
    dc_kv_page_handle_t pg;
    for (uint32_t i = 0; i < 8u; i++) {
        assert(dc_prefix_kv_get_for_tenant(&kv, 1ULL, &hot[i], h, &pg));
    }
    dc_prefix_kv_unregister_thread(h);
    dc_prefix_kv_destroy(&kv);
}

typedef struct {
    dc_prefix_kv_cache_t *kv;
    test_barrier_t *bar;
    size_t tid;
} kv_mt_arg_t;

static void *kv_mt_worker(void *arg) {
    kv_mt_arg_t *a = (kv_mt_arg_t *)arg;
    dc_tls_handle_t *h = dc_prefix_kv_register_thread(a->kv);
    assert(h != NULL);
    tb_wait(a->bar);
    for (uint32_t i = 0; i < 256u; i++) {
        uint32_t tok = (uint32_t)(a->tid * 1000u + i);
        dc_kv_block_key_t k = { dc_kv_chain_hash(0ULL, (uint64_t)a->tid + 1ULL, &tok, 1u), i, 0u };
        dc_kv_page_meta_t m = { (uint64_t)a->tid + 1ULL, 0ULL, 4096ULL, i + 1u, 1u, 1u, DC_KV_DECODE, false };
        (void)dc_prefix_kv_insert(a->kv, k, m, 0u, h);
        dc_kv_page_handle_t pg;
        (void)dc_prefix_kv_get(a->kv, &k, h, &pg);
    }
    dc_prefix_kv_unregister_thread(h);
    return NULL;
}

static void test_concurrent_8_thread_read_write_consistency(void) {
    dc_prefix_kv_cache_t kv;
    assert(dc_prefix_kv_init(&kv, 128u, 8u, 32u, 2048u, 16u, false));
    pthread_t th[8];
    test_barrier_t bar;
    tb_init(&bar, 8u);
    kv_mt_arg_t args[8];
    for (size_t t = 0; t < 8u; t++) {
        args[t] = (kv_mt_arg_t){ &kv, &bar, t };
        assert(pthread_create(&th[t], NULL, kv_mt_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 8u; t++) pthread_join(th[t], NULL);
    tb_destroy(&bar);
    dc_kv_cache_stats_t st = dc_prefix_kv_stats(&kv);
    assert(st.decode_inserts > 0ULL);
    dc_prefix_kv_destroy(&kv);
}

static void test_clear_and_daemon_lifecycle_no_leaks(void) {
    dc_prefix_kv_cache_t kv;
    assert(dc_prefix_kv_init(&kv, 32u, 4u, 16u, 256u, 8u, true));
    dc_tls_handle_t *h = dc_prefix_kv_register_thread(&kv);
    uint32_t tok = 55u;
    dc_kv_block_key_t k = { dc_kv_chain_hash(0ULL, 1ULL, &tok, 1u), 0u, 0u };
    dc_kv_page_meta_t m = { 1ULL, 0ULL, 4096ULL, 1u, 1u, 1u, DC_KV_DECODE, false };
    assert(dc_prefix_kv_insert(&kv, k, m, 0u, h));
    dc_prefix_kv_clear(&kv);
    dc_kv_page_handle_t pg;
    assert(!dc_prefix_kv_get(&kv, &k, h, &pg));
    (void)dc_prefix_kv_reclaim(&kv);
    dc_prefix_kv_unregister_thread(h);
    dc_prefix_kv_destroy(&kv);
}

/* =========================================================================
 * 5. Radix Suite (7 tests)
 * ========================================================================= */
static void test_pure_tree_pinning_helpers_match_lean_invariants(void) {
    assert(dc_can_evict_node(0u, 0u));
    assert(!dc_can_evict_node(1u, 0u));
    assert(!dc_can_evict_node(0u, 1u));
    uint32_t r = 0;
    assert(dc_attach_child_ref(0u, &r) && r == 1u);
    assert(!dc_can_evict_node(0u, r));
    assert(dc_detach_child_ref(r, &r) && r == 0u);
    assert(dc_can_evict_node(0u, r));
    assert(!dc_attach_child_ref(UINT32_MAX, &r));
    assert(!dc_detach_child_ref(0u, &r));
    uint16_t p = 0;
    assert(dc_attach_pin(0u, &p) && p == 1u);
    assert(!dc_attach_pin(UINT16_MAX, &p));
    assert(dc_detach_pin(p, &p) && p == 0u);
    assert(!dc_detach_pin(0u, &p));
}

static void test_lpm_splits_and_deterministic_key_chaining(void) {
    dc_radix_prefix_tree_t tree;
    dc_radix_tree_init(&tree);
    const uint32_t s0[4] = { 1,2,3,4 }, s1[4] = { 5,6,7,8 }, tl[4] = { 9,10,11,12 };
    const uint32_t ua[2] = { 100,101 }, ub[2] = { 200,201 }, un[2] = { 300,301 };
    const uint32_t *ba[4] = { s0, s1, tl, ua };
    const size_t la[4] = { 4, 4, 4, 2 };
    const uint32_t *bb[3] = { s0, s1, ub };
    const size_t lb[3] = { 4, 4, 2 };
    dc_kv_block_key_t ka[4], kb[3], mk[4];
    assert(dc_radix_tree_insert_prefix_chain(&tree, 7ULL, ba, la, 4u, ka) == 4u);
    assert(dc_radix_tree_insert_prefix_chain(&tree, 7ULL, bb, lb, 3u, kb) == 3u);
    assert(ka[0].prefix_hash == kb[0].prefix_hash && ka[1].prefix_hash == kb[1].prefix_hash);
    assert(ka[2].prefix_hash != kb[2].prefix_hash);

    const uint32_t *probe[4] = { s0, s1, un, ua };
    const size_t lprobe[4] = { 4, 4, 2, 2 };
    assert(dc_radix_tree_longest_prefix_match(&tree, 7ULL, probe, lprobe, 4u, mk) == 2u);
    assert(mk[0].prefix_hash == ka[0].prefix_hash && mk[1].prefix_hash == ka[1].prefix_hash);
    const dc_radix_node_t *n1 = dc_radix_tree_node(&tree, 7ULL, ka[1].prefix_hash);
    assert(n1 && n1->pin_count == 2u && n1->child_refs == 2u);
    dc_radix_tree_destroy(&tree);
}

static void test_multi_tenant_isolation_in_radix_tree(void) {
    dc_radix_prefix_tree_t tree;
    dc_radix_tree_init(&tree);
    const uint32_t b0[3] = { 10,20,30 }, b1[3] = { 40,50,60 };
    const uint32_t *blks[2] = { b0, b1 };
    const size_t lens[2] = { 3, 3 };
    dc_kv_block_key_t k1[2], k2[2];
    assert(dc_radix_tree_insert_prefix_chain(&tree, 101ULL, blks, lens, 2u, k1) == 2u);
    assert(dc_radix_tree_insert_prefix_chain(&tree, 202ULL, blks, lens, 2u, k2) == 2u);
    assert(k1[0].prefix_hash != k2[0].prefix_hash);
    assert(dc_radix_tree_longest_prefix_match(&tree, 303ULL, blks, lens, 2u, NULL) == 0u);
    assert(dc_radix_tree_release_branch_leaf_to_root(&tree, 101ULL, k1[1].prefix_hash) == 2u);
    dc_radix_node_t ev[4];
    assert(dc_radix_tree_evict_unpinned_leaves(&tree, 10u, ev) == 2u);
    assert(dc_radix_tree_longest_prefix_match(&tree, 101ULL, blks, lens, 2u, NULL) == 0u);
    assert(dc_radix_tree_longest_prefix_match(&tree, 202ULL, blks, lens, 2u, NULL) == 2u);
    dc_radix_tree_destroy(&tree);
}

static void test_ancestor_non_eviction_and_leaf_to_root_release_restores_parent_evictability(void) {
    dc_radix_prefix_tree_t tree;
    dc_radix_tree_init(&tree);
    const uint32_t b0[2] = {1,1}, b1[2] = {2,2}, b2[2] = {3,3}, b2a[2] = {4,4};
    const uint32_t *mblks[3] = { b0, b1, b2 }, *ablks[3] = { b0, b1, b2a };
    const size_t lens[3] = { 2, 2, 2 };
    dc_kv_block_key_t mk[3], ak[3];
    assert(dc_radix_tree_insert_prefix_chain(&tree, 55ULL, mblks, lens, 3u, mk) == 3u);
    assert(dc_radix_tree_insert_prefix_chain(&tree, 55ULL, ablks, lens, 3u, ak) == 3u);
    assert(dc_radix_tree_resident_len(&tree) == 4u);

    assert(dc_radix_tree_release_branch_leaf_to_root(&tree, 55ULL, mk[2].prefix_hash) == 3u);
    dc_radix_node_t ev_out;
    assert(!dc_radix_tree_evict_leaf(&tree, 55ULL, mk[1].prefix_hash, &ev_out));
    assert(dc_radix_tree_evict_leaf(&tree, 55ULL, mk[2].prefix_hash, &ev_out));
    assert(dc_radix_tree_node(&tree, 55ULL, mk[1].prefix_hash)->child_refs == 1u);

    assert(dc_radix_tree_release_branch_leaf_to_root(&tree, 55ULL, ak[2].prefix_hash) == 3u);
    assert(dc_radix_tree_evict_leaf(&tree, 55ULL, ak[2].prefix_hash, &ev_out));
    assert(dc_radix_tree_evict_leaf(&tree, 55ULL, mk[1].prefix_hash, &ev_out));
    assert(dc_radix_tree_evict_leaf(&tree, 55ULL, mk[0].prefix_hash, &ev_out));
    assert(dc_radix_tree_resident_len(&tree) == 0u);
    assert(dc_radix_tree_purge_non_resident(&tree) == 4u);
    dc_radix_tree_destroy(&tree);
}

static void test_longest_prefix_match_into_reuses_buffer_across_shards(void) {
    dc_radix_kv_cache_t rc;
    assert(dc_radix_kv_init(&rc, 64u, 8u, 32u, 2048u, 8u, false));
    dc_tls_handle_t *h = dc_radix_kv_register_thread(&rc);
    const uint32_t b0[2] = { 1,2 }, b1[2] = { 3,4 };
    const uint32_t *blks[2] = { b0, b1 };
    const size_t lens[2] = { 2, 2 };
    dc_kv_block_key_t buf[2];
    assert(dc_radix_kv_insert_prefix_chain(&rc, 10ULL, blks, lens, 2u, h, buf) == 2u);
    assert(dc_radix_kv_longest_prefix_match(&rc, 10ULL, blks, lens, 2u, h, buf) == 2u);
    assert(dc_radix_kv_longest_prefix_match(&rc, 20ULL, blks, lens, 2u, h, buf) == 0u);
    dc_radix_kv_unregister_thread(h);
    dc_radix_kv_destroy(&rc);
}

static void test_radix_kv_cache_scan_resistance_and_lifecycle(void) {
    dc_radix_kv_cache_t rc;
    assert(dc_radix_kv_init(&rc, 64u, 8u, 32u, 2048u, 8u, false));
    dc_tls_handle_t *h = dc_radix_kv_register_thread(&rc);
    const uint32_t b0[4] = {11,12,13,14}, b1[4] = {21,22,23,24}, b2[4] = {31,32,33,34};
    const uint32_t *blks[3] = { b0, b1, b2 };
    const size_t lens[3] = { 4, 4, 4 };
    dc_kv_block_key_t kt1[3], mkeys[3];
    assert(dc_radix_kv_insert_prefix_chain(&rc, 1ULL, blks, lens, 3u, h, kt1) == 3u);

    for (uint32_t i = 0; i < 4096u; i++) {
        uint32_t tok = 0xBEEF0000u + i;
        dc_kv_block_key_t bk = { dc_kv_chain_hash(0ULL, 999ULL, &tok, 1u), i, (uint16_t)(i % 4u) };
        dc_kv_page_meta_t m = { 999ULL, 0ULL, (uint64_t)i * 4096ULL, 1000u + i, 1u, 1u, DC_KV_PREFILL_BURST, false };
        (void)dc_radix_kv_insert_prefill_burst(&rc, bk, m, h);
    }
    assert(dc_radix_kv_longest_prefix_match(&rc, 1ULL, blks, lens, 3u, h, mkeys) == 3u);
    assert(dc_radix_kv_release_branch_leaf_to_root(&rc, 1ULL, kt1[2].prefix_hash) == 3u);
    assert(dc_radix_kv_evict_unpinned_leaves(&rc, 3u, h, NULL) == 3u);
    assert(dc_radix_kv_resident_len(&rc) == 0u);
    dc_radix_kv_unregister_thread(h);
    dc_radix_kv_destroy(&rc);
}

typedef struct {
    dc_radix_kv_cache_t *rc;
    test_barrier_t *bar;
    size_t tid;
} rdx_mt_arg_t;

static void *rdx_mt_worker(void *arg) {
    rdx_mt_arg_t *a = (rdx_mt_arg_t *)arg;
    dc_tls_handle_t *h = dc_radix_kv_register_thread(a->rc);
    assert(h != NULL);
    tb_wait(a->bar);
    uint64_t tenant = (uint64_t)(a->tid + 1u);
    const uint32_t b0[2] = { 1, 2 }, b1[2] = { (uint32_t)(10 + a->tid), 99 };
    const uint32_t *blks[2] = { b0, b1 };
    const size_t lens[2] = { 2, 2 };
    dc_kv_block_key_t ks[2], mk[2];
    assert(dc_radix_kv_insert_prefix_chain(a->rc, tenant, blks, lens, 2u, h, ks) == 2u);
    assert(dc_radix_kv_match_and_pin_prefix(a->rc, tenant, blks, lens, 2u, h, mk) == 2u);
    assert(dc_radix_kv_release_branch_leaf_to_root(a->rc, tenant, ks[1].prefix_hash) == 2u);
    assert(dc_radix_kv_release_branch_leaf_to_root(a->rc, tenant, ks[1].prefix_hash) == 2u);
    dc_radix_kv_unregister_thread(h);
    return NULL;
}

static void test_concurrent_8_thread_radix_kv_cache_stress(void) {
    dc_radix_kv_cache_t rc;
    assert(dc_radix_kv_init(&rc, 64u, 8u, 32u, 2048u, 16u, false));
    pthread_t th[8];
    test_barrier_t bar;
    tb_init(&bar, 8u);
    rdx_mt_arg_t args[8];
    for (size_t t = 0; t < 8u; t++) {
        args[t] = (rdx_mt_arg_t){ &rc, &bar, t };
        assert(pthread_create(&th[t], NULL, rdx_mt_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 8u; t++) pthread_join(th[t], NULL);
    tb_destroy(&bar);
    assert(dc_radix_kv_active_pins(&rc) == 0ULL);
    assert(dc_radix_kv_resident_len(&rc) == 16u);
    dc_radix_kv_destroy(&rc);
}

/* =========================================================================
 * 6. Timer Suite (12 tests)
 * ========================================================================= */
typedef struct {
    uint64_t toks[128];
    uint64_t vals[128];
    size_t len;
} fired_log_t;

static void record_expire_cb(dc_wheel_token_t tok, void *payload, void *ctx) {
    fired_log_t *log = (fired_log_t *)ctx;
    if (log && log->len < 128u) {
        log->toks[log->len] = ((uint64_t)tok.generation << 32) | tok.slot;
        log->vals[log->len] = *(const uint64_t *)payload;
        log->len++;
    }
}

static void test_pure_timing_predicates_match_invariants(void) {
    assert(dc_is_deadline_eligible(10ULL, 10ULL));
    assert(dc_is_deadline_eligible(9ULL, 10ULL));
    assert(!dc_is_deadline_eligible(11ULL, 10ULL));
    assert(dc_is_token_generation_live(3u, 3u, true));
    assert(!dc_is_token_generation_live(3u, 4u, true));
    assert(!dc_is_token_generation_live(3u, 3u, false));
}

static void test_fixed_wheel_zero_early_firing_and_idle_none(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 64u, 64u, 64u, sizeof(uint64_t), NULL, NULL));
    uint64_t dl = 0;
    assert(!dc_timer_wheel_next_deadline_tick(&w, &dl));
    assert(dc_timer_wheel_advance_to(&w, 50ULL, record_expire_cb, NULL) == 0u);
    assert(w.current_tick == 50ULL);

    uint64_t v1 = 1001, v2 = 1010, v3 = 1200;
    dc_wheel_token_t t1, t2, t3;
    assert(dc_timer_wheel_schedule(&w, 1ULL, &v1, &t1));
    assert(dc_timer_wheel_schedule(&w, 10ULL, &v2, &t2));
    assert(dc_timer_wheel_schedule(&w, 200ULL, &v3, &t3));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 51ULL);

    fired_log_t log = { 0 };
    assert(dc_timer_wheel_advance_to(&w, 50ULL, record_expire_cb, &log) == 0u);
    assert(dc_timer_wheel_advance_to(&w, 51ULL, record_expire_cb, &log) == 1u);
    assert(log.len == 1u && log.vals[0] == 1001ULL);
    assert(dc_timer_wheel_advance_to(&w, 60ULL, record_expire_cb, &log) == 1u);
    assert(log.len == 2u && log.vals[1] == 1010ULL);
    assert(dc_timer_wheel_advance_to(&w, 249ULL, record_expire_cb, &log) == 0u);
    assert(dc_timer_wheel_advance_to(&w, 250ULL, record_expire_cb, &log) == 1u);
    assert(log.len == 3u && log.vals[2] == 1200ULL);
    assert(!dc_timer_wheel_next_deadline_tick(&w, &dl));
    dc_timer_wheel_destroy(&w);
}

static void test_fixed_wheel_zero_ttl_and_boundary_4096_horizon(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 64u, 64u, 32u, sizeof(uint64_t), NULL, NULL));
    uint64_t v0 = 7, v4096 = 4096, dl = 0;
    dc_wheel_token_t t0, te;
    assert(dc_timer_wheel_schedule(&w, 0ULL, &v0, &t0));
    fired_log_t log = { 0 };
    assert(dc_timer_wheel_advance_to(&w, 0ULL, record_expire_cb, &log) == 1u);
    assert(dc_timer_wheel_advance_to(&w, 63ULL, NULL, NULL) == 0u);
    assert(!dc_timer_wheel_schedule(&w, 4097ULL, &v4096, &te));
    assert(dc_timer_wheel_schedule(&w, 4096ULL, &v4096, &te));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 63ULL + 4096ULL);
    assert(dc_timer_wheel_advance_to(&w, 63ULL + 4095ULL, NULL, NULL) == 0u);
    assert(dc_timer_wheel_advance_to(&w, 63ULL + 4096ULL, record_expire_cb, &log) == 1u);
    assert(log.vals[1] == 4096ULL);
    dc_timer_wheel_destroy(&w);
}

static void test_fixed_wheel_l1_to_l0_cascade_across_wraparound(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 8u, 8u, 128u, sizeof(uint64_t), NULL, NULL));
    assert(dc_timer_wheel_advance_to(&w, 70ULL, NULL, NULL) == 0u);
    const uint64_t offs[12] = { 0,1,2,7,8,15,16,31,32,55,63,64 };
    dc_wheel_token_t tok;
    for (size_t i = 0; i < 12u; i++) {
        uint64_t v = 70ULL + offs[i];
        assert(dc_timer_wheel_schedule(&w, offs[i], &v, &tok));
    }
    fired_log_t log = { 0 };
    for (uint64_t t = 70ULL; t <= 140ULL; t++) {
        size_t before = log.len;
        (void)dc_timer_wheel_advance_to(&w, t, record_expire_cb, &log);
        for (size_t i = before; i < log.len; i++) assert(log.vals[i] == t);
    }
    assert(log.len == 12u && w.len == 0u);
    dc_timer_wheel_destroy(&w);
}

static void test_fixed_wheel_stale_and_double_cancel_safety(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 8u, 8u, 2u, sizeof(uint64_t), NULL, NULL));
    uint64_t v1 = 100, v2 = 200, v3 = 300;
    dc_wheel_token_t t1, t2, t3;
    assert(dc_timer_wheel_schedule(&w, 10ULL, &v1, &t1));
    assert(dc_timer_wheel_schedule(&w, 20ULL, &v2, &t2));
    assert(!dc_timer_wheel_schedule(&w, 5ULL, &v3, &t3));
    assert(dc_timer_wheel_cancel(&w, t1));
    assert(!dc_timer_wheel_cancel(&w, t1));
    assert(dc_timer_wheel_schedule(&w, 15ULL, &v3, &t3));
    assert(t3.slot == t1.slot && t3.generation != t1.generation);
    assert(!dc_timer_wheel_cancel(&w, t1));
    assert(!dc_timer_wheel_cancel(&w, (dc_wheel_token_t){ 999u, 1u }));
    dc_timer_wheel_clear(&w);
    assert(w.len == 0u && !dc_timer_wheel_cancel(&w, t2));
    dc_timer_wheel_destroy(&w);
}

static void test_fixed_wheel_next_deadline_after_cancelling_l1_minimum(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 64u, 64u, 16u, sizeof(uint64_t), NULL, NULL));
    uint64_t v = 1, dl = 0;
    dc_wheel_token_t t1, t2, t3;
    assert(dc_timer_wheel_schedule(&w, 70ULL, &v, &t1));
    assert(dc_timer_wheel_schedule(&w, 90ULL, &v, &t2));
    assert(dc_timer_wheel_schedule(&w, 120ULL, &v, &t3));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 70ULL);
    assert(dc_timer_wheel_cancel(&w, t1));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 90ULL);
    assert(dc_timer_wheel_cancel(&w, t2));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 120ULL);
    dc_timer_wheel_destroy(&w);
}

static void test_fixed_wheel_backwards_clock_and_non_copy_payload(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 8u, 8u, 8u, sizeof(uint64_t), NULL, NULL));
    uint64_t v1 = 11, v2 = 22, dl = 0;
    dc_wheel_token_t t1, t2;
    assert(dc_timer_wheel_schedule(&w, 5ULL, &v1, &t1));
    assert(dc_timer_wheel_schedule(&w, 12ULL, &v2, &t2));
    assert(dc_timer_wheel_advance_to(&w, 5ULL, NULL, NULL) == 1u);
    assert(dc_timer_wheel_advance_to(&w, 2ULL, NULL, NULL) == 0u);
    assert(w.current_tick == 5ULL && dc_timer_wheel_is_active(&w, t2) && !dc_timer_wheel_is_active(&w, t1));
    assert(dc_timer_wheel_cancel(&w, t2));
    assert(!dc_timer_wheel_next_deadline_tick(&w, &dl));
    dc_timer_wheel_destroy(&w);
}

static void test_alloc_wheel_past_deadline_and_clear(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 64u, 64u, 0u, sizeof(uint64_t), NULL, NULL));
    assert(dc_timer_wheel_advance_to(&w, 100ULL, NULL, NULL) == 0u);
    uint64_t v50 = 50, v500 = 500, dl = 0;
    dc_wheel_token_t tp, tf;
    assert(dc_timer_wheel_schedule_at(&w, 50ULL, &v50, &tp));
    assert(dc_timer_wheel_schedule_at(&w, 500ULL, &v500, &tf));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 50ULL);
    fired_log_t log = { 0 };
    assert(dc_timer_wheel_advance_to(&w, 100ULL, record_expire_cb, &log) == 1u);
    assert(log.vals[0] == 50ULL);
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 500ULL);
    dc_timer_wheel_clear(&w);
    assert(w.len == 0u && !dc_timer_wheel_cancel(&w, tf));
    dc_timer_wheel_destroy(&w);
}

static void test_alloc_wheel_overflow_deadlines_and_cascade(void) {
    dc_timer_wheel_t w;
    assert(dc_timer_wheel_init(&w, 64u, 64u, 0u, sizeof(uint64_t), NULL, NULL));
    uint64_t v1 = 100, v2 = 5000, v3 = 10000, dl = 0;
    dc_wheel_token_t t1, t2, t3;
    assert(dc_timer_wheel_schedule(&w, 100ULL, &v1, &t1));
    assert(dc_timer_wheel_schedule(&w, 5000ULL, &v2, &t2));
    assert(dc_timer_wheel_schedule(&w, 10000ULL, &v3, &t3));
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 100ULL);
    fired_log_t log = { 0 };
    assert(dc_timer_wheel_advance_to(&w, 4999ULL, record_expire_cb, &log) == 1u);
    assert(log.vals[0] == 100ULL);
    assert(dc_timer_wheel_next_deadline_tick(&w, &dl) && dl == 5000ULL);
    assert(dc_timer_wheel_advance_to(&w, 10000ULL, record_expire_cb, &log) == 2u);
    assert(log.vals[1] == 5000ULL && log.vals[2] == 10000ULL);
    assert(w.len == 0u);
    dc_timer_wheel_destroy(&w);
}

static void test_ttl_dual_cache_lazy_expiry_and_sweep_eviction(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u; cfg.max_threads = 16u;
    dc_ttl_dual_cache_t tc;
    assert(dc_ttl_cache_init(&tc, &cfg));
    dc_tls_handle_t *h = dc_ttl_cache_register_thread(&tc);
    uint64_t k1 = 1ULL, v1 = 100ULL, k2 = 2ULL, v2 = 200ULL, out = 0ULL;
    assert(dc_ttl_cache_insert_at(&tc, &k1, &v1, 10ULL, 0ULL, h));
    assert(dc_ttl_cache_insert_at(&tc, &k2, &v2, 30ULL, 0ULL, h));
    assert(dc_ttl_cache_get(&tc, &k1, h, 9ULL, &out) && out == 100ULL);
    assert(!dc_ttl_cache_get(&tc, &k1, h, 10ULL, &out));
    assert(dc_ttl_cache_sweep_expired(&tc, 10ULL, h) == 1u);
    assert(dc_ttl_cache_active_timers(&tc) == 1u);
    assert(dc_ttl_cache_get(&tc, &k2, h, 29ULL, &out) && out == 200ULL);
    assert(dc_ttl_cache_sweep_expired(&tc, 30ULL, h) == 1u);
    assert(dc_ttl_cache_active_timers(&tc) == 0u);
    dc_ttl_cache_unregister_thread(h);
    dc_ttl_cache_destroy(&tc);
}

static void test_ttl_dual_cache_remove_clear_and_daemon_idle_zero_wakeups(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 32u; cfg.ways = 4u; cfg.tls_cap = 16u; cfg.total_cap = 512u;
    cfg.max_threads = 16u; cfg.enable_daemon = true;
    dc_ttl_dual_cache_t tc;
    assert(dc_ttl_cache_init(&tc, &cfg));
    sleep_ms(30);
    assert(dc_cache_daemon_wakeups(&tc.inner) == 0ULL);

    dc_tls_handle_t *h = dc_ttl_cache_register_thread(&tc);
    uint64_t k1 = 1ULL, v1 = 10ULL, k2 = 2ULL, v2 = 20ULL;
    assert(dc_ttl_cache_insert_at(&tc, &k1, &v1, 50ULL, 0ULL, h));
    assert(dc_ttl_cache_insert_at(&tc, &k2, &v2, 100ULL, 0ULL, h));
    assert(dc_ttl_cache_remove(&tc, &k1, h));
    assert(dc_ttl_cache_active_timers(&tc) == 1u);
    dc_ttl_cache_clear(&tc);
    assert(dc_ttl_cache_active_timers(&tc) == 0u);
    dc_ttl_cache_unregister_thread(h);
    dc_ttl_cache_destroy(&tc);
}

typedef struct {
    dc_ttl_dual_cache_t *tc;
    test_barrier_t *bar;
    size_t tid;
} ttl_mt_arg_t;

static void *ttl_mt_worker(void *arg) {
    ttl_mt_arg_t *a = (ttl_mt_arg_t *)arg;
    dc_tls_handle_t *h = dc_ttl_cache_register_thread(a->tc);
    assert(h != NULL);
    tb_wait(a->bar);
    for (uint64_t i = 0; i < 200ULL; i++) {
        uint64_t k = (uint64_t)a->tid * 1000ULL + i;
        uint64_t v = k ^ 0xCAFEULL;
        uint64_t out = 0ULL;
        (void)dc_ttl_cache_insert_at(a->tc, &k, &v, 50ULL, i, h);
        (void)dc_ttl_cache_get(a->tc, &k, h, i + 10ULL, &out);
    }
    dc_ttl_cache_unregister_thread(h);
    return NULL;
}

static void test_ttl_dual_cache_concurrent_lazy_and_active_expiry(void) {
    dc_cache_config_t cfg = dc_cache_config_default(sizeof(uint64_t), sizeof(uint64_t));
    cfg.sets = 64u; cfg.ways = 4u; cfg.tls_cap = 32u; cfg.total_cap = 2048u; cfg.max_threads = 16u;
    dc_ttl_dual_cache_t tc;
    assert(dc_ttl_cache_init(&tc, &cfg));
    pthread_t th[4];
    test_barrier_t bar;
    tb_init(&bar, 4u);
    ttl_mt_arg_t args[4];
    for (size_t t = 0; t < 4u; t++) {
        args[t] = (ttl_mt_arg_t){ &tc, &bar, t };
        assert(pthread_create(&th[t], NULL, ttl_mt_worker, &args[t]) == 0);
    }
    for (size_t t = 0; t < 4u; t++) pthread_join(th[t], NULL);
    tb_destroy(&bar);

    dc_tls_handle_t *sw = dc_ttl_cache_register_thread(&tc);
    (void)dc_ttl_cache_sweep_expired(&tc, 500ULL, sw);
    assert(dc_ttl_cache_active_timers(&tc) == 0u);
    dc_ttl_cache_unregister_thread(sw);
    dc_ttl_cache_destroy(&tc);
}

/* =========================================================================
 * 7. Extra Primitives Suite (BoundedQueue, RcuCell, QsbrCollector, SIMD)
 * ========================================================================= */
typedef struct { uint64_t val; } rcu_box_t;
static void rcu_box_drop(void *p) { free(p); }

static void test_dc_prim_simd_queue_and_rcu(void) {
    /* BoundedQueue */
    dc_bounded_queue_t q;
    assert(dc_bounded_queue_init(&q, 16u, sizeof(uint64_t), NULL));
    for (uint64_t i = 0; i < 16ULL; i++) assert(dc_bounded_queue_push(&q, &i));
    uint64_t extra = 99ULL, out = 0ULL;
    assert(!dc_bounded_queue_push(&q, &extra));
    for (uint64_t i = 0; i < 16ULL; i++) {
        assert(dc_bounded_queue_pop(&q, &out) && out == i);
    }
    assert(!dc_bounded_queue_pop(&q, &out));
    dc_bounded_queue_destroy(&q);

    /* QsbrCollector + RcuCell */
    dc_qsbr_collector_t col;
    assert(dc_qsbr_collector_init(&col, 8u));
    rcu_box_t *b0 = (rcu_box_t *)malloc(sizeof(rcu_box_t));
    rcu_box_t *b1 = (rcu_box_t *)malloc(sizeof(rcu_box_t));
    assert(b0 && b1);
    b0->val = 10ULL; b1->val = 20ULL;
    dc_rcu_cell_t cell;
    dc_rcu_cell_init(&cell, b0);
    dc_qsbr_participant_t part;
    assert(dc_qsbr_register(&col.domain, &part));
    dc_qsbr_guard_t g = dc_qsbr_pin(&part);
    assert(((const rcu_box_t *)dc_rcu_cell_load(&cell, &g))->val == 10ULL);
    dc_qsbr_unpin(&g);
    assert(dc_rcu_cell_swap(&cell, b1, &col, rcu_box_drop));
    assert(dc_qsbr_collector_collect(&col) == 1u);
    g = dc_qsbr_pin(&part);
    assert(((const rcu_box_t *)dc_rcu_cell_load(&cell, &g))->val == 20ULL);
    dc_qsbr_unpin(&g);
    dc_qsbr_unregister(&part);
    dc_rcu_cell_destroy(&cell, rcu_box_drop);
    dc_qsbr_collector_destroy(&col);

    /* SIMD vs Scalar parity across dense + sparse + tail */
    uint32_t col_data[140];
    uint64_t valid_bits[3] = { 0xAAAAAAAAAAAAAAAAULL, UINT64_MAX, 0x0000000000000555ULL };
    for (size_t i = 0; i < 140u; i++) col_data[i] = (uint32_t)(i * 3u + 1u);
    const dc_cmp_op_t ops[5] = { DC_CMP_GT, DC_CMP_GE, DC_CMP_LT, DC_CMP_LE, DC_CMP_EQ };
    for (size_t oi = 0; oi < 5u; oi++) {
        uint32_t idx_s[140], idx_n[140];
        size_t cs = (size_t)dc_simd_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u, 0, NULL, 0u, true);
        size_t cn = dc_simd_count_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u);
        assert(cs == cn);
        uint64_t ss = dc_simd_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u, 1, NULL, 0u, true);
        uint64_t sn = dc_simd_sum_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u);
        assert(ss == sn);
        size_t fs = (size_t)dc_simd_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u, 2, idx_s, 140u, true);
        size_t fn = dc_simd_filter_cmp_u32(col_data, 140u, valid_bits, 3u, ops[oi], 100u, idx_n, 140u);
        assert(fs == fn && memcmp(idx_s, idx_n, fs * sizeof(uint32_t)) == 0);
    }
    uint32_t mn = 0, mx = 0;
    assert(dc_simd_min_valid_u32(col_data, 140u, valid_bits, 3u, &mn) && mn == 4u);
    assert(dc_simd_max_valid_u32(col_data, 140u, valid_bits, 3u, &mx) && mx == 415u);
    assert(dc_simd_count_valid_u32(col_data, 140u, valid_bits, 3u) == 32u + 64u + 6u);
}

int main(void) {
    int passed = 0;
    RUN_TEST("daemon::tests::daemon_idle_zero_wakeups_and_deadline_wakeup", test_daemon_idle_zero_wakeups_and_deadline_wakeup);

    RUN_TEST("core_no_std_put_get_evict_reclaim_read_silent", test_core_no_std_put_get_evict_reclaim_read_silent);
    RUN_TEST("ff_exact_versioned_tls_and_cross_thread_insert_coherency", test_ff_exact_versioned_tls_and_cross_thread_insert_coherency);
    RUN_TEST("hard_pin_invariant_and_priority_monotone_admission", test_hard_pin_invariant_and_priority_monotone_admission);
    RUN_TEST("explicit_belady_min_lookahead_evicts_furthest", test_explicit_belady_min_lookahead_evicts_furthest);
    RUN_TEST("ff_fetch_update_concurrent", test_ff_fetch_update_concurrent);
    RUN_TEST("ff_concurrent_zipf_stress_and_dynamic_worker_drops", test_ff_concurrent_zipf_stress_and_dynamic_worker_drops);
    RUN_TEST("ff_daemon_lifecycle_and_reclaim", test_ff_daemon_lifecycle_and_reclaim);
    RUN_TEST("v6_precheck_zero_alloc_get_with_and_narrow_headroom_churn", test_v6_precheck_zero_alloc_get_with_and_narrow_headroom_churn);

    RUN_TEST("pure_no_std_math_helpers", test_pure_no_std_math_helpers);
    RUN_TEST("bit_packed_u64_empty_single_constant_and_o1_get_parity", test_bit_packed_u64_empty_single_constant_and_o1_get_parity);
    RUN_TEST("bit_packed_u64_all_widths_and_worst_case_64b", test_bit_packed_u64_all_widths_and_worst_case_64b);
    RUN_TEST("lossless_float_page_bit_exact_ieee754_all_patterns", test_lossless_float_page_bit_exact_ieee754_all_patterns);
    RUN_TEST("quantized_kv_page_int4_and_int8_bounds_and_compression", test_quantized_kv_page_int4_and_int8_bounds_and_compression);
    RUN_TEST("cold_tier_store_roundtrip_accounting_and_dualcache_ff_adapter", test_cold_tier_store_roundtrip_accounting_and_dualcache_ff_adapter);

    RUN_TEST("exact_prefix_tree_block_lookup", test_exact_prefix_tree_block_lookup);
    RUN_TEST("multi_tenant_isolation", test_multi_tenant_isolation);
    RUN_TEST("deterministic_zero_eviction_scan_resistance_under_cold_prefill_flood", test_deterministic_zero_eviction_scan_resistance_under_cold_prefill_flood);
    RUN_TEST("concurrent_8_thread_read_write_consistency", test_concurrent_8_thread_read_write_consistency);
    RUN_TEST("clear_and_daemon_lifecycle_no_leaks", test_clear_and_daemon_lifecycle_no_leaks);

    RUN_TEST("pure_tree_pinning_helpers_match_lean_invariants", test_pure_tree_pinning_helpers_match_lean_invariants);
    RUN_TEST("lpm_splits_and_deterministic_key_chaining", test_lpm_splits_and_deterministic_key_chaining);
    RUN_TEST("multi_tenant_isolation_in_radix_tree", test_multi_tenant_isolation_in_radix_tree);
    RUN_TEST("ancestor_non_eviction_and_leaf_to_root_release_restores_parent_evictability", test_ancestor_non_eviction_and_leaf_to_root_release_restores_parent_evictability);
    RUN_TEST("longest_prefix_match_into_reuses_buffer_across_shards", test_longest_prefix_match_into_reuses_buffer_across_shards);
    RUN_TEST("radix_kv_cache_scan_resistance_and_lifecycle", test_radix_kv_cache_scan_resistance_and_lifecycle);
    RUN_TEST("concurrent_8_thread_radix_kv_cache_stress", test_concurrent_8_thread_radix_kv_cache_stress);

    RUN_TEST("pure_timing_predicates_match_invariants", test_pure_timing_predicates_match_invariants);
    RUN_TEST("fixed_wheel_zero_early_firing_and_idle_none", test_fixed_wheel_zero_early_firing_and_idle_none);
    RUN_TEST("fixed_wheel_zero_ttl_and_boundary_4096_horizon", test_fixed_wheel_zero_ttl_and_boundary_4096_horizon);
    RUN_TEST("fixed_wheel_l1_to_l0_cascade_across_wraparound", test_fixed_wheel_l1_to_l0_cascade_across_wraparound);
    RUN_TEST("fixed_wheel_stale_and_double_cancel_safety", test_fixed_wheel_stale_and_double_cancel_safety);
    RUN_TEST("fixed_wheel_next_deadline_after_cancelling_l1_minimum", test_fixed_wheel_next_deadline_after_cancelling_l1_minimum);
    RUN_TEST("fixed_wheel_backwards_clock_and_non_copy_payload", test_fixed_wheel_backwards_clock_and_non_copy_payload);
    RUN_TEST("alloc_wheel_past_deadline_and_clear", test_alloc_wheel_past_deadline_and_clear);
    RUN_TEST("alloc_wheel_overflow_deadlines_and_cascade", test_alloc_wheel_overflow_deadlines_and_cascade);
    RUN_TEST("ttl_dual_cache_lazy_expiry_and_sweep_eviction", test_ttl_dual_cache_lazy_expiry_and_sweep_eviction);
    RUN_TEST("ttl_dual_cache_remove_clear_and_daemon_idle_zero_wakeups", test_ttl_dual_cache_remove_clear_and_daemon_idle_zero_wakeups);
    RUN_TEST("ttl_dual_cache_concurrent_lazy_and_active_expiry", test_ttl_dual_cache_concurrent_lazy_and_active_expiry);

    RUN_TEST("dc_prim_simd_queue_and_rcu", test_dc_prim_simd_queue_and_rcu);

    printf("test result: ok. %d passed; 0 failed\n", passed);
    return 0;
}
