#include "dualcache.h"

#define WHEEL_NONE UINT32_MAX
#define TIER_FREE 0u
#define TIER_L0   1u
#define TIER_L1   2u
#define TIER_OVF  3u
#define W_L0_MASK(w) ((w)->l0_size - 1u)
#define W_L1_MASK(w) ((w)->l1_size - 1u)
#define W_HORIZON(w) ((uint64_t)(w)->l0_size * (uint64_t)(w)->l1_size)

static inline uint32_t next_gen(uint32_t g) { return (g + 1u) ? (g + 1u) : 1u; }

static bool l1_earliest(uint64_t bm, size_t cur, size_t len, size_t *out) {
    if (!bm) return false;
    uint32_t sh = (uint32_t)(cur + 1u);
    uint64_t hi = (sh < 64u) ? (bm >> sh) : 0ULL;
    *out = hi ? (1u + (size_t)__builtin_ctzll(hi)) : ((len - cur) + (size_t)__builtin_ctzll(bm));
    return true;
}

static void list_op(dc_wheel_slot_meta_t *m, dc_wheel_bucket_t *b, uint32_t idx, bool push) {
    if (push) {
        uint32_t ot = b->tail; m[idx].prev = ot; m[idx].next = WHEEL_NONE;
        if (ot != WHEEL_NONE) m[ot].next = idx; else b->head = idx;
        b->tail = idx;
    } else {
        uint32_t p = m[idx].prev, n = m[idx].next;
        if (p != WHEEL_NONE) m[p].next = n; else b->head = n;
        if (n != WHEEL_NONE) m[n].prev = p; else b->tail = p;
        m[idx].prev = m[idx].next = WHEEL_NONE;
    }
}

bool dc_timer_wheel_init(
    dc_timer_wheel_t *w, size_t l0_b, size_t l1_b, size_t fixed_cap,
    size_t pay_sz, dc_elem_drop_fn drop_fn, void *ctx) {
    if (!w || !pay_sz) return false;
    l0_b = l0_b ? l0_b : DC_DEFAULT_L0_BUCKETS;
    l1_b = l1_b ? l1_b : DC_DEFAULT_L1_BUCKETS;
    if ((l0_b & (l0_b - 1u)) || l0_b > 64u || (l1_b & (l1_b - 1u)) || l1_b > 64u) return false;
    memset(w, 0, sizeof(*w));
    w->l0_size = l0_b; w->l1_size = l1_b; w->l0_bits = (uint32_t)__builtin_ctzll((unsigned long long)l0_b);
    w->fixed_cap = fixed_cap; w->payload_size = pay_sz; w->payload_drop_fn = drop_fn; w->user_ctx = ctx;
    w->free_head = WHEEL_NONE;
    memset(w->l0, 0xFF, sizeof(w->l0)); memset(w->l1, 0xFF, sizeof(w->l1));
    if (fixed_cap) {
        dc_wheel_slot_meta_t *meta = (dc_wheel_slot_meta_t *)calloc(fixed_cap, sizeof(*meta));
        uint8_t *payloads = (uint8_t *)calloc(fixed_cap, pay_sz);
        if (!meta || !payloads) { free(meta); free(payloads); return false; }
        for (size_t i = 0; i < fixed_cap; i++) meta[i] = (dc_wheel_slot_meta_t){ 0ULL, 1u, WHEEL_NONE, WHEEL_NONE, TIER_FREE, 0u };
        w->slots_cap = fixed_cap;
        w->meta = meta;
        w->payloads = payloads;
    }
    return true;
}

void dc_timer_wheel_destroy(dc_timer_wheel_t *w) {
    if (w) { dc_timer_wheel_clear(w); free(w->overflow); free(w->meta); free(w->payloads); memset(w, 0, sizeof(*w)); }
}

static void wheel_free_slot(dc_timer_wheel_t *w, uint32_t idx, bool drop_p) {
    if (drop_p && w->payload_drop_fn) w->payload_drop_fn(w->payloads + (size_t)idx * w->payload_size, w->payload_size, w->user_ctx);
    w->meta[idx].generation = next_gen(w->meta[idx].generation); w->meta[idx].tier = TIER_FREE;
    w->meta[idx].prev = WHEEL_NONE; w->meta[idx].next = w->free_head; w->free_head = idx;
}

static size_t ovf_find(const dc_timer_wheel_t *w, uint64_t dl, bool *found) {
    size_t lo = 0, hi = w->overflow_len;
    while (lo < hi) { size_t m = lo + (hi - lo) / 2u; if (w->overflow[m].deadline < dl) lo = m + 1u; else hi = m; }
    *found = (lo < w->overflow_len && w->overflow[lo].deadline == dl);
    return lo;
}

static void ovf_erase0(dc_timer_wheel_t *w, size_t pos) {
    if (pos + 1u < w->overflow_len) memmove(&w->overflow[pos], &w->overflow[pos + 1u], (w->overflow_len - pos - 1u) * sizeof(*w->overflow));
    w->overflow_len--;
}

static bool insert_tier(dc_timer_wheel_t *w, uint32_t idx, uint64_t dl) {
    uint64_t ce = w->current_tick >> w->l0_bits, te = dl >> w->l0_bits;
    if (!w->fixed_cap && (dl < w->current_tick || (dl - w->current_tick) > W_HORIZON(w) || (te - ce) > (uint64_t)w->l1_size)) {
        bool found = false; size_t pos = ovf_find(w, dl, &found);
        if (!found) {
            if (w->overflow_len == w->overflow_cap) {
                size_t nc = w->overflow_cap ? w->overflow_cap * 2u : 16u;
                dc_overflow_bucket_t *nb = (dc_overflow_bucket_t *)realloc(w->overflow, nc * sizeof(*nb));
                if (!nb) return false;
                w->overflow = nb; w->overflow_cap = nc;
            }
            if (pos < w->overflow_len) memmove(&w->overflow[pos + 1u], &w->overflow[pos], (w->overflow_len - pos) * sizeof(*w->overflow));
            w->overflow[pos] = (dc_overflow_bucket_t){ dl, { WHEEL_NONE, WHEEL_NONE } }; w->overflow_len++;
        }
        list_op(w->meta, &w->overflow[pos].b, idx, true);
        w->meta[idx].tier = TIER_OVF; return true;
    }
    bool is_l0 = (te == ce);
    size_t b = is_l0 ? ((size_t)dl & W_L0_MASK(w)) : ((size_t)te & W_L1_MASK(w));
    list_op(w->meta, is_l0 ? &w->l0[b] : &w->l1[b], idx, true);
    w->meta[idx].tier = is_l0 ? TIER_L0 : TIER_L1; w->meta[idx].bucket_idx = (uint8_t)b;
    *(is_l0 ? &w->l0_bitmap : &w->l1_bitmap) |= (1ULL << b);
    return true;
}

bool dc_timer_wheel_schedule_at(dc_timer_wheel_t *w, uint64_t dl, const void *payload, dc_wheel_token_t *out) {
    if (!w || !payload) return false;
    uint32_t idx;
    if (w->free_head != WHEEL_NONE) { idx = w->free_head; w->free_head = w->meta[idx].next; }
    else {
        if (w->slots_used == w->slots_cap) {
            if (w->fixed_cap) return false;
            size_t nc = w->slots_cap ? w->slots_cap * 2u : 64u;
            dc_wheel_slot_meta_t *nm = (dc_wheel_slot_meta_t *)realloc(w->meta, nc * sizeof(*nm));
            if (!nm) return false;
            w->meta = nm;
            uint8_t *np = (uint8_t *)realloc(w->payloads, nc * w->payload_size);
            if (!np) return false;
            w->payloads = np;
            for (size_t i = w->slots_cap; i < nc; i++) w->meta[i] = (dc_wheel_slot_meta_t){ 0ULL, 1u, WHEEL_NONE, WHEEL_NONE, TIER_FREE, 0u };
            w->slots_cap = nc;
        }
        idx = (uint32_t)w->slots_used++;
    }
    w->meta[idx].deadline = dl; w->meta[idx].prev = w->meta[idx].next = WHEEL_NONE;
    memcpy(w->payloads + (size_t)idx * w->payload_size, payload, w->payload_size);
    if (!insert_tier(w, idx, dl)) { wheel_free_slot(w, idx, false); return false; }
    w->len++;
    if (out) *out = (dc_wheel_token_t){ idx, w->meta[idx].generation };
    return true;
}

bool dc_timer_wheel_schedule(dc_timer_wheel_t *w, uint64_t ttl, const void *payload, dc_wheel_token_t *out) {
    if (!w || !payload || (w->fixed_cap && (ttl > W_HORIZON(w) || w->current_tick > UINT64_MAX - ttl))) return false;
    return dc_timer_wheel_schedule_at(w, (w->current_tick > UINT64_MAX - ttl) ? UINT64_MAX : (w->current_tick + ttl), payload, out);
}

bool dc_timer_wheel_is_active(const dc_timer_wheel_t *w, dc_wheel_token_t tok) {
    if (!w || (size_t)tok.slot >= w->slots_used) return false;
    const dc_wheel_slot_meta_t *m = &w->meta[tok.slot];
    return dc_is_token_generation_live(tok.generation, m->generation, m->tier != TIER_FREE);
}

bool dc_timer_wheel_cancel(dc_timer_wheel_t *w, dc_wheel_token_t tok) {
    if (!dc_timer_wheel_is_active(w, tok)) return false;
    uint32_t idx = tok.slot; uint8_t tier = w->meta[idx].tier;
    uint64_t dl = w->meta[idx].deadline; size_t b = w->meta[idx].bucket_idx;
    if (tier == TIER_OVF) {
        bool found = false; size_t pos = ovf_find(w, dl, &found);
        if (!found) return false;
        list_op(w->meta, &w->overflow[pos].b, idx, false);
        if (w->overflow[pos].b.head == WHEEL_NONE) ovf_erase0(w, pos);
    } else {
        dc_wheel_bucket_t *bk = (tier == TIER_L0) ? &w->l0[b] : &w->l1[b];
        list_op(w->meta, bk, idx, false);
        if (bk->head == WHEEL_NONE) *(tier == TIER_L0 ? &w->l0_bitmap : &w->l1_bitmap) &= ~(1ULL << b);
    }
    wheel_free_slot(w, idx, true); w->len--;
    return true;
}

bool dc_timer_wheel_next_deadline_tick(const dc_timer_wheel_t *w, uint64_t *out) {
    if (!w || !w->len) return false;
    uint64_t min_dl = w->overflow_len ? w->overflow[0].deadline : UINT64_MAX, ce = w->current_tick >> w->l0_bits;
    uint64_t l0_m = w->l0_bitmap & (~0ULL << ((size_t)w->current_tick & W_L0_MASK(w)));
    if (l0_m) { uint64_t d0 = (ce << w->l0_bits) | (uint64_t)__builtin_ctzll(l0_m); if (d0 < min_dl) min_dl = d0; }
    else {
        size_t cl1 = (size_t)ce & W_L1_MASK(w), d = 0;
        if (l1_earliest(w->l1_bitmap, cl1, w->l1_size, &d))
            for (uint32_t c = w->l1[(cl1 + d) & W_L1_MASK(w)].head; c != WHEEL_NONE; c = w->meta[c].next)
                if (w->meta[c].deadline < min_dl) min_dl = w->meta[c].deadline;
    }
    if (out) *out = min_dl;
    return true;
}

static size_t fire_chain(dc_timer_wheel_t *w, uint32_t cur, dc_timer_expire_cb cb, void *ctx) {
    size_t n = 0;
    for (uint32_t idx; cur != WHEEL_NONE; n++) {
        idx = cur; cur = w->meta[idx].next;
        if (cb) cb((dc_wheel_token_t){ idx, w->meta[idx].generation }, w->payloads + (size_t)idx * w->payload_size, ctx);
        wheel_free_slot(w, idx, !cb); w->len--;
    }
    return n;
}

static size_t drain_ovf(dc_timer_wheel_t *w, uint64_t max_dl, dc_timer_expire_cb cb, void *ctx) {
    size_t n = 0;
    while (w->overflow_len && w->overflow[0].deadline <= max_dl) {
        uint32_t cur = w->overflow[0].b.head; ovf_erase0(w, 0u);
        n += fire_chain(w, cur, cb, ctx);
    }
    return n;
}

static size_t drain_l0(dc_timer_wheel_t *w, uint64_t ep, size_t sl0, size_t el0, dc_timer_expire_cb cb, void *ctx) {
    size_t n = 0;
    for (uint64_t m = w->l0_bitmap & (~0ULL << sl0) & (~0ULL >> (63u - el0)); m; ) {
        size_t b = (size_t)__builtin_ctzll(m); m &= m - 1ULL;
        n += drain_ovf(w, (ep << w->l0_bits) | (uint64_t)b, cb, ctx);
        uint32_t cur = w->l0[b].head; w->l0[b] = (dc_wheel_bucket_t){ WHEEL_NONE, WHEEL_NONE }; w->l0_bitmap &= ~(1ULL << b);
        n += fire_chain(w, cur, cb, ctx);
    }
    return n;
}

size_t dc_timer_wheel_advance_to(dc_timer_wheel_t *w, uint64_t now, dc_timer_expire_cb cb, void *ctx) {
    if (!w || now < w->current_tick) return 0u;
    if (!w->len) { w->current_tick = now; return 0u; }
    size_t fired = 0, l0_m = W_L0_MASK(w);
    uint64_t se = w->current_tick >> w->l0_bits, ne = now >> w->l0_bits;
    size_t sl0 = (size_t)w->current_tick & l0_m, nl0 = (size_t)now & l0_m;
    fired += drain_l0(w, se, sl0, (ne == se) ? nl0 : l0_m, cb, ctx);
    if (ne > se) {
        fired += drain_ovf(w, (se << w->l0_bits) | (uint64_t)l0_m, cb, ctx);
        for (uint64_t ce = se; ce < ne; ) {
            size_t cl1 = (size_t)ce & W_L1_MASK(w), d = 0;
            if (!l1_earliest(w->l1_bitmap, cl1, w->l1_size, &d) || (uint64_t)d > (ne - ce)) break;
            ce += (uint64_t)d;
            size_t l1b = (size_t)ce & W_L1_MASK(w);
            uint32_t cur = w->l1[l1b].head; w->l1[l1b] = (dc_wheel_bucket_t){ WHEEL_NONE, WHEEL_NONE }; w->l1_bitmap &= ~(1ULL << l1b);
            while (cur != WHEEL_NONE) {
                uint32_t idx = cur; cur = w->meta[idx].next;
                size_t b = (size_t)w->meta[idx].deadline & l0_m;
                list_op(w->meta, &w->l0[b], idx, true);
                w->meta[idx].tier = TIER_L0; w->meta[idx].bucket_idx = (uint8_t)b; w->l0_bitmap |= (1ULL << b);
            }
            fired += drain_l0(w, ce, 0u, (ce < ne) ? l0_m : nl0, cb, ctx);
        }
    }
    fired += drain_ovf(w, now, cb, ctx);
    w->current_tick = now;
    while (!w->fixed_cap && w->overflow_len) {
        uint64_t dl = w->overflow[0].deadline;
        if (dl < now || (dl - now) > W_HORIZON(w) || ((dl >> w->l0_bits) - ne) > (uint64_t)w->l1_size) break;
        uint32_t cur = w->overflow[0].b.head; ovf_erase0(w, 0u);
        while (cur != WHEEL_NONE) { uint32_t idx = cur; cur = w->meta[idx].next; (void)insert_tier(w, idx, dl); }
    }
    return fired;
}

void dc_timer_wheel_clear(dc_timer_wheel_t *w) {
    if (!w || !w->len) return;
    for (uint32_t i = 0; i < (uint32_t)w->slots_used; i++) if (w->meta[i].tier != TIER_FREE) wheel_free_slot(w, i, true);
    memset(w->l0, 0xFF, sizeof(w->l0)); memset(w->l1, 0xFF, sizeof(w->l1));
    w->overflow_len = 0u; w->l0_bitmap = w->l1_bitmap = 0ULL; w->len = 0u;
}

/* =========================================================================
 * TtlDualCache
 * ========================================================================= */
typedef struct { uint64_t deadline_tick, generation; dc_wheel_token_t token; } ttl_tail_t;
static inline size_t ttl_voff(const dc_ttl_dual_cache_t *tc) { return (tc->user_val_size + 7u) & ~(size_t)7u; }
static inline size_t ttl_stripe(const dc_ttl_dual_cache_t *tc, const void *k) {
    return (size_t)(dc_cache_core_hash_key(&tc->inner.core, k) & (uint64_t)(DC_TIMER_WRITE_STRIPES - 1u));
}
static inline uint8_t *ttl_buf(size_t sz, uint8_t *sb, size_t ssz) { return (sz <= ssz) ? sb : (uint8_t *)malloc(sz); }

static void ttl_val_clone_ad(void *dst, const void *src, size_t sz, void *ctx) {
    dc_ttl_dual_cache_t *tc = (dc_ttl_dual_cache_t *)ctx;
    if (tc->user_val_clone_fn) {
        tc->user_val_clone_fn(dst, src, tc->user_val_size, tc->user_ctx);
        memcpy((uint8_t *)dst + ttl_voff(tc), (const uint8_t *)src + ttl_voff(tc), sizeof(ttl_tail_t));
    } else memcpy(dst, src, sz);
}
static void ttl_val_drop_ad(void *p, size_t sz, void *ctx) { (void)sz; dc_ttl_dual_cache_t *tc = (dc_ttl_dual_cache_t *)ctx; if (tc->user_val_drop_fn) tc->user_val_drop_fn(p, tc->user_val_size, tc->user_ctx); }
static void ttl_key_drop_ad(void *p, size_t sz, void *ctx) { (void)sz; dc_ttl_dual_cache_t *tc = (dc_ttl_dual_cache_t *)ctx; if (tc->inner.core.key_drop_fn) tc->inner.core.key_drop_fn(p, tc->inner.core.key_size, tc->user_ctx); }

bool dc_ttl_cache_init(dc_ttl_dual_cache_t *tc, const dc_cache_config_t *cfg) {
    if (!tc || !cfg || !cfg->key_size || !cfg->val_size) return false;
    memset(tc, 0, sizeof(*tc));
    tc->user_val_size = cfg->val_size; tc->user_val_clone_fn = cfg->val_clone_fn;
    tc->user_val_drop_fn = cfg->val_drop_fn; tc->user_ctx = cfg->user_ctx;
    dc_cache_config_t icfg = *cfg; icfg.val_size = ttl_voff(tc) + sizeof(ttl_tail_t);
    icfg.val_clone_fn = cfg->val_clone_fn ? ttl_val_clone_ad : NULL;
    icfg.val_drop_fn = cfg->val_drop_fn ? ttl_val_drop_ad : NULL;
    icfg.user_ctx = (cfg->val_clone_fn || cfg->val_drop_fn) ? tc : cfg->user_ctx;
    if (!dc_cache_init(&tc->inner, &icfg)) return false;
    if (!dc_timer_wheel_init(&tc->wheel, DC_DEFAULT_L0_BUCKETS, DC_DEFAULT_L1_BUCKETS, 0u,
                             ((cfg->key_size + 7u) & ~(size_t)7u) + sizeof(uint64_t),
                             cfg->key_drop_fn ? ttl_key_drop_ad : NULL, tc)) {
        dc_cache_destroy(&tc->inner); return false;
    }
    dc_spin_mutex_init(&tc->wheel_lock);
    for (size_t i = 0; i < DC_TIMER_WRITE_STRIPES; i++) dc_spin_mutex_init(&tc->stripes[i]);
    atomic_init(&tc->next_gen, 1ULL);
    return true;
}

void dc_ttl_cache_destroy(dc_ttl_dual_cache_t *tc) { if (tc) { dc_timer_wheel_destroy(&tc->wheel); dc_cache_destroy(&tc->inner); } }

void dc_ttl_cache_advance_tick(dc_ttl_dual_cache_t *tc, uint64_t now) {
    if (tc) for (uint64_t cur = DC_LD_ACQ(&tc->current_tick); cur < now && !DC_WCAS_AR(&tc->current_tick, &cur, now); ) {}
}

bool dc_ttl_cache_insert_at_with_control(
    dc_ttl_dual_cache_t *tc, const void *key, const void *val,
    uint64_t ttl, uint64_t now, dc_entry_control_t ctrl, dc_tls_handle_t *h) {
    if (!tc || !key || !val || !h) return false;
    uint64_t dl = (now > UINT64_MAX - ttl) ? UINT64_MAX : (now + ttl);
    size_t stripe = ttl_stripe(tc, key), toff = ttl_voff(tc), ksz = tc->inner.core.key_size, wp_off = (ksz + 7u) & ~(size_t)7u;
    uint8_t sv[256], swp[128], *pv = ttl_buf(toff + sizeof(ttl_tail_t), sv, sizeof(sv)), *wp = ttl_buf(wp_off + 8u, swp, sizeof(swp));
    if (!pv || !wp) { if (pv != sv) free(pv); if (wp != swp) free(wp); return false; }
    dc_spin_mutex_lock(&tc->stripes[stripe]);
    bool had = dc_cache_get_consistent(&tc->inner, key, h, pv), ok = false;
    dc_wheel_token_t otok = { 0, 0 }, ntok = { 0, 0 };
    if (had) { ttl_tail_t ot; memcpy(&ot, pv + toff, sizeof(ot)); otok = ot.token; }
    uint64_t egen = DC_ADD_RLX(&tc->next_gen, 1ULL);
    memcpy(wp, key, ksz); memcpy(wp + wp_off, &egen, sizeof(egen));
    dc_spin_mutex_lock(&tc->wheel_lock);
    if (had) (void)dc_timer_wheel_cancel(&tc->wheel, otok);
    bool sok = dc_timer_wheel_schedule_at(&tc->wheel, dl, wp, &ntok);
    dc_spin_mutex_unlock(&tc->wheel_lock);
    if (sok) {
        memcpy(pv, val, tc->user_val_size);
        ttl_tail_t t = { dl, egen, ntok }; memcpy(pv + toff, &t, sizeof(t));
        ok = dc_cache_insert_with_control(&tc->inner, key, pv, ctrl, h);
        if (!ok) { dc_spin_mutex_lock(&tc->wheel_lock); (void)dc_timer_wheel_cancel(&tc->wheel, ntok); dc_spin_mutex_unlock(&tc->wheel_lock); }
    }
    dc_spin_mutex_unlock(&tc->stripes[stripe]);
    if (pv != sv) free(pv);
    if (wp != swp) free(wp);
    return ok;
}

bool dc_ttl_cache_get(dc_ttl_dual_cache_t *tc, const void *key, dc_tls_handle_t *h, uint64_t now, void *out) {
    if (!tc || !key || !h || !out) return false;
    size_t toff = ttl_voff(tc); uint8_t sv[256], *pv = ttl_buf(toff + sizeof(ttl_tail_t), sv, sizeof(sv));
    if (!pv) return false;
    bool live = false;
    if (dc_cache_get(&tc->inner, key, h, pv)) {
        ttl_tail_t t; memcpy(&t, pv + toff, sizeof(t));
        if (!dc_is_deadline_eligible(t.deadline_tick, now)) { memcpy(out, pv, tc->user_val_size); live = true; }
    }
    if (pv != sv) free(pv);
    return live;
}

bool dc_ttl_cache_remove(dc_ttl_dual_cache_t *tc, const void *key, dc_tls_handle_t *h) {
    if (!tc || !key || !h) return false;
    size_t stripe = ttl_stripe(tc, key), toff = ttl_voff(tc);
    uint8_t sv[256], *pv = ttl_buf(toff + sizeof(ttl_tail_t), sv, sizeof(sv));
    if (!pv) return false;
    dc_spin_mutex_lock(&tc->stripes[stripe]);
    bool had = dc_cache_get_consistent(&tc->inner, key, h, pv), rem = dc_cache_remove(&tc->inner, key, h);
    if (had) {
        ttl_tail_t t; memcpy(&t, pv + toff, sizeof(t));
        dc_spin_mutex_lock(&tc->wheel_lock); (void)dc_timer_wheel_cancel(&tc->wheel, t.token); dc_spin_mutex_unlock(&tc->wheel_lock);
    }
    dc_spin_mutex_unlock(&tc->stripes[stripe]);
    if (pv != sv) free(pv);
    return rem;
}

typedef struct { dc_wheel_token_t tok; uint64_t gen; } sw_hdr_t;
typedef struct { uint8_t *buf; size_t len, cap, ksz, stride; } sweep_vec_t;

static void sweep_cb(dc_wheel_token_t tok, void *payload, void *ctx) {
    sweep_vec_t *sv = (sweep_vec_t *)ctx;
    if (sv->len == sv->cap) {
        size_t nc = sv->cap ? sv->cap * 2u : 32u;
        uint8_t *nb = (uint8_t *)realloc(sv->buf, nc * sv->stride);
        if (!nb) return;
        sv->buf = nb; sv->cap = nc;
    }
    sw_hdr_t hdr = { tok, 0 };
    memcpy(&hdr.gen, (const uint8_t *)payload + ((sv->ksz + 7u) & ~(size_t)7u), sizeof(hdr.gen));
    uint8_t *dst = sv->buf + sv->len++ * sv->stride;
    memcpy(dst, &hdr, sizeof(hdr)); memcpy(dst + sizeof(hdr), payload, sv->ksz);
}

size_t dc_ttl_cache_sweep_expired(dc_ttl_dual_cache_t *tc, uint64_t now, dc_tls_handle_t *h) {
    if (!tc || !h) return 0u;
    dc_ttl_cache_advance_tick(tc, now);
    size_t ksz = tc->inner.core.key_size;
    sweep_vec_t sw = { NULL, 0u, 0u, ksz, sizeof(sw_hdr_t) + ksz };
    dc_spin_mutex_lock(&tc->wheel_lock); (void)dc_timer_wheel_advance_to(&tc->wheel, now, sweep_cb, &sw); dc_spin_mutex_unlock(&tc->wheel_lock);
    size_t toff = ttl_voff(tc), ev = 0;
    uint8_t sbuf[256], *pv = ttl_buf(toff + sizeof(ttl_tail_t), sbuf, sizeof(sbuf));
    for (size_t i = 0; i < sw.len && pv; i++) {
        sw_hdr_t hdr; const uint8_t *k = sw.buf + i * sw.stride + sizeof(hdr);
        memcpy(&hdr, sw.buf + i * sw.stride, sizeof(hdr));
        size_t stripe = ttl_stripe(tc, k);
        dc_spin_mutex_lock(&tc->stripes[stripe]);
        if (dc_cache_get_consistent(&tc->inner, k, h, pv)) {
            ttl_tail_t t; memcpy(&t, pv + toff, sizeof(t));
            if (t.generation == hdr.gen && dc_is_deadline_eligible(t.deadline_tick, now) && dc_cache_remove(&tc->inner, k, h)) ev++;
        }
        dc_spin_mutex_unlock(&tc->stripes[stripe]);
    }
    if (pv != sbuf) free(pv);
    free(sw.buf);
    return ev;
}

size_t dc_ttl_cache_active_timers(dc_ttl_dual_cache_t *tc) {
    if (!tc) return 0u;
    dc_spin_mutex_lock(&tc->wheel_lock); size_t n = tc->wheel.len; dc_spin_mutex_unlock(&tc->wheel_lock);
    return n;
}

void dc_ttl_cache_clear(dc_ttl_dual_cache_t *tc) {
    if (!tc) return;
    dc_spin_mutex_lock(&tc->wheel_lock); dc_timer_wheel_clear(&tc->wheel); dc_spin_mutex_unlock(&tc->wheel_lock);
    dc_cache_clear(&tc->inner);
}
