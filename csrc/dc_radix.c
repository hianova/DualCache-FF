#include "dualcache.h"

#define SPLITMIX_GAMMA 0x9E3779B97F4A7C15ULL
#define SPLITMIX_M1    0xBF58476D1CE4E5B9ULL
#define SPLITMIX_M2    0x94D049BB133111EBULL

static inline uint64_t mix64(uint64_t z) {
    z += SPLITMIX_GAMMA;
    z = (z ^ (z >> 30)) * SPLITMIX_M1;
    z = (z ^ (z >> 27)) * SPLITMIX_M2;
    return z ^ (z >> 31);
}

uint64_t dc_kv_tenant_root_hash(uint64_t tid) { return mix64(tid ^ 0x517CC1B727220A95ULL); }

uint64_t dc_kv_extend_prefix_hash(uint64_t ph, const uint32_t *toks, size_t len) {
    uint64_t h = mix64(ph ^ ((uint64_t)len * SPLITMIX_M1));
    for (size_t i = 0; i < len; i++) h = mix64(h ^ ((uint64_t)toks[i] + ((uint64_t)i * SPLITMIX_GAMMA)));
    return h;
}

void dc_prefix_hasher_init(dc_prefix_hasher_t *h, uint64_t tid) {
    if (h) { h->hash = dc_kv_tenant_root_hash(tid); h->next_block_idx = 0u; }
}

void dc_prefix_hasher_push(
    dc_prefix_hasher_t *h, const uint32_t *toks, size_t len, uint64_t *oh, uint32_t *oi) {
    if (!h) return;
    if (oi) *oi = h->next_block_idx;
    h->hash = dc_kv_extend_prefix_hash(h->hash, toks, len);
    if (h->next_block_idx < UINT32_MAX) h->next_block_idx++;
    if (oh) *oh = h->hash;
}

/* =========================================================================
 * PrefixKvCache
 * ========================================================================= */
static uint64_t kv_key_hash(const void *key, size_t sz, void *ctx) {
    (void)sz; (void)ctx;
    const dc_kv_block_key_t *k = (const dc_kv_block_key_t *)key;
    return mix64(k->prefix_hash ^ (((uint64_t)k->layer_id << 32) | k->block_idx));
}

static bool kv_key_eq(const void *a, const void *b, size_t sz, void *ctx) {
    (void)sz; (void)ctx;
    const dc_kv_block_key_t *ka = (const dc_kv_block_key_t *)a, *kb = (const dc_kv_block_key_t *)b;
    return ka->prefix_hash == kb->prefix_hash && ka->block_idx == kb->block_idx && ka->layer_id == kb->layer_id;
}

bool dc_prefix_kv_init(
    dc_prefix_kv_cache_t *kv, size_t sets, size_t ways, size_t tls_cap,
    size_t total_cap, size_t max_threads, bool daemon) {
    if (!kv) return false;
    memset(kv, 0, sizeof(*kv));
    dc_cache_config_t cfg = {
        sets ? sets : DC_DEFAULT_KV_SETS, ways ? ways : DC_DEFAULT_KV_WAYS,
        tls_cap ? tls_cap : 512u, total_cap ? total_cap : 163840u,
        max_threads ? max_threads : 64u,
        sizeof(dc_kv_block_key_t), sizeof(dc_kv_page_meta_t),
        kv_key_hash, kv_key_eq, NULL, NULL, NULL, NULL, daemon
    };
    return dc_cache_init(&kv->cache, &cfg);
}

bool dc_prefix_kv_insert(
    dc_prefix_kv_cache_t *kv, dc_kv_block_key_t key, dc_kv_page_meta_t meta,
    uint32_t dist, dc_tls_handle_t *h) {
    if (!kv || !h) return false;
    if (meta.phase == DC_KV_SHARED_PREFIX) meta.pinned = true;
    dc_entry_control_t ctrl = (meta.phase == DC_KV_SHARED_PREFIX) ? dc_ctrl_pinned(2u)
        : (meta.phase == DC_KV_PREFILL_BURST) ? dc_ctrl_ephemeral()
        : (meta.pinned ? dc_ctrl_pinned(1u) : dc_ctrl_with_lookahead(1u, dist));
    bool ok = dc_cache_insert_with_control(&kv->cache, &key, &meta, ctrl, h);
    if (ok && h->participant.idx < 64u && (unsigned)meta.phase < 3u)
        DC_ADD_RLX(&kv->phase_shards[h->participant.idx].v[meta.phase], 1ULL);
    return ok;
}

bool dc_prefix_kv_get(
    dc_prefix_kv_cache_t *kv, const dc_kv_block_key_t *key, dc_tls_handle_t *h, dc_kv_page_handle_t *out) {
    if (!kv || !key || !h || !out) return false;
    if (!dc_cache_get(&kv->cache, key, h, &out->meta)) return false;
    out->key = *key;
    return true;
}

void dc_prefix_kv_clear(dc_prefix_kv_cache_t *kv) {
    if (!kv) return;
    dc_cache_clear(&kv->cache);
    memset(kv->phase_shards, 0, sizeof(kv->phase_shards));
}

dc_kv_cache_stats_t dc_prefix_kv_stats(const dc_prefix_kv_cache_t *kv) {
    dc_kv_cache_stats_t ks = { 0 };
    if (!kv) return ks;
    dc_cache_stats_t s = dc_cache_stats(&kv->cache);
    ks.tls_hits = s.tls_hits; ks.global_hits = s.global_hits; ks.misses = s.misses;
    ks.evictions = s.evictions; ks.pin_rejects = s.pin_rejects; ks.reclaimed = s.reclaimed;
    for (size_t i = 0; i < 64u; i++) {
        ks.prefix_inserts += DC_LD_RLX(&kv->phase_shards[i].v[DC_KV_SHARED_PREFIX]);
        ks.decode_inserts += DC_LD_RLX(&kv->phase_shards[i].v[DC_KV_DECODE]);
        ks.burst_inserts += DC_LD_RLX(&kv->phase_shards[i].v[DC_KV_PREFILL_BURST]);
    }
    return ks;
}

/* =========================================================================
 * RadixPrefixTree
 * ========================================================================= */
#define RDX_EMPTY 0u
#define RDX_OCC   1u
#define RDX_DEL   2u

static inline uint64_t rdx_hash(uint64_t tid, uint64_t ph) { return mix64(tid ^ mix64(ph)); }

static bool rdx_probe(const dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t ph, size_t *out_idx) {
    if (!t || !t->cap) return false;
    size_t mask = t->cap - 1u, idx = (size_t)rdx_hash(tid, ph) & mask, fdel = SIZE_MAX;
    for (size_t p = 0; p < t->cap; p++, idx = (idx + 1u) & mask) {
        uint8_t st = t->states[idx];
        if (st == RDX_EMPTY) { if (out_idx) *out_idx = (fdel != SIZE_MAX) ? fdel : idx; return false; }
        if (st == RDX_OCC && t->nodes[idx].tenant_id == tid && t->nodes[idx].prefix_hash == ph) {
            if (out_idx) *out_idx = idx;
            return true;
        }
        if (st == RDX_DEL && fdel == SIZE_MAX) fdel = idx;
    }
    if (out_idx) *out_idx = fdel;
    return false;
}

static inline dc_radix_node_t *rdx_find(const dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t ph) {
    size_t idx = 0;
    return rdx_probe(t, tid, ph, &idx) ? &t->nodes[idx] : NULL;
}

static bool rdx_rehash(dc_radix_prefix_tree_t *t, size_t nc) {
    dc_radix_node_t *nn = (dc_radix_node_t *)calloc(nc, sizeof(*nn));
    uint8_t *ns = (uint8_t *)calloc(nc, 1u);
    if (!nn || !ns) { free(nn); free(ns); return false; }
    size_t mask = nc - 1u, nlen = 0;
    for (size_t i = 0; i < t->cap; i++) {
        if (t->states[i] == RDX_OCC) {
            size_t idx = (size_t)rdx_hash(t->nodes[i].tenant_id, t->nodes[i].prefix_hash) & mask;
            while (ns[idx] == RDX_OCC) idx = (idx + 1u) & mask;
            ns[idx] = RDX_OCC; nn[idx] = t->nodes[i]; nlen++;
        }
    }
    free(t->nodes); free(t->states);
    t->nodes = nn; t->states = ns; t->cap = nc; t->len = nlen; t->tombstones = 0;
    return true;
}

void dc_radix_tree_destroy(dc_radix_prefix_tree_t *t) {
    if (t) { free(t->nodes); free(t->states); memset(t, 0, sizeof(*t)); }
}

size_t dc_radix_tree_resident_len(const dc_radix_prefix_tree_t *t) {
    size_t cnt = 0;
    if (t) for (size_t i = 0; i < t->cap; i++) if (t->states[i] == RDX_OCC && t->nodes[i].resident) cnt++;
    return cnt;
}

const dc_radix_node_t *dc_radix_tree_node(const dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t ph) {
    return rdx_find(t, tid, ph);
}

static bool rdx_insert_step(
    dc_radix_prefix_tree_t *t, uint64_t tid, bool has_parent, uint64_t parent_hash, uint64_t ph, uint32_t depth) {
    dc_radix_node_t *ex = rdx_find(t, tid, ph);
    if (ex && ex->resident) return dc_attach_pin(ex->pin_count, &ex->pin_count);
    if (ex && !dc_attach_pin(ex->pin_count, &ex->pin_count)) return false;
    if (has_parent) {
        dc_radix_node_t *pn = rdx_find(t, tid, parent_hash);
        if (!pn || !dc_attach_child_ref(pn->child_refs, &pn->child_refs)) return false;
    }
    dc_kv_block_key_t key = { ph, depth, 0u };
    if (ex) {
        ex->resident = true; ex->child_refs = 0u; ex->has_parent = has_parent;
        ex->parent_hash = parent_hash; ex->depth = depth; ex->key = key;
        return true;
    }
    if (!t->cap && !rdx_rehash(t, 64u)) return false;
    if ((t->len + t->tombstones + 1u) * 10u >= t->cap * 7u &&
        !rdx_rehash(t, (t->len * 2u >= t->cap) ? t->cap * 2u : t->cap)) return false;
    size_t dst = 0;
    (void)rdx_probe(t, tid, ph, &dst);
    if (t->states[dst] == RDX_DEL) t->tombstones--;
    t->states[dst] = RDX_OCC; t->len++;
    t->nodes[dst] = (dc_radix_node_t){ tid, ph, parent_hash, key, depth, 0u, 1u, has_parent, true };
    return true;
}

size_t dc_radix_tree_insert_prefix_chain(
    dc_radix_prefix_tree_t *t, uint64_t tid,
    const uint32_t *const *blocks, const size_t *blens, size_t nb, dc_kv_block_key_t *out_keys) {
    if (!t || (!blocks && nb)) return 0;
    uint64_t cur = dc_kv_tenant_root_hash(tid), p = 0ULL;
    size_t w = 0;
    for (size_t i = 0; i < nb; i++) {
        cur = dc_kv_extend_prefix_hash(cur, blocks[i], blens[i]);
        if (!rdx_insert_step(t, tid, i > 0, p, cur, (uint32_t)i)) break;
        if (out_keys) out_keys[w] = (dc_kv_block_key_t){ cur, (uint32_t)i, 0u };
        w++; p = cur;
    }
    return w;
}

size_t dc_radix_tree_longest_prefix_match(
    const dc_radix_prefix_tree_t *t, uint64_t tid,
    const uint32_t *const *blocks, const size_t *blens, size_t nb, dc_kv_block_key_t *out_keys) {
    if (!t || !blocks || !nb) return 0;
    uint64_t cur = dc_kv_tenant_root_hash(tid);
    size_t m = 0;
    for (size_t i = 0; i < nb; i++) {
        cur = dc_kv_extend_prefix_hash(cur, blocks[i], blens[i]);
        const dc_radix_node_t *n = rdx_find(t, tid, cur);
        if (!n || !n->resident) break;
        if (out_keys) out_keys[m] = (dc_kv_block_key_t){ cur, (uint32_t)i, 0u };
        m++;
    }
    return m;
}

bool dc_radix_tree_set_pin(dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t ph, bool pin) {
    dc_radix_node_t *n = rdx_find(t, tid, ph);
    return n && n->resident && (pin ? dc_attach_pin(n->pin_count, &n->pin_count) : dc_detach_pin(n->pin_count, &n->pin_count));
}

size_t dc_radix_tree_release_branch_leaf_to_root(dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t cur) {
    if (!t) return 0;
    size_t rel = 0;
    for (dc_radix_node_t *n = rdx_find(t, tid, cur); n && n->resident; n = n->has_parent ? rdx_find(t, tid, n->parent_hash) : NULL)
        if (dc_detach_pin(n->pin_count, &n->pin_count)) rel++;
    return rel;
}

static inline bool rdx_evictable(const dc_radix_node_t *n) {
    return n->resident && dc_can_evict_node(n->pin_count, n->child_refs);
}

bool dc_radix_tree_evict_leaf(dc_radix_prefix_tree_t *t, uint64_t tid, uint64_t ph, dc_radix_node_t *out) {
    dc_radix_node_t *n = rdx_find(t, tid, ph);
    if (!n || !rdx_evictable(n)) return false;
    n->resident = false;
    dc_radix_node_t copy = *n;
    if (copy.has_parent) {
        dc_radix_node_t *pn = rdx_find(t, tid, copy.parent_hash);
        if (pn) (void)dc_detach_child_ref(pn->child_refs, &pn->child_refs);
    }
    if (out) *out = copy;
    return true;
}

size_t dc_radix_tree_evict_unpinned_leaves(
    dc_radix_prefix_tree_t *t, size_t max_evict, dc_radix_node_t *out_nodes) {
    if (!t || !max_evict) return 0;
    size_t ev = 0;
    for (; ev < max_evict; ev++) {
        const dc_radix_node_t *b = NULL;
        for (size_t i = 0; i < t->cap; i++) {
            const dc_radix_node_t *n = &t->nodes[i];
            if (t->states[i] == RDX_OCC && rdx_evictable(n) && (!b ||
                (n->depth != b->depth ? n->depth > b->depth : n->tenant_id != b->tenant_id ? n->tenant_id > b->tenant_id : n->prefix_hash > b->prefix_hash)))
                b = n;
        }
        if (!b || !dc_radix_tree_evict_leaf(t, b->tenant_id, b->prefix_hash, out_nodes ? &out_nodes[ev] : NULL)) break;
    }
    return ev;
}

size_t dc_radix_tree_purge_non_resident(dc_radix_prefix_tree_t *t) {
    size_t purged = 0;
    if (t) for (size_t i = 0; i < t->cap; i++)
        if (t->states[i] == RDX_OCC && !t->nodes[i].resident) { t->states[i] = RDX_DEL; t->len--; t->tombstones++; purged++; }
    return purged;
}

/* =========================================================================
 * RadixKvCache
 * ========================================================================= */
static inline size_t rdx_shard_idx(uint64_t tid) { return (size_t)((tid ^ (tid >> 4)) & (uint64_t)(DC_RADIX_SHARDS - 1u)); }

bool dc_radix_kv_init(
    dc_radix_kv_cache_t *rc, size_t sets, size_t ways, size_t tls_cap,
    size_t total_cap, size_t max_threads, bool daemon) {
    if (!rc) return false;
    memset(rc, 0, sizeof(*rc));
    if (!dc_prefix_kv_init(&rc->kv, sets, ways, tls_cap, total_cap, max_threads, daemon)) return false;
    for (size_t i = 0; i < DC_RADIX_SHARDS; i++) pthread_rwlock_init(&rc->shards[i].lock, NULL);
    atomic_init(&rc->next_page_id, 1u);
    return true;
}

void dc_radix_kv_destroy(dc_radix_kv_cache_t *rc) {
    if (!rc) return;
    for (size_t i = 0; i < DC_RADIX_SHARDS; i++) {
        dc_radix_tree_destroy(&rc->shards[i].tree); pthread_rwlock_destroy(&rc->shards[i].lock);
    }
    dc_prefix_kv_destroy(&rc->kv);
}

static size_t evict_leaves_locked(
    dc_radix_prefix_tree_t *tree, dc_prefix_kv_cache_t *kv,
    size_t max_evict, dc_tls_handle_t *h, dc_radix_node_t *out_nodes) {
    size_t n = 0;
    for (dc_radix_node_t ev; n < max_evict && dc_radix_tree_evict_unpinned_leaves(tree, 1u, &ev); n++) {
        (void)dc_prefix_kv_remove(kv, &ev.key, h);
        if (out_nodes) out_nodes[n] = ev;
    }
    return n;
}

static size_t evict_across_shards(
    dc_radix_kv_cache_t *rc, size_t skip, size_t max_evict, dc_tls_handle_t *h, dc_radix_node_t *out_nodes) {
    size_t start = DC_ADD_RLX(&rc->evict_cursor, 1u) & (DC_RADIX_SHARDS - 1u), total = 0;
    for (size_t off = 0; off < DC_RADIX_SHARDS && total < max_evict; off++) {
        size_t s = (start + off) & (DC_RADIX_SHARDS - 1u);
        if (s == skip) continue;
        pthread_rwlock_wrlock(&rc->shards[s].lock);
        total += evict_leaves_locked(&rc->shards[s].tree, &rc->kv, max_evict - total, h, out_nodes ? out_nodes + total : NULL);
        pthread_rwlock_unlock(&rc->shards[s].lock);
    }
    return total;
}

size_t dc_radix_kv_insert_prefix_chain(
    dc_radix_kv_cache_t *rc, uint64_t tid,
    const uint32_t *const *blocks, const size_t *blens, size_t nb, dc_tls_handle_t *h, dc_kv_block_key_t *out_keys) {
    if (!rc || !h || (!blocks && nb)) return 0;
    size_t own = rdx_shard_idx(tid), w = 0;
    uint64_t ph = dc_kv_tenant_root_hash(tid), parent_hash = 0ULL;
    pthread_rwlock_wrlock(&rc->shards[own].lock);
    for (size_t i = 0; i < nb; i++) {
        ph = dc_kv_extend_prefix_hash(ph, blocks[i], blens[i]);
        dc_kv_block_key_t key = { ph, (uint32_t)i, 0u };
        const dc_radix_node_t *ex = dc_radix_tree_node(&rc->shards[own].tree, tid, ph);
        bool res = (ex && ex->resident);
        if (!res) {
            uint32_t pid = DC_ADD_RLX(&rc->next_page_id, 1u);
            dc_kv_page_meta_t meta = { tid, parent_hash, (uint64_t)pid * 4096ULL, pid, 1u, (uint16_t)blens[i], DC_KV_SHARED_PREFIX, true };
            bool ok = dc_prefix_kv_insert(&rc->kv, key, meta, 0u, h);
            if (!ok && evict_leaves_locked(&rc->shards[own].tree, &rc->kv, 8u, h, NULL))
                ok = dc_prefix_kv_insert(&rc->kv, key, meta, 0u, h);
            if (!ok) {
                pthread_rwlock_unlock(&rc->shards[own].lock);
                size_t ev = evict_across_shards(rc, own, 8u, h, NULL);
                pthread_rwlock_wrlock(&rc->shards[own].lock);
                if (ev) ok = dc_prefix_kv_insert(&rc->kv, key, meta, 0u, h);
            }
            if (!ok) break;
        }
        if (!rdx_insert_step(&rc->shards[own].tree, tid, i > 0, parent_hash, ph, (uint32_t)i)) {
            if (!res) (void)dc_prefix_kv_remove(&rc->kv, &key, h);
            break;
        }
        DC_ADD_RLX(&rc->active_pins, 1ULL);
        if (out_keys) out_keys[w] = key;
        w++; parent_hash = ph;
    }
    pthread_rwlock_unlock(&rc->shards[own].lock);
    return w;
}

size_t dc_radix_kv_walk_prefix(
    dc_radix_kv_cache_t *rc, uint64_t tid,
    const uint32_t *const *blocks, const size_t *blens, size_t nb, dc_tls_handle_t *h, dc_kv_block_key_t *out_keys, bool pin) {
    if (!rc || !h || !blocks || !nb) return 0;
    size_t sidx = rdx_shard_idx(tid), m = 0;
    if (pin) pthread_rwlock_wrlock(&rc->shards[sidx].lock); else pthread_rwlock_rdlock(&rc->shards[sidx].lock);
    uint64_t cur = dc_kv_tenant_root_hash(tid);
    for (size_t i = 0; i < nb; i++) {
        cur = dc_kv_extend_prefix_hash(cur, blocks[i], blens[i]);
        dc_radix_node_t *n = rdx_find(&rc->shards[sidx].tree, tid, cur);
        dc_kv_block_key_t key = { cur, (uint32_t)i, 0u };
        dc_kv_page_handle_t pg;
        if (!n || !n->resident || !dc_prefix_kv_get_for_tenant(&rc->kv, tid, &key, h, &pg)) break;
        if (pin) {
            if (!dc_attach_pin(n->pin_count, &n->pin_count)) break;
            DC_ADD_RLX(&rc->active_pins, 1ULL);
        }
        if (out_keys) out_keys[m] = key;
        m++;
    }
    pthread_rwlock_unlock(&rc->shards[sidx].lock);
    return m;
}

size_t dc_radix_kv_release_branch_leaf_to_root(dc_radix_kv_cache_t *rc, uint64_t tid, uint64_t leaf_hash) {
    if (!rc) return 0;
    size_t sidx = rdx_shard_idx(tid);
    pthread_rwlock_wrlock(&rc->shards[sidx].lock);
    size_t rel = dc_radix_tree_release_branch_leaf_to_root(&rc->shards[sidx].tree, tid, leaf_hash);
    pthread_rwlock_unlock(&rc->shards[sidx].lock);
    if (rel) {
        uint64_t cur = DC_LD_ACQ(&rc->active_pins);
        while (!DC_WCAS_AR(&rc->active_pins, &cur, cur > rel ? cur - rel : 0ULL)) {}
    }
    return rel;
}

size_t dc_radix_kv_evict_unpinned_leaves(
    dc_radix_kv_cache_t *rc, size_t max_evict, dc_tls_handle_t *h, dc_radix_node_t *out_nodes) {
    return (rc && h && max_evict) ? evict_across_shards(rc, SIZE_MAX, max_evict, h, out_nodes) : 0u;
}

bool dc_radix_kv_insert_prefill_burst(
    dc_radix_kv_cache_t *rc, dc_kv_block_key_t key, dc_kv_page_meta_t meta, dc_tls_handle_t *h) {
    if (!rc) return false;
    meta.phase = DC_KV_PREFILL_BURST; meta.pinned = false;
    return dc_prefix_kv_insert(&rc->kv, key, meta, 0u, h);
}

size_t dc_radix_kv_resident_len(dc_radix_kv_cache_t *rc) {
    if (!rc) return 0;
    size_t sum = 0;
    for (size_t i = 0; i < DC_RADIX_SHARDS; i++) {
        pthread_rwlock_rdlock(&rc->shards[i].lock);
        sum += dc_radix_tree_resident_len(&rc->shards[i].tree);
        pthread_rwlock_unlock(&rc->shards[i].lock);
    }
    return sum;
}
