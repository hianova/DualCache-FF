#include "dc_prim.h"

/* =========================================================================
 * 1. QSBR Domain, Participant, Collector
 * ========================================================================= */
void dc_qsbr_domain_init(dc_qsbr_domain_t *d, size_t max_threads) {
    if (!d) return;
    if (max_threads == 0 || max_threads > DC_QSBR_MAX_THREADS) max_threads = DC_QSBR_MAX_THREADS;
    memset(d, 0, sizeof(*d));
    atomic_init(&d->global_epoch, DC_QSBR_EPOCH_INITIAL);
    d->max_threads = max_threads;
}

bool dc_qsbr_register(dc_qsbr_domain_t *d, dc_qsbr_participant_t *out) {
    if (!d || !out) return false;
    for (size_t i = 0; i < d->max_threads; i++) {
        uint64_t exp = DC_QSBR_EPOCH_OFFLINE;
        if (DC_CAS_AR(&d->slots[i].epoch, &exp, DC_QSBR_EPOCH_QUIESCENT)) {
            atomic_fetch_or_explicit(&d->active_mask, 1ULL << i, memory_order_seq_cst);
            *out = (dc_qsbr_participant_t){ d, (uint32_t)i, true };
            return true;
        }
    }
    *out = (dc_qsbr_participant_t){ NULL, 0u, false };
    return false;
}

void dc_qsbr_unregister(dc_qsbr_participant_t *p) {
    if (!p || !p->registered || !p->domain) return;
    atomic_fetch_and_explicit(&p->domain->active_mask, ~(1ULL << p->idx), memory_order_seq_cst);
    DC_ST_REL(&p->domain->slots[p->idx].epoch, DC_QSBR_EPOCH_OFFLINE);
    p->registered = false; p->domain = NULL;
}

uint64_t dc_qsbr_advance_epoch(dc_qsbr_domain_t *d) { return d ? (DC_ADD_SC(&d->global_epoch, 1ULL) + 1ULL) : 0ULL; }
uint64_t dc_qsbr_current_epoch(const dc_qsbr_domain_t *d) { return d ? DC_LD_SC(&d->global_epoch) : 0ULL; }

uint64_t dc_qsbr_min_active_epoch(const dc_qsbr_domain_t *d) {
    if (!d) return 0ULL;
    atomic_thread_fence(memory_order_seq_cst);
    uint64_t cur = DC_LD_SC(&d->global_epoch);
    uint64_t min_p = (cur < UINT64_MAX) ? (cur + 1ULL) : UINT64_MAX;
    for (uint64_t mask = DC_LD_SC(&d->active_mask); mask; mask &= mask - 1ULL) {
        uint64_t e = DC_LD_SC(&d->slots[__builtin_ctzll(mask)].epoch);
        if (e >= DC_QSBR_EPOCH_INITIAL && e < min_p) min_p = e;
    }
    return min_p;
}

bool dc_qsbr_collector_init(dc_qsbr_collector_t *c, size_t max_threads) {
    if (!c) return false;
    memset(c, 0, sizeof(*c));
    dc_qsbr_domain_init(&c->domain, max_threads);
    dc_spin_mutex_init(&c->lock);
    return true;
}

void dc_qsbr_collector_destroy(dc_qsbr_collector_t *c) {
    if (!c) return;
    dc_spin_mutex_lock(&c->lock);
    for (size_t i = 0; i < c->len; i++) if (c->items[i].ptr && c->items[i].drop_fn) c->items[i].drop_fn(c->items[i].ptr);
    free(c->items); c->items = NULL; c->len = c->cap = 0;
    dc_spin_mutex_unlock(&c->lock);
}

bool dc_qsbr_collector_retire(dc_qsbr_collector_t *c, void *ptr, dc_drop_fn drop_fn) {
    if (!c || !ptr) return false;
    uint64_t ep = dc_qsbr_current_epoch(&c->domain);
    dc_spin_mutex_lock(&c->lock);
    if (c->len == c->cap) {
        size_t nc = c->cap ? c->cap * 2u : 16u;
        dc_retired_item_t *nb = (dc_retired_item_t *)realloc(c->items, nc * sizeof(*nb));
        if (!nb) { dc_spin_mutex_unlock(&c->lock); return false; }
        c->items = nb; c->cap = nc;
    }
    c->items[c->len++] = (dc_retired_item_t){ ptr, drop_fn, ep };
    dc_spin_mutex_unlock(&c->lock);
    return true;
}

size_t dc_qsbr_collector_collect(dc_qsbr_collector_t *c) {
    if (!c) return 0;
    (void)dc_qsbr_advance_epoch(&c->domain);
    uint64_t safe = dc_qsbr_min_active_epoch(&c->domain);
    dc_spin_mutex_lock(&c->lock);
    size_t reclaimed = 0;
    for (size_t i = 0; i < c->len; ) {
        if (c->items[i].epoch < safe) {
            dc_retired_item_t it = c->items[i];
            c->items[i] = c->items[--c->len];
            dc_spin_mutex_unlock(&c->lock);
            if (it.ptr && it.drop_fn) it.drop_fn(it.ptr);
            reclaimed++;
            dc_spin_mutex_lock(&c->lock);
        } else i++;
    }
    dc_spin_mutex_unlock(&c->lock);
    return reclaimed;
}

/* =========================================================================
 * 2. ABA-Tagged Slab & LocalSlabPool
 * ========================================================================= */
#define SLAB_ST_FREE 0ULL
#define SLAB_ST_LIVE 1ULL
#define SLAB_ST_RETIRED 2ULL
#define SLAB_ST_POOLED_RETIRED 3ULL

static inline uint64_t pack_state(uint32_t g, uint64_t st) { return ((uint64_t)g << 2) | (st & 3ULL); }
static inline uint32_t unpack_gen(uint64_t st) { return (uint32_t)(st >> 2); }
static inline uint64_t pack_head(uint32_t aba, uint32_t idx) { return ((uint64_t)aba << 32) | idx; }

bool dc_tagged_slab_init(
    dc_tagged_slab_t *slab, size_t capacity, size_t elem_size, dc_drop_fn drop_elem) {
    if (!slab || capacity == 0 || capacity >= DC_SLOT_SENTINEL_IDX || elem_size == 0) return false;
    memset(slab, 0, sizeof(*slab));
    slab->meta = (dc_slab_slot_meta_t *)calloc(capacity, sizeof(*slab->meta));
    slab->storage = (uint8_t *)calloc(capacity, elem_size);
    if (!slab->meta || !slab->storage) { free(slab->meta); free(slab->storage); return false; }
    atomic_init(&slab->free_head, pack_head(0, DC_SLOT_SENTINEL_IDX));
    slab->capacity = capacity; slab->elem_size = elem_size; slab->drop_elem = drop_elem;
    return true;
}

void dc_tagged_slab_destroy(dc_tagged_slab_t *slab) {
    if (!slab) return;
    if (slab->meta && slab->storage && slab->drop_elem) {
        size_t hw = dc_tagged_slab_high_water(slab);
        for (size_t i = 0; i < hw; i++)
            if ((DC_LD_RLX(&slab->meta[i].state) & 3ULL) != SLAB_ST_FREE) slab->drop_elem(slab->storage + i * slab->elem_size);
    }
    free(slab->meta); free(slab->storage); memset(slab, 0, sizeof(*slab));
}

size_t dc_tagged_slab_high_water(const dc_tagged_slab_t *slab) {
    if (!slab) return 0;
    size_t hw = (size_t)DC_LD_ACQ(&slab->bump);
    return hw < slab->capacity ? hw : slab->capacity;
}

static bool slab_pop_free(dc_tagged_slab_t *slab, uint32_t *out) {
    for (uint64_t head = DC_LD_ACQ(&slab->free_head); (uint32_t)head != DC_SLOT_SENTINEL_IDX; ) {
        uint32_t idx = (uint32_t)head, nxt = DC_LD_RLX(&slab->meta[idx].next_free);
        if (DC_WCAS_AR(&slab->free_head, &head, pack_head((uint32_t)(head >> 32) + 1u, nxt))) { *out = idx; return true; }
    }
    return false;
}

static void slab_push_free(dc_tagged_slab_t *slab, uint32_t idx) {
    uint64_t head = DC_LD_ACQ(&slab->free_head);
    do { DC_ST_RLX(&slab->meta[idx].next_free, (uint32_t)head); }
    while (!atomic_compare_exchange_weak_explicit(
        &slab->free_head, &head, pack_head((uint32_t)(head >> 32) + 1u, idx),
        memory_order_release, memory_order_acquire));
}

static dc_slot_handle_t slab_commit(dc_tagged_slab_t *slab, uint32_t idx, const void *elem) {
    dc_slab_slot_meta_t *m = &slab->meta[idx];
    uint32_t ng = unpack_gen(DC_LD_ACQ(&m->state)) + 1u;
    DC_ST_RLX(&m->retired_epoch, UINT64_MAX);
    memcpy(slab->storage + (size_t)idx * slab->elem_size, elem, slab->elem_size);
    DC_ST_REL(&m->state, pack_state(ng, SLAB_ST_LIVE));
    return (dc_slot_handle_t){ idx, ng };
}

static bool slab_take_slot(dc_tagged_slab_t *slab, dc_local_slab_pool_t *pool, size_t max_chunk, uint32_t *out) {
    uint32_t idx = 0, extra = 0;
    if (slab_pop_free(slab, &idx)) {
        if (pool) for (size_t i = 1; i < max_chunk && pool->free_len < DC_SLAB_BATCH_CAP && slab_pop_free(slab, &extra); i++)
            pool->free_indices[pool->free_len++] = extra;
        *out = idx; return true;
    }
    size_t fcap = pool ? (DC_SLAB_BATCH_CAP - pool->free_len) : 0u;
    for (uint32_t cur = DC_LD_RLX(&slab->bump); (size_t)cur < slab->capacity; ) {
        size_t avail = slab->capacity - (size_t)cur, take = (pool && max_chunk) ? max_chunk : 1u;
        if (take > avail) take = avail;
        if (take > fcap + 1u) take = fcap + 1u;
        if (atomic_compare_exchange_weak_explicit(&slab->bump, &cur, cur + (uint32_t)take,
                                                  memory_order_acq_rel, memory_order_relaxed)) {
            for (size_t off = 1; off < take; off++) pool->free_indices[pool->free_len++] = cur + (uint32_t)off;
            *out = cur; return true;
        }
    }
    return false;
}

static dc_retired_entry_t ring_pop(dc_local_slab_pool_t *p) {
    dc_retired_entry_t e = p->retired_buf[p->retired_head];
    p->retired_head = (p->retired_head + 1u) % DC_SLAB_RING_CAP; p->retired_len--;
    return e;
}

static void spill_retired(dc_tagged_slab_t *slab, dc_retired_entry_t it) {
    DC_ST_REL(&slab->meta[it.idx].retired_epoch, it.epoch);
    DC_ST_REL(&slab->meta[it.idx].state, pack_state(it.gen_num, SLAB_ST_RETIRED));
}

static void slab_drop_free(dc_tagged_slab_t *s, uint32_t idx, dc_local_slab_pool_t *pool) {
    if (s->drop_elem) s->drop_elem(s->storage + (size_t)idx * s->elem_size);
    size_t max_free = (s->capacity < 1024u) ? 4u : DC_SLAB_BATCH_CAP;
    if (pool && pool->free_len < max_free) pool->free_indices[pool->free_len++] = idx;
    else slab_push_free(s, idx);
}

size_t dc_tagged_slab_drain_retired_pooled(
    dc_tagged_slab_t *slab, dc_qsbr_domain_t *dom, dc_local_slab_pool_t *pool) {
    if (!slab || !dom || !pool || !pool->retired_len) return 0;
    uint64_t safe = dc_qsbr_min_active_epoch(dom);
    size_t rec = 0;
    while (pool->retired_len > 0 && pool->retired_buf[pool->retired_head].epoch < safe) {
        dc_retired_entry_t it = ring_pop(pool);
        DC_ST_REL(&slab->meta[it.idx].state, pack_state(it.gen_num + 1u, SLAB_ST_FREE));
        slab_drop_free(slab, it.idx, pool);
        rec++;
    }
    return rec;
}

bool dc_tagged_slab_alloc_pooled(
    dc_tagged_slab_t *slab, const void *elem, dc_qsbr_domain_t *dom,
    dc_local_slab_pool_t *pool, dc_slot_handle_t *out) {
    if (!slab || !elem || !out) return false;
    uint32_t idx = 0;
    if (!pool) {
        if (!slab_take_slot(slab, NULL, 1u, &idx)) return false;
        *out = slab_commit(slab, idx, elem); return true;
    }
    if (!dom) return false;
    for (int phase = 0; phase < 3; phase++) {
        if (phase == 1 && slab_take_slot(slab, pool, slab->capacity >= 1024u ? 32u : 4u, &idx)) {
            *out = slab_commit(slab, idx, elem); return true;
        }
        if (phase == 2) { if (!pool->retired_len) break; (void)dc_qsbr_advance_epoch(dom); }
        if (!pool->free_len) (void)dc_tagged_slab_drain_retired_pooled(slab, dom, pool);
        if (pool->free_len > 0) { *out = slab_commit(slab, pool->free_indices[--pool->free_len], elem); return true; }
    }
    return false;
}

const void *dc_tagged_slab_get(
    dc_tagged_slab_t *slab, dc_slot_handle_t h, const dc_qsbr_guard_t *g) {
    if (!slab || !g || !g->domain || (size_t)h.index >= slab->capacity) return NULL;
    uint64_t st = DC_LD_ACQ(&slab->meta[h.index].state);
    return ((st & 3ULL) == SLAB_ST_LIVE && unpack_gen(st) == h.generation) ? (slab->storage + (size_t)h.index * slab->elem_size) : NULL;
}

bool dc_tagged_slab_retire_pooled(
    dc_tagged_slab_t *slab, dc_slot_handle_t h, dc_qsbr_domain_t *dom, dc_local_slab_pool_t *pool) {
    if (!slab || !dom || (size_t)h.index >= slab->capacity) return false;
    dc_slab_slot_meta_t *m = &slab->meta[h.index];
    uint64_t exp = pack_state(h.generation, SLAB_ST_LIVE);
    if (!DC_CAS_SC(&m->state, &exp, pack_state(h.generation, pool ? SLAB_ST_POOLED_RETIRED : SLAB_ST_RETIRED))) return false;
    uint64_t ep = dc_qsbr_current_epoch(dom);
    if (!pool) { DC_ST_REL(&m->retired_epoch, ep); return true; }
    size_t max_ring = (slab->capacity < 1024u) ? 8u : DC_SLAB_RING_CAP;
    for (int t = 0; t < 2 && pool->retired_len >= max_ring; t++) {
        if (t) (void)dc_qsbr_advance_epoch(dom);
        (void)dc_tagged_slab_drain_retired_pooled(slab, dom, pool);
    }
    if (pool->retired_len >= max_ring) spill_retired(slab, ring_pop(pool));
    pool->retired_buf[(pool->retired_head + pool->retired_len) % DC_SLAB_RING_CAP] =
        (dc_retired_entry_t){ h.index, h.generation, ep };
    pool->retired_len++;
    return true;
}

void dc_tagged_slab_drain_pool_on_drop(dc_tagged_slab_t *slab, dc_local_slab_pool_t *pool) {
    if (!slab || !pool) return;
    while (pool->free_len > 0) slab_push_free(slab, pool->free_indices[--pool->free_len]);
    while (pool->retired_len > 0) spill_retired(slab, ring_pop(pool));
}

size_t dc_tagged_slab_reclaim_scan(
    dc_tagged_slab_t *slab, dc_qsbr_domain_t *dom, size_t start_idx, size_t budget, size_t *out_next) {
    if (!slab || !dom || !budget) { if (out_next) *out_next = 0; return 0; }
    size_t limit = dc_tagged_slab_high_water(slab);
    if (!limit) { if (out_next) *out_next = 0; return 0; }
    uint64_t safe = dc_qsbr_min_active_epoch(dom);
    size_t steps = budget < limit ? budget : limit, cursor = start_idx % limit, rec = 0;
    for (size_t i = 0; i < steps; i++, cursor = (cursor + 1u == limit ? 0u : cursor + 1u)) {
        dc_slab_slot_meta_t *m = &slab->meta[cursor];
        uint64_t st = DC_LD_ACQ(&m->state);
        if ((st & 3ULL) == SLAB_ST_RETIRED && DC_LD_ACQ(&m->retired_epoch) < safe &&
            DC_CAS_AR(&m->state, &st, pack_state(unpack_gen(st) + 1u, SLAB_ST_FREE))) {
            slab_drop_free(slab, (uint32_t)cursor, NULL);
            rec++;
        }
    }
    if (out_next) *out_next = cursor;
    return rec;
}

/* =========================================================================
 * 3. Wait-Free MPSC BoundedQueue
 * ========================================================================= */
#define BQ_EMPTY 0u
#define BQ_WRITING 1u
#define BQ_READY 2u

bool dc_bounded_queue_init(
    dc_bounded_queue_t *q, size_t cap, size_t elem_size, dc_drop_fn drop_elem) {
    if (!q || !cap || (cap & (cap - 1u)) || !elem_size) return false;
    memset(q, 0, sizeof(*q));
    q->states = (atomic_uchar *)calloc(cap, sizeof(atomic_uchar));
    q->data = (uint8_t *)calloc(cap, elem_size);
    if (!q->states || !q->data) { free(q->states); free(q->data); return false; }
    q->capacity = cap; q->elem_size = elem_size; q->drop_elem = drop_elem;
    return true;
}

void dc_bounded_queue_destroy(dc_bounded_queue_t *q) {
    if (!q) return;
    if (q->states && q->data && q->drop_elem) {
        size_t h = DC_LD_RLX(&q->head);
        for (size_t i = 0; i < q->capacity; i++) {
            size_t idx = (h + i) & (q->capacity - 1u);
            if (DC_LD_ACQ(&q->states[idx]) == BQ_READY) q->drop_elem(q->data + idx * q->elem_size);
        }
    }
    free(q->states); free(q->data); memset(q, 0, sizeof(*q));
}

bool dc_bounded_queue_push(dc_bounded_queue_t *q, const void *item) {
    if (!q || !item || !q->capacity) return false;
    size_t mask = q->capacity - 1u, tail = DC_LD_RLX(&q->tail);
    for (;;) {
        if (tail - DC_LD_ACQ(&q->head) >= q->capacity) return false;
        size_t idx = tail & mask;
        if (DC_LD_ACQ(&q->states[idx]) != BQ_EMPTY) { dc_cpu_relax(); tail = DC_LD_RLX(&q->tail); continue; }
        if (atomic_compare_exchange_weak_explicit(&q->tail, &tail, tail + 1u, memory_order_acq_rel, memory_order_relaxed)) {
            for (unsigned char exp = BQ_EMPTY; !atomic_compare_exchange_weak_explicit(
                     &q->states[idx], &exp, BQ_WRITING, memory_order_acquire, memory_order_relaxed); exp = BQ_EMPTY)
                dc_cpu_relax();
            memcpy(q->data + idx * q->elem_size, item, q->elem_size);
            DC_ST_REL(&q->states[idx], BQ_READY);
            return true;
        }
    }
}

bool dc_bounded_queue_pop(dc_bounded_queue_t *q, void *out_item) {
    if (!q || !out_item || !q->capacity) return false;
    size_t idx = DC_LD_RLX(&q->head) & (q->capacity - 1u);
    if (DC_LD_ACQ(&q->states[idx]) != BQ_READY) return false;
    memcpy(out_item, q->data + idx * q->elem_size, q->elem_size);
    DC_ST_REL(&q->states[idx], BQ_EMPTY); DC_ADD_RLX(&q->head, 1u);
    return true;
}

/* =========================================================================
 * 4. Masked SIMD Columnar Kernels (ARM64 NEON + Portable Scalar)
 * ========================================================================= */
static inline size_t simd_len(size_t clen, size_t vw) {
    size_t cap = (vw > SIZE_MAX / 64u) ? SIZE_MAX : (vw * 64u);
    return clen < cap ? clen : cap;
}

#if DC_HAS_NEON
static inline uint32x4_t neon_cmp_u32(uint32x4_t v, uint32x4_t t, dc_cmp_op_t op) {
    switch (op) {
    case DC_CMP_GT: return vcgtq_u32(v, t);
    case DC_CMP_GE: return vcgeq_u32(v, t);
    case DC_CMP_LT: return vcltq_u32(v, t);
    case DC_CMP_LE: return vcleq_u32(v, t);
    default: return vceqq_u32(v, t);
    }
}
#endif

uint64_t dc_simd_cmp_u32(
    const uint32_t *col, size_t col_len, const uint64_t *valid, size_t valid_words,
    dc_cmp_op_t op, uint32_t threshold, int mode, uint32_t *out, size_t out_cap, bool force_scalar) {
    if (!col || !valid || (mode >= 2 && !out)) return 0;
    size_t n = simd_len(col_len, valid_words), start = 0;
    uint64_t acc = 0;
    bool is_mm = (mode >= 3), is_max = (mode == 4), has_any = false;
    uint32_t best = is_max ? 0u : UINT32_MAX;
#if DC_HAS_NEON
    if (!force_scalar) {
        size_t fw = n / 64u;
        static const uint32_t weights[4] = { 1u, 2u, 4u, 8u };
        uint32x4_t tv = vdupq_n_u32(threshold), wv = vld1q_u32(weights), vacc = vdupq_n_u32(best);
        uint64_t any = 0ULL;
        for (size_t w = 0; w < fw && (mode != 2 || acc < out_cap); w++) {
            uint64_t word = valid[w], nib = word;
            any |= word; if (!word) continue;
            for (size_t c = 0; c < 16u && (mode != 2 || acc < out_cap); c++, nib >>= 4) {
                uint32_t m4 = (uint32_t)(nib & 0xFULL);
                if (!m4) continue;
                size_t cbase = w * 64u + c * 4u;
                uint32x4_t v = vld1q_u32(col + cbase), lm = vtstq_u32(vdupq_n_u32(m4), wv);
                if (is_mm) { vacc = is_max ? vmaxq_u32(vacc, vandq_u32(v, lm)) : vminq_u32(vacc, vornq_u32(v, lm)); continue; }
                uint32x4_t m = neon_cmp_u32(v, tv, op);
                if (mode == 1) acc += vaddlvq_u32(vandq_u32(v, vandq_u32(m, lm)));
                else {
                    uint32_t packed = vaddvq_u32(vandq_u32(m, wv)) & m4;
                    if (mode == 0) acc += (uint64_t)__builtin_popcount(packed);
                    else while (packed && acc < out_cap) { out[acc++] = (uint32_t)(cbase + (size_t)__builtin_ctz(packed)); packed &= packed - 1u; }
                }
            }
        }
        if (is_mm && any) { best = is_max ? vmaxvq_u32(vacc) : vminvq_u32(vacc); has_any = true; }
        start = fw * 64u;
    }
#else
    (void)force_scalar;
#endif
    for (size_t i = start; i < n; i++) {
        if (!((valid[i >> 6] >> (i & 63u)) & 1ULL)) continue;
        if (is_mm) {
            if (!has_any || (is_max ? (col[i] > best) : (col[i] < best))) { best = col[i]; has_any = true; }
        } else if (dc_cmp_eval_u32(op, col[i], threshold)) {
            if (mode == 0) acc++;
            else if (mode == 1) acc += (uint64_t)col[i];
            else if (acc < out_cap) out[acc++] = (uint32_t)i;
            else break;
        }
    }
    if (is_mm) { if (has_any) *out = best; return has_any ? 1ULL : 0ULL; }
    return acc;
}

size_t dc_simd_count_valid_u32(
    const uint32_t *col, size_t col_len, const uint64_t *valid, size_t valid_words) {
    if (!valid) return 0;
    (void)col;
    size_t n = simd_len(col_len, valid_words), fw = n / 64u, count = 0;
    for (size_t w = 0; w < fw; w++) count += (size_t)__builtin_popcountll(valid[w]);
    if (n & 63u) count += (size_t)__builtin_popcountll(valid[fw] & ((1ULL << (n & 63u)) - 1ULL));
    return count;
}
