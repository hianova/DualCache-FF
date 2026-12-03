#define _POSIX_C_SOURCE 200809L
#include "dualcache.h"
#include <errno.h>
#include <time.h>

static inline size_t align_up8(size_t n) { return (n + 7u) & ~(size_t)7u; }
static inline uint64_t rotl64(uint64_t x, int r) { return (x << r) | (x >> (64 - r)); }
static inline uint8_t *tmp_buf(size_t sz, uint8_t *sb, size_t ssz) { return (sz <= ssz) ? sb : (uint8_t *)malloc(sz); }

uint64_t dc_hash_bytes_default(const void *key, size_t key_size, void *ctx) {
    (void)ctx;
    const uint8_t *p = (const uint8_t *)key;
    uint64_t h = 0x123456789ABCDEF0ULL ^ ((uint64_t)key_size * 0xFEDCBA9876543210ULL);
    size_t i = 0;
    for (; i + 8u <= key_size; i += 8u) {
        uint64_t w = 0; memcpy(&w, p + i, 8);
        h = rotl64(h ^ (w * 0x243F6A8885A308D3ULL), 27) * 0x9E3779B97F4A7C15ULL + 0x13198A2E03707344ULL;
    }
    if (i < key_size) { uint64_t tail = 0; memcpy(&tail, p + i, key_size - i); h ^= tail * 0xFEDCBA9876543210ULL; }
    h ^= h >> 30; h *= 0xBF58476D1CE4E5B9ULL;
    h ^= h >> 27; h *= 0x94D049BB133111EBULL;
    return h ^ (h >> 31);
}

static bool default_eq(const void *a, const void *b, size_t sz, void *ctx) { (void)ctx; return memcmp(a, b, sz) == 0; }
static inline void copy_val(const dc_cache_core_t *c, void *dst, const void *src) {
    if (c->val_clone_fn) c->val_clone_fn(dst, src, c->val_size, c->user_ctx); else memcpy(dst, src, c->val_size);
}
static inline void drop_val_if(const dc_cache_core_t *c, void *val) {
    if (c->val_drop_fn) c->val_drop_fn(val, c->val_size, c->user_ctx);
}

typedef struct { uint64_t hash; dc_cache_core_t *owner; } entry_hdr_t;
#define CORE_KOFF 16u

static void core_slab_drop(void *ptr) {
    entry_hdr_t hdr; memcpy(&hdr, ptr, sizeof(hdr));
    dc_cache_core_t *c = hdr.owner;
    if (!c) return;
    if (c->key_drop_fn) c->key_drop_fn((uint8_t *)ptr + CORE_KOFF, c->key_size, c->user_ctx);
    drop_val_if(c, (uint8_t *)ptr + c->val_off);
}

static inline void bump_stat(dc_cache_core_t *c, uint64_t *ls, int idx) {
    if (ls) ls[idx]++; else DC_ADD_RLX(&c->cnt[idx - 3], 1ULL);
}

bool dc_cache_core_init(dc_cache_core_t *c, const dc_cache_config_t *cfg) {
    if (!c || !cfg || !cfg->key_size || !cfg->val_size) return false;
    memset(c, 0, sizeof(*c));
    c->key_size = cfg->key_size; c->val_size = cfg->val_size;
    c->val_off = align_up8(CORE_KOFF + cfg->key_size);
    c->entry_stride = align_up8(c->val_off + cfg->val_size);
    c->hash_fn = cfg->hash_fn ? cfg->hash_fn : dc_hash_bytes_default;
    c->eq_fn = cfg->eq_fn ? cfg->eq_fn : default_eq;
    c->val_clone_fn = cfg->val_clone_fn; c->key_drop_fn = cfg->key_drop_fn;
    c->val_drop_fn = cfg->val_drop_fn; c->user_ctx = cfg->user_ctx;
    dc_drop_fn df = (cfg->key_drop_fn || cfg->val_drop_fn) ? core_slab_drop : NULL;
    if (!dc_tagged_slab_init(&c->slab, cfg->total_cap ? cfg->total_cap : 163840u, c->entry_stride, df)) return false;
    if (!dc_set_table_init(&c->table, cfg->sets ? cfg->sets : 32768u, cfg->ways ? cfg->ways : 4u)) {
        dc_tagged_slab_destroy(&c->slab); return false;
    }
    atomic_init(&c->invalidate_epoch, 1ULL);
    return true;
}

void dc_cache_core_destroy(dc_cache_core_t *c) {
    if (c) { dc_set_table_destroy(&c->table); dc_tagged_slab_destroy(&c->slab); }
}

uint64_t dc_cache_core_hash_key(const dc_cache_core_t *c, const void *key) { return c->hash_fn(key, c->key_size, c->user_ctx); }

#define CORE_INV_EPOCH(c) DC_LD_ACQ(&(c)->invalidate_epoch)
#define CORE_SET_VER(c, h) DC_LD_ACQ(&(c)->table.sets[dc_set_table_index(&(c)->table, (h))].version)

static inline const uint8_t *core_read_entry(
    dc_cache_core_t *c, uint64_t raw, uint64_t hash, const void *key, const dc_qsbr_guard_t *g) {
    dc_slot_handle_t h;
    if (!dc_slot_from_u64(raw, &h)) return NULL;
    const uint8_t *e = (const uint8_t *)dc_tagged_slab_get(&c->slab, h, g);
    if (!e) return NULL;
    entry_hdr_t hdr; memcpy(&hdr, e, sizeof(hdr));
    return (hdr.hash == hash && c->eq_fn(e + CORE_KOFF, key, c->key_size, c->user_ctx)) ? e : NULL;
}

static bool core_alloc_entry(
    dc_cache_core_t *c, const uint8_t *buf, dc_qsbr_domain_t *dom,
    dc_local_slab_pool_t *pool, dc_slot_handle_t *out) {
    if (dc_tagged_slab_alloc_pooled(&c->slab, buf, dom, pool, out)) return true;
    dc_backoff_t bo; dc_backoff_init(&bo);
    for (int att = 0; att < 128; att++) {
        (void)dc_qsbr_advance_epoch(dom);
        if (pool) (void)dc_tagged_slab_drain_retired_pooled(&c->slab, dom, pool);
        (void)dc_cache_core_reclaim_step(c, dom, 256u);
        if (dc_tagged_slab_alloc_pooled(&c->slab, buf, dom, pool, out)) return true;
        dc_backoff_snooze(&bo);
        if (att >= 8) sched_yield();
    }
    return false;
}

typedef struct { size_t w; uint64_t raw, meta; const uint8_t *e; bool saw; } slot_hit_t;

static bool core_find_slot(
    dc_cache_core_t *c, dc_cache_set_t *set, uint64_t hash, const void *key,
    const dc_qsbr_guard_t *g, slot_hit_t *out) {
    uint16_t tag = dc_set_table_hash_tag(hash);
    uint32_t shift = 0; out->saw = false;
    for (uint64_t mask = dc_cache_set_swar_mask(set, c->table.ways, hash, &shift); mask; mask &= mask - 1ULL) {
        size_t w = (size_t)((unsigned)__builtin_ctzll(mask) >> shift);
        uint64_t raw = DC_LD_ACQ(&set->slots[w].handle);
        if (raw == DC_INSTALLING_RAW) { out->saw = true; continue; }
        if (!dc_slot_from_u64(raw, NULL)) continue;
        uint64_t meta = DC_LD_ACQ(&set->slots[w].meta);
        if (dc_meta_tag(meta) != tag) continue;
        const uint8_t *e = core_read_entry(c, raw, hash, key, g);
        if (e) { out->w = w; out->raw = raw; out->meta = meta; out->e = e; return true; }
        if (DC_LD_ACQ(&set->slots[w].handle) != raw) out->saw = true;
    }
    return false;
}

static void tls_drop_slot(dc_tls_handle_t *h, size_t idx) {
    if (!h->tls_meta[idx].occupied) return;
    const dc_cache_core_t *c = &h->cache->core;
    if (c->key_drop_fn) c->key_drop_fn(h->tls_keys + idx * c->key_size, c->key_size, c->user_ctx);
    drop_val_if(c, h->tls_vals + idx * c->val_size);
    h->tls_meta[idx].occupied = false;
}

static bool tls_hit(const dc_tls_handle_t *h, uint64_t hash, const void *key, size_t *out_idx) {
    size_t idx = (size_t)(hash & (uint64_t)(h->tls_cap - 1u));
    *out_idx = idx;
    const dc_cache_core_t *c = &h->cache->core;
    const dc_tls_slot_meta_t *m = &h->tls_meta[idx];
    return m->occupied && m->hash == hash && c->eq_fn(h->tls_keys + idx * c->key_size, key, c->key_size, c->user_ctx);
}

static void tls_put(dc_tls_handle_t *h, uint64_t hash, uint64_t ver, const void *key, const void *val, bool clone_v) {
    size_t idx = (size_t)(hash & (uint64_t)(h->tls_cap - 1u));
    const dc_cache_core_t *c = &h->cache->core;
    tls_drop_slot(h, idx);
    h->tls_meta[idx] = (dc_tls_slot_meta_t){ hash, h->tls_epoch, ver, true };
    memcpy(h->tls_keys + idx * c->key_size, key, c->key_size);
    if (clone_v) copy_val(c, h->tls_vals + idx * c->val_size, val); else memcpy(h->tls_vals + idx * c->val_size, val, c->val_size);
}

static bool core_get_global_with(
    dc_cache_core_t *c, uint64_t hash, const void *key, dc_qsbr_participant_t *part,
    dc_tls_handle_t *tls_h, uint64_t known_ver, dc_read_cb cb, void *cb_ctx, void *out_val) {
    if (!c || !key || !part || (!cb && !out_val)) return false;
    dc_cache_set_t *set = &c->table.sets[dc_set_table_index(&c->table, hash)];
    dc_qsbr_guard_t g = dc_qsbr_pin(part);
    for (int att = 0; att < 8; att++) {
        uint64_t ver = (att == 0 && known_ver) ? known_ver : DC_LD_ACQ(&set->version);
        slot_hit_t sh;
        if (core_find_slot(c, set, hash, key, &g, &sh)) {
            bool vis = dc_meta_visited(sh.meta);
            if (!vis) atomic_fetch_or_explicit(&set->slots[sh.w].meta, DC_VISITED_BIT, memory_order_relaxed);
            const void *val = sh.e + c->val_off;
            if (cb) cb(val, cb_ctx); else copy_val(c, out_val, val);
            if (vis && tls_h) tls_put(tls_h, hash, ver, key, val, true);
            dc_qsbr_unpin(&g);
            return true;
        }
        if (!sh.saw && ver == DC_LD_ACQ(&set->version)) break;
    }
    dc_qsbr_unpin(&g);
    return false;
}

bool dc_cache_core_get_global(
    dc_cache_core_t *c, uint64_t h, const void *k, dc_qsbr_participant_t *p, void *out, uint64_t *ver) {
    (void)ver;
    return core_get_global_with(c, h, k, p, NULL, 0ULL, NULL, NULL, out);
}

/* mode: 0=match, 1=empty, 2=victim, 3=fetch_update */
static bool core_install_slot(
    dc_cache_core_t *c, dc_cache_set_t *set, size_t w, uint64_t exp_raw,
    uint64_t base_meta, uint64_t hash, uint16_t min_pin, uint8_t next_hand,
    int mode, dc_slot_handle_t nh, dc_qsbr_domain_t *dom, dc_local_slab_pool_t *pool, uint64_t *ls) {
    _Atomic uint64_t *hp = &set->slots[w].handle, *mp = &set->slots[w].meta;
    uint64_t exp = exp_raw;
    if (!DC_CAS_SC(hp, &exp, DC_INSTALLING_RAW)) return false;
    uint64_t cur_meta = DC_LD_SC(mp);
    if (mode == 2 && dc_meta_pin_count(cur_meta) > 0u) { DC_ST_REL(hp, exp_raw); return false; }
    if (mode == 2) DC_ST_RLX(&set->hand, (unsigned char)next_hand);
    uint16_t pp = dc_meta_pin_count(cur_meta);
    uint64_t nm = (mode == 0) ? dc_meta_with_pin(base_meta, pp > min_pin ? pp : min_pin)
                : (mode == 3) ? (cur_meta | DC_VISITED_BIT) : base_meta;
    DC_ST_RLX(mp, nm);
    if (mode == 1 || mode == 2) dc_cache_set_set_lane_tag(set, c->table.ways, w, hash);
    DC_ST_REL(hp, dc_slot_to_u64(nh));
    DC_ADD_REL(&set->version, 1ULL);
    dc_slot_handle_t oh;
    if (mode != 1 && dc_slot_from_u64(exp_raw, &oh)) {
        (void)dc_tagged_slab_retire_pooled(&c->slab, oh, dom, pool);
        if (mode == 2) bump_stat(c, ls, 4);
    }
    if (mode != 3) bump_stat(c, ls, 3);
    return true;
}

static bool core_put_impl(
    dc_cache_core_t *c, uint64_t hash, const void *key, const void *val,
    dc_entry_control_t ctrl, dc_qsbr_domain_t *dom, dc_qsbr_participant_t *part,
    dc_local_slab_pool_t *pool, uint64_t *ls) {
    if (!c || !key || !val || !dom || !part) return false;
    dc_cache_set_t *set = &c->table.sets[dc_set_table_index(&c->table, hash)];
    uint16_t tag = dc_set_table_hash_tag(hash);
    uint64_t base_meta = dc_pack_meta(tag, ctrl.initial_visited, ctrl.priority, ctrl.pinned ? 1u : 0u, ctrl.next_use_dist);
    dc_backoff_t bo; dc_backoff_init(&bo);
    bool has_p = false, res = false;
    dc_slot_handle_t ph = { 0, 0 };
    uint8_t sbuf[256], *ebuf = tmp_buf(c->entry_stride, sbuf, sizeof(sbuf));
    if (!ebuf) return false;
    for (int iter = 0; iter < 512; iter++) {
        uint64_t raws[DC_MAX_WAYS], metas[DC_MAX_WAYS];
        size_t match_w = DC_MAX_WAYS, empty_w = DC_MAX_WAYS;
        bool saw = false;
        dc_qsbr_guard_t g = dc_qsbr_pin(part);
        for (size_t w = 0; w < c->table.ways; w++) {
            uint64_t raw = DC_LD_ACQ(&set->slots[w].handle);
            raws[w] = raw; metas[w] = 0ULL;
            if (raw == DC_INSTALLING_RAW) { saw = true; continue; }
            if (!dc_slot_from_u64(raw, NULL)) { if (empty_w == DC_MAX_WAYS) empty_w = w; continue; }
            uint64_t meta = DC_LD_ACQ(&set->slots[w].meta);
            metas[w] = meta;
            if (dc_meta_tag(meta) == tag && core_read_entry(c, raw, hash, key, &g)) { match_w = w; break; }
        }
        dc_qsbr_unpin(&g);
        dc_victim_decision_t dec = { 0 };
        size_t tw = match_w; int mode = 0; uint64_t eraw = 0ULL; uint16_t mp = ctrl.pinned ? 1u : 0u;
        if (match_w < c->table.ways) eraw = raws[match_w];
        else if (saw) { dc_backoff_snooze(&bo); if (iter >= 8) sched_yield(); continue; }
        else if (empty_w < c->table.ways) { tw = empty_w; mode = 1; eraw = DC_SLOT_EMPTY_RAW; mp = 0u; }
        else if (!dc_select_victim_in_set(metas, c->table.ways, (size_t)DC_LD_RLX(&set->hand),
                                          ctrl.priority, ctrl.strict_priority, &dec)) { bump_stat(c, ls, 5); goto out; }
        else { tw = dec.way; mode = 2; eraw = raws[dec.way]; mp = 0u; }
        if (!has_p) {
            entry_hdr_t hdr = { hash, c }; memcpy(ebuf, &hdr, sizeof(hdr));
            memcpy(ebuf + CORE_KOFF, key, c->key_size); copy_val(c, ebuf + c->val_off, val);
            if (!core_alloc_entry(c, ebuf, dom, pool, &ph)) { drop_val_if(c, ebuf + c->val_off); goto out; }
            has_p = true;
        }
        if (mode == 2) for (size_t w = 0; w < c->table.ways; w++)
            if (dec.clear_visited_mask & (uint16_t)(1u << w))
                atomic_fetch_and_explicit(&set->slots[w].meta, ~DC_VISITED_BIT, memory_order_relaxed);
        if (core_install_slot(c, set, tw, eraw, base_meta, hash, mp, (uint8_t)dec.next_hand,
                              mode, ph, dom, pool, ls)) { has_p = false; res = true; goto out; }
        dc_backoff_snooze(&bo);
        if (iter >= 8) sched_yield();
    }
out:
    if (has_p) (void)dc_tagged_slab_retire_pooled(&c->slab, ph, dom, pool);
    if (ebuf != sbuf) free(ebuf);
    return res;
}

bool dc_cache_core_put(
    dc_cache_core_t *c, uint64_t h, const void *k, const void *v,
    dc_entry_control_t ctrl, dc_qsbr_domain_t *d, dc_qsbr_participant_t *p, dc_local_slab_pool_t *pool) {
    return core_put_impl(c, h, k, v, ctrl, d, p, pool, NULL);
}

static bool core_slot_action(
    dc_cache_core_t *c, uint64_t hash, const void *key, dc_qsbr_domain_t *dom,
    dc_qsbr_participant_t *part, dc_local_slab_pool_t *pool, int op, uint32_t dist) {
    if (!c || !key || !part || (op == 3 && !dom)) return false;
    dc_cache_set_t *set = &c->table.sets[dc_set_table_index(&c->table, hash)];
    dc_backoff_t bo; dc_backoff_init(&bo);
    for (int iter = 0; iter < 16; iter++) {
        dc_qsbr_guard_t g = dc_qsbr_pin(part);
        slot_hit_t sh;
        bool found = core_find_slot(c, set, hash, key, &g, &sh);
        dc_qsbr_unpin(&g);
        if (!found) { if (sh.saw) { dc_backoff_snooze(&bo); continue; } return false; }
        _Atomic uint64_t *hp = &set->slots[sh.w].handle, *mp = &set->slots[sh.w].meta;
        if (op == 3) {
            if (DC_CAS_SC(hp, &sh.raw, DC_INSTALLING_RAW)) {
                DC_ST_RLX(mp, 0ULL); dc_cache_set_clear_lane_tag(set, c->table.ways, sh.w);
                DC_ST_REL(hp, DC_SLOT_EMPTY_RAW);
                DC_ADD_REL(&set->version, 1ULL); DC_ADD_REL(&c->invalidate_epoch, 1ULL);
                dc_slot_handle_t oh;
                if (dc_slot_from_u64(sh.raw, &oh)) (void)dc_tagged_slab_retire_pooled(&c->slab, oh, dom, pool);
                return true;
            }
        } else {
            uint16_t pins = dc_meta_pin_count(sh.meta);
            if (op == 1 && !pins) return false;
            uint64_t nm = (op == 0) ? dc_meta_with_pin(sh.meta, pins < UINT16_MAX ? (uint16_t)(pins + 1u) : pins)
                        : (op == 1) ? dc_meta_with_pin(sh.meta, (uint16_t)(pins - 1u))
                        : (dc_meta_dist(sh.meta) == dist ? sh.meta : dc_meta_with_dist(sh.meta, dist));
            if (DC_CAS_SC(mp, &sh.meta, nm) && DC_LD_SC(hp) == sh.raw) return true;
        }
        dc_backoff_snooze(&bo);
    }
    return false;
}

bool dc_cache_core_remove(
    dc_cache_core_t *c, uint64_t h, const void *k, dc_qsbr_domain_t *d, dc_qsbr_participant_t *p) {
    return core_slot_action(c, h, k, d, p, NULL, 3, 0u);
}

void dc_cache_core_clear(dc_cache_core_t *c, dc_qsbr_domain_t *dom) {
    if (!c || !dom) return;
    for (size_t s = 0; s < c->table.num_sets; s++) {
        dc_cache_set_t *set = &c->table.sets[s];
        for (size_t w = 0; w < c->table.ways; w++) {
            _Atomic uint64_t *hp = &set->slots[w].handle;
            dc_backoff_t bo; dc_backoff_init(&bo);
            for (uint64_t cur = DC_LD_ACQ(hp); cur != DC_SLOT_EMPTY_RAW; cur = DC_LD_ACQ(hp)) {
                if (cur == DC_INSTALLING_RAW) { dc_backoff_snooze(&bo); continue; }
                if (DC_CAS_SC(hp, &cur, DC_SLOT_EMPTY_RAW)) {
                    dc_slot_handle_t h;
                    if (dc_slot_from_u64(cur, &h)) (void)dc_tagged_slab_retire(&c->slab, h, dom);
                    break;
                }
            }
            DC_ST_RLX(&set->slots[w].meta, 0ULL);
        }
        DC_ST_REL(&set->tags, 0ULL); DC_ST_RLX(&set->hand, 0); DC_ADD_REL(&set->version, 1ULL);
    }
    DC_ADD_REL(&c->invalidate_epoch, 1ULL);
}

size_t dc_cache_core_reclaim_step(dc_cache_core_t *c, dc_qsbr_domain_t *dom, size_t budget) {
    if (!c || !dom) return 0;
    if (!budget) { (void)dc_qsbr_advance_epoch(dom); size_t hw = dc_tagged_slab_high_water(&c->slab); budget = hw ? hw : 1u; }
    size_t next = 0, cnt = dc_tagged_slab_reclaim_scan(&c->slab, dom, DC_LD_RLX(&c->reclaim_cursor), budget, &next);
    DC_ST_RLX(&c->reclaim_cursor, next);
    if (cnt) DC_ADD_RLX(&c->cnt[3], (uint64_t)cnt);
    return cnt;
}

dc_cache_stats_t dc_cache_core_stats(const dc_cache_core_t *c) {
    dc_cache_stats_t s = { 0 };
    if (c) for (int i = 0; i < 4; i++) s.v[3 + i] = DC_LD_RLX(&c->cnt[i]);
    return s;
}

/* =========================================================================
 * Stats Flushing & Event-Driven Daemon
 * ========================================================================= */
static void flush_handle_counters(dc_tls_handle_t *h) {
    _Atomic uint64_t *sh = h->cache->shards[h->participant.idx].v;
    for (int i = 0; i < 7; i++) if (h->stats_buf[i]) { DC_ADD_RLX(&sh[i], h->stats_buf[i]); h->stats_buf[i] = 0ULL; }
}

static inline void maybe_flush_counters(dc_tls_handle_t *h) {
    if (!(h->op_count & 255ULL)) flush_handle_counters(h);
    else if (h->stats_buf[5] == 1ULL && !DC_LD_RLX(&h->cache->shards[h->participant.idx].v[5])) {
        DC_ADD_RLX(&h->cache->shards[h->participant.idx].v[5], 1ULL); h->stats_buf[5] = 0ULL;
    }
}

static uint64_t mono_ns(void) {
    struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void *daemon_thread_fn(void *arg) {
    dc_daemon_t *d = (dc_daemon_t *)arg;
    pthread_mutex_lock(&d->mu);
    while (DC_LD_ACQ(&d->running)) {
        if (!atomic_exchange_explicit(&d->pending, false, memory_order_acq_rel)) {
            int64_t ct = d->next_timeout ? d->next_timeout(d->ctx) : -1;
            uint64_t dl = DC_LD_ACQ(&d->deadline_ns), now = mono_ns();
            int64_t dt = dl ? (now >= dl ? 0 : (int64_t)(dl - now)) : -1;
            int64_t wns = (ct >= 0 && (dt < 0 || ct < dt)) ? ct : dt;
            if (wns < 0) { pthread_cond_wait(&d->cv, &d->mu); continue; }
            if (wns > 0) {
                struct timespec ts; clock_gettime(CLOCK_REALTIME, &ts);
                uint64_t ns = (uint64_t)ts.tv_nsec + (uint64_t)wns;
                ts.tv_sec += (time_t)(ns / 1000000000ULL); ts.tv_nsec = (long)(ns % 1000000000ULL);
                if (pthread_cond_timedwait(&d->cv, &d->mu, &ts) != ETIMEDOUT) continue;
                if (!DC_LD_ACQ(&d->running)) break;
            }
            if (dl && mono_ns() >= dl) DC_CAS_AR(&d->deadline_ns, &dl, 0ULL);
        }
        pthread_mutex_unlock(&d->mu);
        if (d->on_tick) d->on_tick(d->ctx);
        DC_ADD_REL(&d->wakeups, 1ULL);
        pthread_mutex_lock(&d->mu);
    }
    pthread_mutex_unlock(&d->mu);
    if (atomic_exchange_explicit(&d->pending, false, memory_order_acq_rel) && d->on_tick) d->on_tick(d->ctx);
    return NULL;
}

static void daemon_signal(dc_daemon_t *d, bool stop) {
    pthread_mutex_lock(&d->mu);
    if (stop) DC_ST_REL(&d->running, false);
    pthread_cond_signal(&d->cv);
    pthread_mutex_unlock(&d->mu);
}

bool dc_daemon_start(dc_daemon_t *d, dc_daemon_tick_cb on_tick, dc_daemon_timeout_cb next_to, void *ctx) {
    if (!d) return false;
    memset(d, 0, sizeof(*d));
    pthread_mutex_init(&d->mu, NULL); pthread_cond_init(&d->cv, NULL);
    atomic_init(&d->running, true);
    d->on_tick = on_tick; d->next_timeout = next_to; d->ctx = ctx;
    if (pthread_create(&d->thread, NULL, daemon_thread_fn, d) != 0) {
        pthread_cond_destroy(&d->cv); pthread_mutex_destroy(&d->mu); return false;
    }
    d->started = true; return true;
}

void dc_daemon_unpark(dc_daemon_t *d) { if (d && d->started) daemon_signal(d, false); }
void dc_daemon_notify(dc_daemon_t *d) {
    if (d && d->started && !atomic_exchange_explicit(&d->pending, true, memory_order_acq_rel)) daemon_signal(d, false);
}
void dc_daemon_unpark_after_ns(dc_daemon_t *d, int64_t delay_ns) {
    if (!d || !d->started) return;
    if (delay_ns < 0) { DC_ST_REL(&d->deadline_ns, 0ULL); return; }
    uint64_t t = mono_ns() + (uint64_t)delay_ns;
    DC_ST_REL(&d->deadline_ns, t ? t : 1ULL);
    daemon_signal(d, false);
}
void dc_daemon_stop(dc_daemon_t *d) {
    if (!d || !d->started) return;
    daemon_signal(d, true); pthread_join(d->thread, NULL);
    pthread_cond_destroy(&d->cv); pthread_mutex_destroy(&d->mu); d->started = false;
}

/* =========================================================================
 * DualCacheFF Wrapper
 * ========================================================================= */
static void cache_daemon_tick(void *ctx) {
    dc_cache_t *c = (dc_cache_t *)ctx;
    (void)dc_qsbr_advance_epoch(&c->domain);
    (void)dc_cache_core_reclaim_step(&c->core, &c->domain, 512u);
}

bool dc_cache_init(dc_cache_t *c, const dc_cache_config_t *cfg) {
    if (!c || !cfg) return false;
    memset(c, 0, sizeof(*c));
    size_t mt = cfg->max_threads ? cfg->max_threads : 64u;
    size_t tc = cfg->tls_cap ? cfg->tls_cap : 512u;
    if ((tc & (tc - 1u)) || !dc_cache_core_init(&c->core, cfg)) return false;
    dc_qsbr_domain_init(&c->domain, mt);
    c->max_threads = c->domain.max_threads;
    c->shards = dc_aligned_zalloc(DC_CACHE_LINE_BYTES, c->max_threads * sizeof(*c->shards));
    if (!c->shards) { dc_cache_core_destroy(&c->core); return false; }
    c->tls_cap = tc;
    if (cfg->enable_daemon) dc_cache_start_daemon(c);
    return true;
}

void dc_cache_destroy(dc_cache_t *c) {
    if (!c) return;
    dc_cache_stop_daemon(c);
    free(c->shards); dc_cache_core_destroy(&c->core);
}

void dc_cache_start_daemon(dc_cache_t *c) {
    if (!c) return;
    dc_spin_mutex_lock(&c->daemon_lock);
    if (!c->daemon.started && dc_daemon_start(&c->daemon, cache_daemon_tick, NULL, c)) DC_ST_REL(&c->daemon_active, true);
    dc_spin_mutex_unlock(&c->daemon_lock);
}

void dc_cache_stop_daemon(dc_cache_t *c) {
    if (!c) return;
    DC_ST_REL(&c->daemon_active, false);
    dc_spin_mutex_lock(&c->daemon_lock);
    if (c->daemon.started) dc_daemon_stop(&c->daemon);
    dc_spin_mutex_unlock(&c->daemon_lock);
}

dc_tls_handle_t *dc_cache_register_thread(dc_cache_t *c) {
    if (!c || !c->max_threads) return NULL;
    dc_tls_handle_t *h = (dc_tls_handle_t *)dc_aligned_zalloc(DC_CACHE_LINE_BYTES, sizeof(dc_tls_handle_t));
    if (!h || !dc_qsbr_register(&c->domain, &h->participant)) { free(h); return NULL; }
    size_t msz = c->tls_cap * sizeof(dc_tls_slot_meta_t);
    h->tls_cap = c->tls_cap;
    h->tls_meta = (dc_tls_slot_meta_t *)calloc(1u, msz + c->tls_cap * (c->core.key_size + c->core.val_size));
    if (!h->tls_meta) { dc_qsbr_unregister(&h->participant); free(h); return NULL; }
    h->tls_keys = (uint8_t *)h->tls_meta + msz;
    h->tls_vals = h->tls_keys + c->tls_cap * c->core.key_size;
    h->cache = c;
    return h;
}

void dc_cache_unregister_thread(dc_tls_handle_t *h) {
    if (!h) return;
    dc_cache_t *c = h->cache;
    flush_handle_counters(h);
    dc_tagged_slab_drain_pool_on_drop(&c->core.slab, &h->pool);
    for (size_t i = 0; i < h->tls_cap; i++) tls_drop_slot(h, i);
    free(h->tls_meta); dc_qsbr_unregister(&h->participant);
    (void)dc_qsbr_current_epoch(&c->domain);
    free(h);
}

bool dc_cache_read(
    dc_cache_t *c, const void *key, dc_tls_handle_t *h, int mode,
    dc_read_cb cb, void *cb_ctx, void *out_val) {
    if (!c || !key || !h) return false;
    dc_cache_core_t *cc = &c->core;
    uint64_t hash = dc_cache_core_hash_key(cc, key), sver = (mode == 0) ? CORE_SET_VER(cc, hash) : 0ULL;
    h->op_count++;
    if (mode != 2) {
        h->tls_epoch = CORE_INV_EPOCH(cc);
        size_t idx = 0;
        if (tls_hit(h, hash, key, &idx)) {
            const dc_tls_slot_meta_t *m = &h->tls_meta[idx];
            if (m->epoch == h->tls_epoch && (mode == 1 || m->set_version == sver)) {
                const uint8_t *tv = h->tls_vals + idx * cc->val_size;
                if (cb) cb(tv, cb_ctx); else if (out_val) copy_val(cc, out_val, tv);
                h->stats_buf[0]++; maybe_flush_counters(h); return true;
            }
        }
    }
    bool found = core_get_global_with(cc, hash, key, &h->participant, (mode == 2) ? NULL : h, sver, cb, cb_ctx, out_val);
    h->stats_buf[found ? 1 : 2]++; maybe_flush_counters(h);
    return found;
}

static void maybe_reclaim_on_write(dc_cache_t *c, dc_tls_handle_t *h) {
    size_t tslots = c->core.table.num_sets * c->core.table.ways;
    size_t hr = (c->core.slab.capacity > tslots) ? (c->core.slab.capacity - tslots) : 0u;
    if (h->op_count & (hr < 4096u ? 7ULL : 63ULL)) return;
    (void)dc_qsbr_advance_epoch(&c->domain);
    h->stats_buf[6] += (uint64_t)dc_tagged_slab_drain_retired_pooled(&c->core.slab, &c->domain, &h->pool);
    if (DC_LD_ACQ(&c->daemon_active) && (!(h->op_count & 255ULL) || h->pool.retired_len >= 192u))
        dc_daemon_notify(&c->daemon);
}

bool dc_cache_insert_with_control(
    dc_cache_t *c, const void *k, const void *v, dc_entry_control_t ctrl, dc_tls_handle_t *h) {
    if (!c || !k || !v || !h) return false;
    uint64_t hash = dc_cache_core_hash_key(&c->core, k);
    h->op_count++; h->tls_epoch = CORE_INV_EPOCH(&c->core);
    bool ok = core_put_impl(&c->core, hash, k, v, ctrl, &c->domain, &h->participant, &h->pool, h->stats_buf);
    size_t idx = 0;
    if (ok && ctrl.initial_visited && !ctrl.strict_priority) tls_put(h, hash, CORE_SET_VER(&c->core, hash), k, v, true);
    else if (tls_hit(h, hash, k, &idx)) tls_drop_slot(h, idx);
    if (ok) maybe_reclaim_on_write(c, h);
    maybe_flush_counters(h);
    return ok;
}

bool dc_cache_mutate_key(dc_cache_t *c, const void *k, dc_tls_handle_t *h, int op, uint32_t d) {
    return (c && k && h) && core_slot_action(&c->core, dc_cache_core_hash_key(&c->core, k), k, NULL, &h->participant, NULL, op, d);
}

bool dc_cache_remove(dc_cache_t *c, const void *k, dc_tls_handle_t *h) {
    if (!c || !k || !h) return false;
    uint64_t hash = dc_cache_core_hash_key(&c->core, k);
    h->op_count++;
    size_t idx = 0;
    if (tls_hit(h, hash, k, &idx)) tls_drop_slot(h, idx);
    bool rem = core_slot_action(&c->core, hash, k, &c->domain, &h->participant, &h->pool, 3, 0u);
    maybe_flush_counters(h);
    return rem;
}

bool dc_cache_fetch_update(
    dc_cache_t *c, const void *k, dc_tls_handle_t *h, dc_update_cb cb, void *ctx, void *out) {
    if (!c || !k || !h || !cb) return false;
    uint64_t hash = dc_cache_core_hash_key(&c->core, k);
    h->op_count++; h->tls_epoch = CORE_INV_EPOCH(&c->core);
    dc_cache_set_t *set = &c->core.table.sets[dc_set_table_index(&c->core.table, hash)];
    dc_backoff_t bo; dc_backoff_init(&bo);
    uint8_t sbuf[256], *ebuf = tmp_buf(c->core.entry_stride, sbuf, sizeof(sbuf));
    if (!ebuf) return false;
    bool res = false;
    for (int att = 0; att < 1024; att++) {
        slot_hit_t sh;
        dc_qsbr_guard_t g = dc_qsbr_pin(&h->participant);
        bool found = core_find_slot(&c->core, set, hash, k, &g, &sh);
        if (found) {
            entry_hdr_t hdr = { hash, &c->core }; memcpy(ebuf, &hdr, sizeof(hdr));
            memcpy(ebuf + CORE_KOFF, k, c->core.key_size);
            cb(sh.e + c->core.val_off, ebuf + c->core.val_off, ctx);
        }
        dc_qsbr_unpin(&g);
        if (found) {
            dc_slot_handle_t nh;
            if (!core_alloc_entry(&c->core, ebuf, &c->domain, &h->pool, &nh)) {
                drop_val_if(&c->core, ebuf + c->core.val_off); break;
            }
            if (core_install_slot(&c->core, set, sh.w, sh.raw, 0ULL, hash, 0u, 0u, 3, nh, &c->domain, &h->pool, h->stats_buf)) {
                if (out) copy_val(&c->core, out, ebuf + c->core.val_off);
                res = true; break;
            }
            (void)dc_tagged_slab_retire_pooled(&c->core.slab, nh, &c->domain, &h->pool);
        } else if (!sh.saw) break;
        dc_backoff_snooze(&bo);
        if (att >= 64) sched_yield();
    }
    size_t idx = 0;
    if (res) tls_put(h, hash, CORE_SET_VER(&c->core, hash), k, ebuf + c->core.val_off, true);
    else if (tls_hit(h, hash, k, &idx)) tls_drop_slot(h, idx);
    maybe_reclaim_on_write(c, h); maybe_flush_counters(h);
    if (ebuf != sbuf) free(ebuf);
    return res;
}

size_t dc_cache_reclaim_step(dc_cache_t *c, size_t budget) {
    if (!c) return 0;
    bool exp = false;
    if (!DC_CAS_AR(&c->reclaim_lock, &exp, true)) return 0;
    (void)dc_qsbr_advance_epoch(&c->domain);
    size_t r = dc_cache_core_reclaim_step(&c->core, &c->domain, budget);
    DC_ST_REL(&c->reclaim_lock, false);
    return r;
}

dc_cache_stats_t dc_cache_stats(const dc_cache_t *c) {
    dc_cache_stats_t s = { 0 };
    if (!c) return s;
    s = dc_cache_core_stats(&c->core);
    for (size_t i = 0; i < c->max_threads; i++)
        for (int j = 0; j < 7; j++) s.v[j] += DC_LD_RLX(&c->shards[i].v[j]);
    return s;
}

uint64_t dc_tls_handle_hits(const dc_tls_handle_t *h) {
    return h ? (DC_LD_RLX(&h->cache->shards[h->participant.idx].v[0]) + h->stats_buf[0]) : 0ULL;
}
void dc_tls_handle_flush_stats(dc_tls_handle_t *h) { if (h) flush_handle_counters(h); }
