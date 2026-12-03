#ifndef DUALCACHE_H
#define DUALCACHE_H

#include "dc_prim.h"
#include <pthread.h>

#ifdef __cplusplus
extern "C" {
#endif

/* =========================================================================
 * 1. Configuration & Zero-Heuristic Policy (src/core/config.rs, policy.rs)
 * ========================================================================= */
#define DC_VISITED_BIT (1ULL << 16)

typedef struct {
    uint8_t priority;
    bool pinned;
    uint32_t next_use_dist;
    bool initial_visited;
    bool strict_priority;
} dc_entry_control_t;

#define dc_ctrl_standard() ((dc_entry_control_t){ 1u, false, 0u, false, false })
#define dc_ctrl_ephemeral() ((dc_entry_control_t){ 0u, false, 0u, false, true })

static inline dc_entry_control_t dc_ctrl_pinned(uint8_t p) {
    return (dc_entry_control_t){ p > 127u ? 127u : p, true, 0u, true, false };
}
static inline dc_entry_control_t dc_ctrl_with_lookahead(uint8_t p, uint32_t d) {
    return (dc_entry_control_t){
        p > 127u ? 127u : p, false,
        d > 0x00FFFFFFu ? 0x00FFFFFFu : d, true, false
    };
}
static inline uint64_t dc_pack_meta(uint16_t tag, bool vis, uint8_t prio, uint16_t pin, uint32_t dist) {
    return (uint64_t)tag | (vis ? DC_VISITED_BIT : 0ULL) |
        ((uint64_t)(prio > 127u ? 127u : prio) << 17u) |
        ((uint64_t)pin << 24u) |
        ((uint64_t)(dist > 0x00FFFFFFu ? 0x00FFFFFFu : dist) << 40u);
}
#define dc_meta_tag(m) ((uint16_t)((m) & 0xFFFFULL))
#define dc_meta_visited(m) (((m) & DC_VISITED_BIT) != 0ULL)
#define dc_meta_priority(m) ((uint8_t)(((m) >> 17u) & 0x7FULL))
#define dc_meta_pin_count(m) ((uint16_t)(((m) >> 24u) & 0xFFFFULL))
#define dc_meta_dist(m) ((uint32_t)(((m) >> 40u) & 0x00FFFFFFULL))
#define dc_meta_with_pin(m, p) (((m) & ~(0xFFFFULL << 24u)) | ((uint64_t)(p) << 24u))
#define dc_meta_with_dist(m, d) (((m) & ~(0x00FFFFFFULL << 40u)) | ((uint64_t)((d) > 0x00FFFFFFu ? 0x00FFFFFFu : (d)) << 40u))

typedef struct {
    size_t way;
    size_t next_hand;
    uint16_t clear_visited_mask;
} dc_victim_decision_t;

bool dc_select_victim_in_set(
    const uint64_t *metas,
    size_t ways,
    size_t hand,
    uint8_t incoming_priority,
    bool strict_priority,
    dc_victim_decision_t *out);

/* =========================================================================
 * 2. Associative SetTable & SWAR Tags (src/core/tiers.rs -> csrc/dc_tiers.c)
 * ========================================================================= */
#define DC_INSTALLING_RAW 0x00000000FFFFFFFFULL
#define DC_MAX_WAYS 16u

typedef struct {
    DC_CACHE_ALIGN _Atomic uint64_t tags;
    struct {
        _Atomic uint64_t handle;
        _Atomic uint64_t meta;
    } slots[DC_MAX_WAYS];
    atomic_uchar hand;
    _Atomic uint64_t version;
} dc_cache_set_t;

typedef struct {
    size_t num_sets;
    size_t ways;
    dc_cache_set_t *sets;
} dc_set_table_t;

static inline uint16_t dc_set_table_hash_tag(uint64_t hash) {
    uint16_t raw = (uint16_t)(hash >> 48);
    return raw == 0u ? 1u : raw;
}

static inline size_t dc_set_table_index(const dc_set_table_t *t, uint64_t hash) {
    return (size_t)((hash >> 16) & (uint64_t)(t->num_sets - 1u));
}

bool dc_set_table_init(dc_set_table_t *t, size_t num_sets, size_t ways);
void dc_set_table_destroy(dc_set_table_t *t);
uint64_t dc_cache_set_swar_mask(const dc_cache_set_t *set, size_t ways, uint64_t hash, uint32_t *out_shift);
void dc_cache_set_set_lane_tag(dc_cache_set_t *set, size_t ways, size_t way, uint64_t hash);
void dc_cache_set_clear_lane_tag(dc_cache_set_t *set, size_t ways, size_t way);

/* =========================================================================
 * 3. Core Engine, TLS Cache, Daemon & DualCacheFF (dc_engine.c, dc_slab.c)
 * ========================================================================= */
typedef uint64_t (*dc_hash_fn)(const void *key, size_t key_size, void *ctx);
typedef bool (*dc_eq_fn)(const void *a, const void *b, size_t key_size, void *ctx);
typedef void (*dc_copy_fn)(void *dst, const void *src, size_t size, void *ctx);
typedef void (*dc_elem_drop_fn)(void *ptr, size_t size, void *ctx);
typedef void (*dc_read_cb)(const void *val, void *cb_ctx);
typedef void (*dc_read_visited_cb)(const void *val, bool was_visited, void *cb_ctx);
typedef void (*dc_update_cb)(const void *old_val, void *new_val, void *cb_ctx);
typedef void (*dc_daemon_tick_cb)(void *ctx);
typedef int64_t (*dc_daemon_timeout_cb)(void *ctx);

typedef union {
    struct {
        uint64_t tls_hits;
        uint64_t global_hits;
        uint64_t misses;
        uint64_t inserts;
        uint64_t evictions;
        uint64_t pin_rejects;
        uint64_t reclaimed;
    };
    uint64_t v[7];
} dc_cache_stats_t;

static inline uint64_t dc_stats_total_hits(const dc_cache_stats_t *s) {
    return s->tls_hits + s->global_hits;
}
static inline double dc_stats_hit_rate(const dc_cache_stats_t *s) {
    uint64_t h = dc_stats_total_hits(s), tot = h + s->misses;
    return tot == 0ULL ? 0.0 : (double)h / (double)tot;
}

typedef struct {
    size_t sets;
    size_t ways;
    size_t tls_cap;
    size_t total_cap;
    size_t max_threads;
    size_t key_size;
    size_t val_size;
    dc_hash_fn hash_fn;
    dc_eq_fn eq_fn;
    dc_copy_fn val_clone_fn;
    dc_elem_drop_fn key_drop_fn;
    dc_elem_drop_fn val_drop_fn;
    void *user_ctx;
    bool enable_daemon;
} dc_cache_config_t;

uint64_t dc_hash_bytes_default(const void *key, size_t key_size, void *ctx);

#define dc_cache_config_default(ks, vs) ((dc_cache_config_t){ \
    32768u, 4u, 512u, 163840u, 64u, (ks), (vs), NULL, NULL, NULL, NULL, NULL, NULL, false })

typedef struct {
    dc_tagged_slab_t slab;
    dc_set_table_t table;
    size_t key_size, val_size, val_off, entry_stride;
    dc_hash_fn hash_fn;
    dc_eq_fn eq_fn;
    dc_copy_fn val_clone_fn;
    dc_elem_drop_fn key_drop_fn, val_drop_fn;
    void *user_ctx;
    DC_CACHE_ALIGN atomic_size_t reclaim_cursor;
    DC_CACHE_ALIGN _Atomic uint64_t invalidate_epoch;
    DC_CACHE_ALIGN _Atomic uint64_t cnt[4];
} dc_cache_core_t;

typedef struct {
    uint64_t hash, epoch, set_version;
    bool occupied;
} dc_tls_slot_meta_t;

typedef struct {
    pthread_mutex_t mu;
    pthread_cond_t cv;
    pthread_t thread;
    bool started;
    atomic_bool running, pending;
    _Atomic uint64_t wakeups, deadline_ns;
    dc_daemon_tick_cb on_tick;
    dc_daemon_timeout_cb next_timeout;
    void *ctx;
} dc_daemon_t;

typedef struct {
    dc_cache_core_t core;
    dc_qsbr_domain_t domain;
    struct { DC_CACHE_ALIGN _Atomic uint64_t v[7]; } *shards;
    size_t max_threads, tls_cap;
    atomic_bool reclaim_lock, daemon_active;
    dc_daemon_t daemon;
    dc_spin_mutex_t daemon_lock;
} dc_cache_t;

typedef struct {
    dc_cache_t *cache;
    dc_qsbr_participant_t participant;
    dc_local_slab_pool_t pool;
    size_t tls_cap;
    uint64_t tls_epoch, op_count, stats_buf[7];
    dc_tls_slot_meta_t *tls_meta;
    uint8_t *tls_keys, *tls_vals;
} dc_tls_handle_t;

/* Core Engine API */
bool dc_cache_core_init(dc_cache_core_t *core, const dc_cache_config_t *cfg);
void dc_cache_core_destroy(dc_cache_core_t *core);
uint64_t dc_cache_core_hash_key(const dc_cache_core_t *core, const void *key);
bool dc_cache_core_get_global(
    dc_cache_core_t *core, uint64_t hash, const void *key,
    dc_qsbr_participant_t *part, void *out_val, uint64_t *out_set_ver);
bool dc_cache_core_put(
    dc_cache_core_t *core, uint64_t hash, const void *key, const void *val,
    dc_entry_control_t ctrl, dc_qsbr_domain_t *domain, dc_qsbr_participant_t *part,
    dc_local_slab_pool_t *pool);
bool dc_cache_core_remove(
    dc_cache_core_t *core, uint64_t hash, const void *key,
    dc_qsbr_domain_t *domain, dc_qsbr_participant_t *part);
void dc_cache_core_clear(dc_cache_core_t *core, dc_qsbr_domain_t *domain);
size_t dc_cache_core_reclaim_step(dc_cache_core_t *core, dc_qsbr_domain_t *domain, size_t budget);
#define dc_cache_core_reclaim_all(c, d) dc_cache_core_reclaim_step((c), (d), 0u)
dc_cache_stats_t dc_cache_core_stats(const dc_cache_core_t *core);

/* Daemon API */
bool dc_daemon_start(
    dc_daemon_t *d, dc_daemon_tick_cb on_tick, dc_daemon_timeout_cb next_timeout, void *ctx);
void dc_daemon_notify(dc_daemon_t *d);
void dc_daemon_unpark(dc_daemon_t *d);
void dc_daemon_unpark_after_ns(dc_daemon_t *d, int64_t delay_ns);
static inline uint64_t dc_daemon_wakeups(dc_daemon_t *d) {
    return d ? DC_LD_ACQ(&d->wakeups) : 0ULL;
}
void dc_daemon_stop(dc_daemon_t *d);

/* DualCacheFF API */
bool dc_cache_init(dc_cache_t *c, const dc_cache_config_t *cfg);
void dc_cache_destroy(dc_cache_t *c);
void dc_cache_start_daemon(dc_cache_t *c);
void dc_cache_stop_daemon(dc_cache_t *c);
static inline uint64_t dc_cache_daemon_wakeups(dc_cache_t *c) {
    return c ? dc_daemon_wakeups(&c->daemon) : 0ULL;
}
dc_tls_handle_t *dc_cache_register_thread(dc_cache_t *c);
void dc_cache_unregister_thread(dc_tls_handle_t *h);
bool dc_cache_read(
    dc_cache_t *c, const void *key, dc_tls_handle_t *h, int mode,
    dc_read_cb cb, void *cb_ctx, void *out_val);
static inline bool dc_cache_get(dc_cache_t *c, const void *k, dc_tls_handle_t *h, void *o) {
    return o && dc_cache_read(c, k, h, 0, NULL, NULL, o);
}
static inline bool dc_cache_get_with(
    dc_cache_t *c, const void *k, dc_tls_handle_t *h, dc_read_cb cb, void *ctx) {
    return cb && dc_cache_read(c, k, h, 0, cb, ctx, NULL);
}
static inline bool dc_cache_get_snapshot(dc_cache_t *c, const void *k, dc_tls_handle_t *h, void *o) {
    return o && dc_cache_read(c, k, h, 1, NULL, NULL, o);
}
static inline bool dc_cache_get_consistent(dc_cache_t *c, const void *k, dc_tls_handle_t *h, void *o) {
    return o && dc_cache_read(c, k, h, 2, NULL, NULL, o);
}
bool dc_cache_insert_with_control(
    dc_cache_t *c, const void *key, const void *val, dc_entry_control_t ctrl, dc_tls_handle_t *h);
#define dc_cache_insert(c, k, v, h) dc_cache_insert_with_control((c), (k), (v), dc_ctrl_standard(), (h))
#define dc_cache_insert_pinned(c, k, v, p, h) dc_cache_insert_with_control((c), (k), (v), dc_ctrl_pinned(p), (h))
bool dc_cache_mutate_key(dc_cache_t *c, const void *key, dc_tls_handle_t *h, int op, uint32_t dist);
#define dc_cache_pin(c, k, h) dc_cache_mutate_key((c), (k), (h), 0, 0u)
#define dc_cache_unpin(c, k, h) dc_cache_mutate_key((c), (k), (h), 1, 0u)
#define dc_cache_set_lookahead(c, k, d, h) dc_cache_mutate_key((c), (k), (h), 2, (d))
bool dc_cache_remove(dc_cache_t *c, const void *key, dc_tls_handle_t *h);
bool dc_cache_fetch_update(
    dc_cache_t *c, const void *key, dc_tls_handle_t *h, dc_update_cb cb, void *cb_ctx,
    void *out_new_val);
static inline void dc_cache_clear(dc_cache_t *c) {
    if (c) dc_cache_core_clear(&c->core, &c->domain);
}
size_t dc_cache_reclaim_step(dc_cache_t *c, size_t budget);
#define dc_cache_reclaim(c) dc_cache_reclaim_step((c), 0u)
dc_cache_stats_t dc_cache_stats(const dc_cache_t *c);
uint64_t dc_tls_handle_hits(const dc_tls_handle_t *h);
void dc_tls_handle_flush_stats(dc_tls_handle_t *h);

/* =========================================================================
 * 4. KV Prefix & Radix Tree (src/kv_prefix.rs, src/radix.rs -> csrc/dc_radix.c)
 * ========================================================================= */
#define DC_DEFAULT_KV_SETS 16384u
#define DC_DEFAULT_KV_WAYS 8u
#define DC_RADIX_SHARDS 16u

typedef struct {
    uint64_t prefix_hash;
    uint32_t block_idx;
    uint16_t layer_id;
} dc_kv_block_key_t;

typedef enum {
    DC_KV_SHARED_PREFIX = 0,
    DC_KV_PREFILL_BURST = 1,
    DC_KV_DECODE = 2
} dc_kv_phase_t;

typedef struct {
    uint64_t tenant_id;
    uint64_t parent_hash;
    uint64_t unified_offset;
    uint32_t page_id;
    uint32_t generation;
    uint16_t token_count;
    dc_kv_phase_t phase;
    bool pinned;
} dc_kv_page_meta_t;

typedef struct {
    dc_kv_block_key_t key;
    dc_kv_page_meta_t meta;
} dc_kv_page_handle_t;

typedef struct {
    uint64_t tls_hits;
    uint64_t global_hits;
    uint64_t misses;
    uint64_t prefix_inserts;
    uint64_t decode_inserts;
    uint64_t burst_inserts;
    uint64_t evictions;
    uint64_t pin_rejects;
    uint64_t reclaimed;
} dc_kv_cache_stats_t;

typedef struct {
    uint64_t hash;
    uint32_t next_block_idx;
} dc_prefix_hasher_t;

uint64_t dc_kv_tenant_root_hash(uint64_t tenant_id);
uint64_t dc_kv_extend_prefix_hash(uint64_t parent_hash, const uint32_t *tokens, size_t len);
#define dc_kv_chain_hash(ph, tid, toks, len) \
    dc_kv_extend_prefix_hash((ph) ? (ph) : dc_kv_tenant_root_hash(tid), (toks), (len))
void dc_prefix_hasher_init(dc_prefix_hasher_t *h, uint64_t tenant_id);
void dc_prefix_hasher_push(
    dc_prefix_hasher_t *h, const uint32_t *tokens, size_t len,
    uint64_t *out_hash, uint32_t *out_idx);

typedef struct {
    dc_cache_t cache;
    struct { DC_CACHE_ALIGN _Atomic uint64_t v[3]; } phase_shards[64u];
} dc_prefix_kv_cache_t;

bool dc_prefix_kv_init(
    dc_prefix_kv_cache_t *kv, size_t sets, size_t ways, size_t tls_cap,
    size_t total_cap, size_t max_threads, bool daemon);
static inline void dc_prefix_kv_destroy(dc_prefix_kv_cache_t *kv) {
    if (kv) dc_cache_destroy(&kv->cache);
}
static inline dc_tls_handle_t *dc_prefix_kv_register_thread(dc_prefix_kv_cache_t *kv) {
    return kv ? dc_cache_register_thread(&kv->cache) : NULL;
}
#define dc_prefix_kv_unregister_thread(h) dc_cache_unregister_thread(h)
bool dc_prefix_kv_insert(
    dc_prefix_kv_cache_t *kv, dc_kv_block_key_t key, dc_kv_page_meta_t meta,
    uint32_t next_use_dist, dc_tls_handle_t *h);
bool dc_prefix_kv_get(
    dc_prefix_kv_cache_t *kv, const dc_kv_block_key_t *key, dc_tls_handle_t *h,
    dc_kv_page_handle_t *out);
#define dc_prefix_kv_get_for_tenant(kv, tid, k, h, out) \
    (dc_prefix_kv_get((kv), (k), (h), (out)) && (out)->meta.tenant_id == (tid))
static inline bool dc_prefix_kv_remove(
    dc_prefix_kv_cache_t *kv, const dc_kv_block_key_t *k, dc_tls_handle_t *h) {
    return kv && k && h && dc_cache_remove(&kv->cache, k, h);
}
void dc_prefix_kv_clear(dc_prefix_kv_cache_t *kv);
static inline size_t dc_prefix_kv_reclaim(dc_prefix_kv_cache_t *kv) {
    return kv ? dc_cache_reclaim(&kv->cache) : 0u;
}
dc_kv_cache_stats_t dc_prefix_kv_stats(const dc_prefix_kv_cache_t *kv);

/* Radix Tree */
#define dc_can_evict_node(pin_count, child_refs) ((pin_count) == 0u && (child_refs) == 0u)
#define dc_attach_child_ref(cr, out) ((cr) < UINT32_MAX ? (*(out) = (cr) + 1u, true) : false)
#define dc_detach_child_ref(cr, out) ((cr) > 0u ? (*(out) = (cr) - 1u, true) : false)
#define dc_attach_pin(p, out) ((p) < UINT16_MAX ? (*(out) = (uint16_t)((p) + 1u), true) : false)
#define dc_detach_pin(p, out) ((p) > 0u ? (*(out) = (uint16_t)((p) - 1u), true) : false)

typedef struct {
    uint64_t tenant_id, prefix_hash, parent_hash;
    dc_kv_block_key_t key;
    uint32_t depth, child_refs;
    uint16_t pin_count;
    bool has_parent, resident;
} dc_radix_node_t;

typedef struct {
    dc_radix_node_t *nodes;
    uint8_t *states; /* 0=empty, 1=occupied, 2=deleted */
    size_t cap, len, tombstones;
} dc_radix_prefix_tree_t;

typedef struct {
    struct {
        DC_CACHE_ALIGN pthread_rwlock_t lock;
        dc_radix_prefix_tree_t tree;
    } shards[DC_RADIX_SHARDS];
    dc_prefix_kv_cache_t kv;
    _Atomic uint32_t next_page_id;
    _Atomic uint64_t active_pins;
    atomic_size_t evict_cursor;
} dc_radix_kv_cache_t;

static inline void dc_radix_tree_init(dc_radix_prefix_tree_t *t) {
    if (t) memset(t, 0, sizeof(*t));
}
void dc_radix_tree_destroy(dc_radix_prefix_tree_t *t);
size_t dc_radix_tree_resident_len(const dc_radix_prefix_tree_t *t);
const dc_radix_node_t *dc_radix_tree_node(
    const dc_radix_prefix_tree_t *t, uint64_t tenant_id, uint64_t prefix_hash);
size_t dc_radix_tree_insert_prefix_chain(
    dc_radix_prefix_tree_t *t, uint64_t tenant_id,
    const uint32_t *const *blocks, const size_t *block_lens, size_t num_blocks,
    dc_kv_block_key_t *out_keys);
size_t dc_radix_tree_longest_prefix_match(
    const dc_radix_prefix_tree_t *t, uint64_t tenant_id,
    const uint32_t *const *blocks, const size_t *block_lens, size_t num_blocks,
    dc_kv_block_key_t *out_keys);
bool dc_radix_tree_set_pin(dc_radix_prefix_tree_t *t, uint64_t tenant_id, uint64_t prefix_hash, bool pin);
size_t dc_radix_tree_release_branch_leaf_to_root(
    dc_radix_prefix_tree_t *t, uint64_t tenant_id, uint64_t leaf_prefix_hash);
bool dc_radix_tree_evict_leaf(
    dc_radix_prefix_tree_t *t, uint64_t tenant_id, uint64_t prefix_hash, dc_radix_node_t *out_node);
size_t dc_radix_tree_evict_unpinned_leaves(
    dc_radix_prefix_tree_t *t, size_t max_evict, dc_radix_node_t *out_nodes);
size_t dc_radix_tree_purge_non_resident(dc_radix_prefix_tree_t *t);

bool dc_radix_kv_init(
    dc_radix_kv_cache_t *rc, size_t sets, size_t ways, size_t tls_cap,
    size_t total_cap, size_t max_threads, bool daemon);
void dc_radix_kv_destroy(dc_radix_kv_cache_t *rc);
static inline dc_tls_handle_t *dc_radix_kv_register_thread(dc_radix_kv_cache_t *rc) {
    return rc ? dc_prefix_kv_register_thread(&rc->kv) : NULL;
}
#define dc_radix_kv_unregister_thread(h) dc_prefix_kv_unregister_thread(h)
size_t dc_radix_kv_insert_prefix_chain(
    dc_radix_kv_cache_t *rc, uint64_t tenant_id,
    const uint32_t *const *blocks, const size_t *block_lens, size_t num_blocks,
    dc_tls_handle_t *h, dc_kv_block_key_t *out_keys);
size_t dc_radix_kv_walk_prefix(
    dc_radix_kv_cache_t *rc, uint64_t tenant_id,
    const uint32_t *const *blocks, const size_t *block_lens, size_t num_blocks,
    dc_tls_handle_t *h, dc_kv_block_key_t *out_keys, bool pin);
#define dc_radix_kv_longest_prefix_match(rc, tid, b, bl, nb, h, out) \
    dc_radix_kv_walk_prefix((rc), (tid), (b), (bl), (nb), (h), (out), false)
#define dc_radix_kv_match_and_pin_prefix(rc, tid, b, bl, nb, h, out) \
    dc_radix_kv_walk_prefix((rc), (tid), (b), (bl), (nb), (h), (out), true)
size_t dc_radix_kv_release_branch_leaf_to_root(
    dc_radix_kv_cache_t *rc, uint64_t tenant_id, uint64_t leaf_prefix_hash);
size_t dc_radix_kv_evict_unpinned_leaves(
    dc_radix_kv_cache_t *rc, size_t max_evict, dc_tls_handle_t *h, dc_radix_node_t *out_nodes);
bool dc_radix_kv_insert_prefill_burst(
    dc_radix_kv_cache_t *rc, dc_kv_block_key_t key, dc_kv_page_meta_t meta, dc_tls_handle_t *h);
size_t dc_radix_kv_resident_len(dc_radix_kv_cache_t *rc);
static inline uint64_t dc_radix_kv_active_pins(dc_radix_kv_cache_t *rc) {
    return rc ? DC_LD_RLX(&rc->active_pins) : 0ULL;
}

/* =========================================================================
 * 5. Hierarchical Timer Wheel & TtlDualCache (csrc/dc_timer.c)
 * ========================================================================= */
#define DC_DEFAULT_L0_BUCKETS 64u
#define DC_DEFAULT_L1_BUCKETS 64u
#define DC_TIMER_WRITE_STRIPES 64u

#define dc_is_deadline_eligible(dl, now) ((dl) <= (now))
#define dc_is_token_generation_live(tgen, sgen, act) ((act) && (tgen) == (sgen))

typedef struct {
    uint32_t slot;
    uint32_t generation;
} dc_wheel_token_t;

typedef void (*dc_timer_expire_cb)(dc_wheel_token_t tok, void *payload, void *ctx);

typedef struct { uint32_t head, tail; } dc_wheel_bucket_t;
typedef struct { uint64_t deadline; dc_wheel_bucket_t b; } dc_overflow_bucket_t;

typedef struct {
    uint64_t deadline;
    uint32_t generation, prev, next;
    uint8_t tier, bucket_idx; /* tier: 0=Free, 1=L0, 2=L1, 3=Overflow */
} dc_wheel_slot_meta_t;

typedef struct {
    uint64_t current_tick;
    size_t len, l0_size, l1_size, fixed_cap, slots_cap, slots_used, payload_size, overflow_len, overflow_cap;
    uint32_t l0_bits, free_head;
    dc_elem_drop_fn payload_drop_fn;
    void *user_ctx;
    uint64_t l0_bitmap, l1_bitmap;
    dc_wheel_bucket_t l0[DC_DEFAULT_L0_BUCKETS], l1[DC_DEFAULT_L1_BUCKETS];
    dc_overflow_bucket_t *overflow;
    dc_wheel_slot_meta_t *meta;
    uint8_t *payloads;
} dc_timer_wheel_t;

bool dc_timer_wheel_init(
    dc_timer_wheel_t *w, size_t l0_buckets, size_t l1_buckets,
    size_t fixed_cap_or_zero, size_t payload_size,
    dc_elem_drop_fn payload_drop_fn, void *user_ctx);
void dc_timer_wheel_destroy(dc_timer_wheel_t *w);
bool dc_timer_wheel_schedule(
    dc_timer_wheel_t *w, uint64_t ttl_ticks, const void *payload, dc_wheel_token_t *out_tok);
bool dc_timer_wheel_schedule_at(
    dc_timer_wheel_t *w, uint64_t deadline_tick, const void *payload, dc_wheel_token_t *out_tok);
bool dc_timer_wheel_cancel(dc_timer_wheel_t *w, dc_wheel_token_t tok);
bool dc_timer_wheel_is_active(const dc_timer_wheel_t *w, dc_wheel_token_t tok);
bool dc_timer_wheel_next_deadline_tick(const dc_timer_wheel_t *w, uint64_t *out_tick);
size_t dc_timer_wheel_advance_to(
    dc_timer_wheel_t *w, uint64_t now_tick, dc_timer_expire_cb cb, void *cb_ctx);
void dc_timer_wheel_clear(dc_timer_wheel_t *w);

typedef struct {
    dc_cache_t inner;
    DC_CACHE_ALIGN dc_spin_mutex_t wheel_lock;
    dc_timer_wheel_t wheel;
    dc_spin_mutex_t stripes[DC_TIMER_WRITE_STRIPES];
    DC_CACHE_ALIGN _Atomic uint64_t next_gen, current_tick;
    size_t user_val_size;
    dc_copy_fn user_val_clone_fn;
    dc_elem_drop_fn user_val_drop_fn;
    void *user_ctx;
} dc_ttl_dual_cache_t;

bool dc_ttl_cache_init(dc_ttl_dual_cache_t *tc, const dc_cache_config_t *cfg);
void dc_ttl_cache_destroy(dc_ttl_dual_cache_t *tc);
static inline dc_tls_handle_t *dc_ttl_cache_register_thread(dc_ttl_dual_cache_t *tc) {
    return tc ? dc_cache_register_thread(&tc->inner) : NULL;
}
#define dc_ttl_cache_unregister_thread(h) dc_cache_unregister_thread(h)
void dc_ttl_cache_advance_tick(dc_ttl_dual_cache_t *tc, uint64_t now_tick);
bool dc_ttl_cache_insert_at_with_control(
    dc_ttl_dual_cache_t *tc, const void *key, const void *val,
    uint64_t ttl_ticks, uint64_t now_tick, dc_entry_control_t ctrl, dc_tls_handle_t *h);
#define dc_ttl_cache_insert_at(tc, k, v, ttl, now, h) \
    dc_ttl_cache_insert_at_with_control((tc), (k), (v), (ttl), (now), dc_ctrl_standard(), (h))
bool dc_ttl_cache_get(
    dc_ttl_dual_cache_t *tc, const void *key, dc_tls_handle_t *h, uint64_t now_tick, void *out_val);
bool dc_ttl_cache_remove(dc_ttl_dual_cache_t *tc, const void *key, dc_tls_handle_t *h);
size_t dc_ttl_cache_sweep_expired(
    dc_ttl_dual_cache_t *tc, uint64_t now_tick, dc_tls_handle_t *h);
size_t dc_ttl_cache_active_timers(dc_ttl_dual_cache_t *tc);
void dc_ttl_cache_clear(dc_ttl_dual_cache_t *tc);
static inline dc_cache_stats_t dc_ttl_cache_stats(const dc_ttl_dual_cache_t *tc) {
    return dc_cache_stats(tc ? &tc->inner : NULL);
}

/* =========================================================================
 * 6. Cold-Tier Compression & ColdTierStore (csrc/dc_cold_tier.c)
 * ========================================================================= */
typedef enum { DC_QUANT_INT4 = 4, DC_QUANT_INT8 = 8 } dc_quant_bits_t;
typedef enum {
    DC_COLD_BITPACKED_U64 = 0, DC_COLD_LOSSLESS_F64 = 1,
    DC_COLD_LOSSLESS_F32 = 2, DC_COLD_QUANTIZED_KV = 3
} dc_cold_page_kind_t;

uint8_t dc_minimal_bit_width(uint64_t delta);
size_t dc_bit_packed_byte_len(size_t len, uint8_t bit_width);
void dc_frame_of_reference_width(
    const uint64_t *values, size_t len, uint64_t *out_min, uint8_t *out_bw);
uint64_t dc_unpack_u64_from_bytes(
    const uint8_t *packed, size_t packed_len, uint64_t min_val, uint8_t bit_width, size_t idx);
float dc_slice_max_abs_f32(const float *values, size_t len);
float dc_quantize_scale(float max_abs, dc_quant_bits_t bits);
int8_t dc_quantize_scalar_sym(float x, float scale, int8_t qmax);
float dc_dequantize_scalar_sym(int8_t q, float scale);
float dc_quantize_error_bound(float scale);

typedef struct {
    uint64_t min_val;
    size_t len, packed_len;
    uint8_t bit_width, *packed;
} dc_bitpacked_u64_page_t;

typedef struct {
    uint64_t first_bits;
    size_t len, data_len;
    uint8_t *data;
    bool is_f32;
} dc_lossless_float_page_t;

typedef dc_lossless_float_page_t dc_lossless_f64_page_t;
typedef dc_lossless_float_page_t dc_lossless_f32_page_t;

typedef struct {
    float scale;
    size_t len, packed_len;
    dc_quant_bits_t bits;
    uint8_t *packed;
} dc_quantized_kv_page_t;

typedef struct {
    dc_cold_page_kind_t kind;
    union {
        dc_bitpacked_u64_page_t bp64;
        dc_lossless_float_page_t flt;
        dc_quantized_kv_page_t qkv;
    } u;
} dc_cold_page_t;

typedef struct {
    size_t pages;
    uint64_t raw_bytes, compressed_bytes, payload_bytes, demotions, promotions, hits, misses;
} dc_cold_tier_stats_t;

#define DC_BITPACKED_HDR_BYTES 17u
#define DC_QUANTIZED_HDR_BYTES 13u

bool dc_bitpacked_u64_encode(dc_bitpacked_u64_page_t *p, const uint64_t *values, size_t len);
static inline void dc_bitpacked_u64_destroy(dc_bitpacked_u64_page_t *p) {
    if (p) { free(p->packed); memset(p, 0, sizeof(*p)); }
}
static inline bool dc_bitpacked_u64_get(const dc_bitpacked_u64_page_t *p, size_t idx, uint64_t *out) {
    if (!p || idx >= p->len || !out) return false;
    *out = dc_unpack_u64_from_bytes(p->packed, p->packed_len, p->min_val, p->bit_width, idx);
    return true;
}
bool dc_bitpacked_u64_decode_all(const dc_bitpacked_u64_page_t *p, uint64_t *out);
static inline size_t dc_bitpacked_u64_raw_bytes(const dc_bitpacked_u64_page_t *p) {
    return p ? p->len * sizeof(uint64_t) : 0u;
}
static inline size_t dc_bitpacked_u64_compressed_bytes(const dc_bitpacked_u64_page_t *p) {
    return (!p || p->len == 0u) ? 0u : (DC_BITPACKED_HDR_BYTES + p->packed_len);
}

bool dc_lossless_encode(dc_lossless_float_page_t *p, const void *values, size_t len, bool is_f32);
bool dc_lossless_get(const dc_lossless_float_page_t *p, size_t idx, void *out);
bool dc_lossless_decode_all(const dc_lossless_float_page_t *p, void *out);
static inline void dc_lossless_destroy(dc_lossless_float_page_t *p) {
    if (p) { free(p->data); memset(p, 0, sizeof(*p)); }
}

#define dc_lossless_f64_encode(p, v, n) dc_lossless_encode((p), (v), (n), false)
#define dc_lossless_f64_destroy(p) dc_lossless_destroy(p)
#define dc_lossless_f64_get(p, i, o) dc_lossless_get((p), (i), (o))
#define dc_lossless_f64_decode_all(p, o) dc_lossless_decode_all((p), (o))
#define dc_lossless_f32_encode(p, v, n) dc_lossless_encode((p), (v), (n), true)
#define dc_lossless_f32_destroy(p) dc_lossless_destroy(p)
#define dc_lossless_f32_decode_all(p, o) dc_lossless_decode_all((p), (o))

bool dc_quantized_kv_encode(
    dc_quantized_kv_page_t *p, const float *values, size_t len, dc_quant_bits_t bits);
static inline void dc_quantized_kv_destroy(dc_quantized_kv_page_t *p) {
    if (p) { free(p->packed); memset(p, 0, sizeof(*p)); }
}
bool dc_quantized_kv_reconstruct(const dc_quantized_kv_page_t *p, float *out);
static inline size_t dc_quantized_kv_raw_bytes(const dc_quantized_kv_page_t *p) {
    return p ? p->len * sizeof(float) : 0u;
}
static inline size_t dc_quantized_kv_compressed_bytes(const dc_quantized_kv_page_t *p) {
    return (!p || p->len == 0u) ? 0u : (DC_QUANTIZED_HDR_BYTES + p->packed_len);
}

void dc_cold_page_destroy(dc_cold_page_t *p);
void dc_cold_page_sizes(const dc_cold_page_t *p, size_t *raw, size_t *pay, size_t *comp);

struct dc_cold_entry_s;

typedef struct {
    size_t key_size, bucket_cap, len;
    dc_hash_fn hash_fn;
    dc_eq_fn eq_fn;
    void *user_ctx;
    struct dc_cold_entry_s **buckets;
    uint64_t raw_bytes, compressed_bytes, payload_bytes, demotions, promotions;
    _Atomic uint64_t hits, misses;
} dc_cold_tier_store_t;

bool dc_cold_store_init(
    dc_cold_tier_store_t *s, size_t key_size, dc_hash_fn hash_fn, dc_eq_fn eq_fn, void *ctx);
void dc_cold_store_destroy(dc_cold_tier_store_t *s);
bool dc_cold_store_insert_page(dc_cold_tier_store_t *s, const void *key, dc_cold_page_t page);
bool dc_cold_store_insert_typed(
    dc_cold_tier_store_t *s, const void *key, dc_cold_page_kind_t kind,
    const void *vals, size_t len, dc_quant_bits_t bits);
#define dc_cold_store_insert_u64(s, k, v, n) dc_cold_store_insert_typed((s), (k), DC_COLD_BITPACKED_U64, (v), (n), DC_QUANT_INT8)
#define dc_cold_store_insert_f64(s, k, v, n) dc_cold_store_insert_typed((s), (k), DC_COLD_LOSSLESS_F64, (v), (n), DC_QUANT_INT8)
const dc_cold_page_t *dc_cold_store_get_page(dc_cold_tier_store_t *s, const void *key);
bool dc_cold_store_promote(
    dc_cold_tier_store_t *s, const void *key, dc_cold_page_kind_t kind,
    void *out_vals, size_t max_len, size_t *out_len);
#define dc_cold_store_promote_u64(s, k, out, mx, ol) dc_cold_store_promote((s), (k), DC_COLD_BITPACKED_U64, (out), (mx), (ol))
bool dc_cold_store_remove(dc_cold_tier_store_t *s, const void *key);
bool dc_cold_store_contains(const dc_cold_tier_store_t *s, const void *key);
void dc_cold_store_clear(dc_cold_tier_store_t *s);
dc_cold_tier_stats_t dc_cold_store_stats(const dc_cold_tier_store_t *s);

#ifdef __cplusplus
}
#endif

#endif /* DUALCACHE_H */
