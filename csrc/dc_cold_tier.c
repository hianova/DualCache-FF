#include "dualcache.h"
#include <math.h>

uint8_t dc_minimal_bit_width(uint64_t d) { return d ? (uint8_t)(64 - __builtin_clzll(d)) : 0u; }

size_t dc_bit_packed_byte_len(size_t len, uint8_t bw) {
    return (size_t)((((__uint128_t)len * (__uint128_t)bw) + 7u) / 8u);
}

void dc_frame_of_reference_width(const uint64_t *vals, size_t len, uint64_t *out_mn, uint8_t *out_bw) {
    if (!vals || !len) { if (out_mn) *out_mn = 0; if (out_bw) *out_bw = 0; return; }
    uint64_t mn = vals[0], mx = vals[0];
    for (size_t i = 1; i < len; i++) { if (vals[i] < mn) mn = vals[i]; if (vals[i] > mx) mx = vals[i]; }
    if (out_mn) *out_mn = mn;
    if (out_bw) *out_bw = dc_minimal_bit_width(mx - mn);
}

uint64_t dc_unpack_u64_from_bytes(
    const uint8_t *packed, size_t plen, uint64_t min_val, uint8_t bw, size_t idx) {
    if (bw == 0u) return min_val;
    size_t bo = idx * (size_t)bw, bi = bo >> 3;
    uint32_t bib = (uint32_t)(bo & 7u);
    size_t bn = ((size_t)bib + (size_t)bw + 7u) >> 3, lim = (bn < 8u) ? bn : 8u;
    uint64_t le = 0;
    for (size_t b = 0; b < lim; b++) if (packed && bi + b < plen) le |= ((uint64_t)packed[bi + b]) << (b * 8u);
    uint64_t v = le >> bib;
    if (bn == 9u && packed && bi + 8u < plen) v |= ((uint64_t)packed[bi + 8u]) << (64u - bib);
    return min_val + (v & ((bw >= 64u) ? UINT64_MAX : ((1ULL << bw) - 1ULL)));
}

float dc_slice_max_abs_f32(const float *vals, size_t len) {
    float mx = 0.0f;
    if (vals) for (size_t i = 0; i < len; i++) { float ax = fabsf(vals[i]); if (isfinite(ax) && ax > mx) mx = ax; }
    return mx;
}

float dc_quantize_scale(float max_abs, dc_quant_bits_t bits) {
    if (!isfinite(max_abs) || max_abs <= 0.0f) return 0.0f;
    float s = max_abs / (float)(bits == DC_QUANT_INT4 ? 7 : 127);
    return (s == 0.0f) ? max_abs : s;
}

int8_t dc_quantize_scalar_sym(float x, float scale, int8_t qmax) {
    if (scale <= 0.0f || !isfinite(scale) || !isfinite(x)) return 0;
    float r = x / scale;
    if (!isfinite(r) || fabsf(r) >= (float)qmax) return (r < 0.0f) ? (int8_t)(-qmax) : qmax;
    int32_t q = (int32_t)roundf(r);
    return (q < -(int32_t)qmax) ? (int8_t)(-qmax) : (q > (int32_t)qmax ? qmax : (int8_t)q);
}

float dc_dequantize_scalar_sym(int8_t q, float scale) {
    float v = (float)q * scale;
    return isfinite(v) ? v : ((q < 0) ? -3.402823466e+38f : 3.402823466e+38f);
}

float dc_quantize_error_bound(float scale) { return scale * 0.5f; }

bool dc_bitpacked_u64_encode(dc_bitpacked_u64_page_t *p, const uint64_t *vals, size_t len) {
    if (!p) return false;
    memset(p, 0, sizeof(*p));
    if (!vals || len == 0) return true;
    dc_frame_of_reference_width(vals, len, &p->min_val, &p->bit_width);
    p->len = len;
    if (p->bit_width == 0u) return true;
    size_t tb = dc_bit_packed_byte_len(len, p->bit_width);
    uint8_t *packed = (uint8_t *)calloc(tb, 1u);
    if (!packed) return false;
    for (size_t i = 0; i < len; i++) {
        uint64_t d = vals[i] - p->min_val;
        size_t bo = i * (size_t)p->bit_width, bi = bo >> 3;
        uint32_t bib = (uint32_t)(bo & 7u);
        size_t bn = ((size_t)bib + (size_t)p->bit_width + 7u) >> 3, lim = (bn < 8u) ? bn : 8u;
        uint64_t low = d << bib;
        for (size_t b = 0; b < lim; b++) packed[bi + b] |= (uint8_t)((low >> (b * 8u)) & 0xFFULL);
        if (bn == 9u) packed[bi + 8u] |= (uint8_t)(d >> (64u - bib));
    }
    p->packed = packed;
    p->packed_len = tb;
    return true;
}

bool dc_bitpacked_u64_decode_all(const dc_bitpacked_u64_page_t *p, uint64_t *out) {
    if (!p || (!out && p->len > 0)) return false;
    for (size_t i = 0; i < p->len; i++)
        out[i] = dc_unpack_u64_from_bytes(p->packed, p->packed_len, p->min_val, p->bit_width, i);
    return true;
}

/* =========================================================================
 * Gorilla XOR Float64 / Float32
 * ========================================================================= */
typedef struct { uint8_t *bytes; size_t len, cap; uint8_t cur; uint32_t blen; bool oom; } bit_writer_t;
typedef struct { const uint8_t *bytes; size_t len, bi; uint32_t bp; } bit_reader_t;

static void bw_write(bit_writer_t *w, uint64_t val, uint32_t cnt) {
    uint64_t cur = val & ((cnt >= 64u) ? UINT64_MAX : ((1ULL << cnt) - 1ULL));
    for (uint32_t rem = cnt; rem > 0u && !w->oom; ) {
        uint32_t sp = 8u - w->blen, take = (rem < sp) ? rem : sp;
        w->cur |= (uint8_t)(((uint8_t)cur & ((1u << take) - 1u)) << w->blen);
        w->blen += take; cur >>= take; rem -= take;
        if (w->blen == 8u) {
            if (w->len >= w->cap || !w->bytes) {
                size_t nc = w->cap ? w->cap * 2u : 64u;
                uint8_t *nb = (uint8_t *)realloc(w->bytes, nc);
                if (!nb) { w->oom = true; return; }
                w->bytes = nb; w->cap = nc;
            }
            w->bytes[w->len++] = w->cur; w->cur = 0u; w->blen = 0u;
        }
    }
}

static uint64_t br_read(bit_reader_t *r, uint32_t cnt) {
    uint64_t out = 0ULL;
    for (uint32_t wr = 0u, rem = cnt; rem > 0u && r->bi < r->len; ) {
        uint32_t av = 8u - r->bp, take = (rem < av) ? rem : av;
        out |= ((uint64_t)((r->bytes[r->bi] >> r->bp) & ((1u << take) - 1u))) << wr;
        wr += take; rem -= take; r->bp += take;
        if (r->bp == 8u) { r->bi++; r->bp = 0u; }
    }
    return out;
}

static bool gorilla_codec(
    dc_lossless_float_page_t *p, const void *values, size_t idx_only, bool single, bool encode, void *out) {
    uint8_t w = p->is_f32 ? 32u : 64u, hb = p->is_f32 ? 5u : 6u;
    size_t esz = p->is_f32 ? 4u : 8u;
    uint64_t mask = p->is_f32 ? 0xFFFFFFFFULL : UINT64_MAX;
    uint8_t plz = 0, ptz = 0;
    if (encode) {
        const uint8_t *vp = (const uint8_t *)values;
        uint64_t first = 0; memcpy(&first, vp, esz);
        uint64_t prev = first;
        bool hw = false;
        bit_writer_t bw = { 0 };
        for (size_t i = 1; i < p->len; i++) {
            uint64_t cur = 0; memcpy(&cur, vp + i * esz, esz);
            uint64_t x = cur ^ prev;
            if (!x) bw_write(&bw, 0ULL, 1u);
            else {
                bw_write(&bw, 1ULL, 1u);
                uint8_t lz = p->is_f32 ? (uint8_t)__builtin_clz((uint32_t)x) : (uint8_t)__builtin_clzll(x);
                uint8_t tz = p->is_f32 ? (uint8_t)__builtin_ctz((uint32_t)x) : (uint8_t)__builtin_ctzll(x);
                if (hw && lz >= plz && tz >= ptz) {
                    bw_write(&bw, 0ULL, 1u);
                    bw_write(&bw, x >> ptz, (uint32_t)(w - plz - ptz));
                } else {
                    bw_write(&bw, 1ULL, 1u);
                    uint8_t mlen = (uint8_t)(w - lz - tz);
                    bw_write(&bw, lz, hb); bw_write(&bw, (uint64_t)(mlen - 1u), hb);
                    bw_write(&bw, x >> tz, (uint32_t)mlen);
                    plz = lz; ptz = tz; hw = true;
                }
            }
            prev = cur;
        }
        if (!bw.oom && bw.blen > 0u) bw_write(&bw, 0ULL, 8u - bw.blen);
        if (bw.oom) { free(bw.bytes); return false; }
        p->first_bits = first; p->data = bw.bytes; p->data_len = bw.len;
        return true;
    }
    uint64_t prev = p->first_bits & mask;
    uint8_t *op = (uint8_t *)out;
    if (single && idx_only == 0u) { memcpy(op, &prev, esz); return true; }
    if (!single) memcpy(op, &prev, esz);
    bit_reader_t br = { p->data, p->data_len, 0u, 0u };
    size_t limit = single ? (idx_only + 1u) : p->len;
    for (size_t i = 1; i < limit; i++) {
        if (br_read(&br, 1u) != 0ULL) {
            if (br_read(&br, 1u) == 0ULL) {
                prev ^= br_read(&br, (uint32_t)(w - plz - ptz)) << ptz;
            } else {
                uint8_t lz = (uint8_t)br_read(&br, hb);
                uint8_t mlen = (uint8_t)(br_read(&br, hb) + 1ULL);
                uint8_t tz = (lz + mlen <= w) ? (uint8_t)(w - lz - mlen) : 0u;
                prev ^= br_read(&br, (uint32_t)mlen) << tz;
                plz = lz; ptz = tz;
            }
            prev &= mask;
        }
        if (!single) memcpy(op + i * esz, &prev, esz);
    }
    if (single) memcpy(op, &prev, esz);
    return true;
}

bool dc_lossless_encode(dc_lossless_float_page_t *p, const void *values, size_t len, bool is_f32) {
    if (!p) return false;
    memset(p, 0, sizeof(*p)); p->is_f32 = is_f32;
    if (!values || len == 0) return true;
    p->len = len;
    return gorilla_codec(p, values, 0u, false, true, NULL);
}

bool dc_lossless_get(const dc_lossless_float_page_t *p, size_t idx, void *out) {
    return (p && idx < p->len && out) &&
        gorilla_codec((dc_lossless_float_page_t *)p, NULL, idx, true, false, out);
}

bool dc_lossless_decode_all(const dc_lossless_float_page_t *p, void *out) {
    if (!p || (!out && p->len > 0)) return false;
    return (p->len == 0) || gorilla_codec((dc_lossless_float_page_t *)p, NULL, 0u, false, false, out);
}

/* =========================================================================
 * QuantizedKvPage, ColdPage & ColdTierStore
 * ========================================================================= */
bool dc_quantized_kv_encode(dc_quantized_kv_page_t *p, const float *vals, size_t len, dc_quant_bits_t bits) {
    if (!p) return false;
    memset(p, 0, sizeof(*p)); p->bits = bits;
    if (!vals || len == 0) return true;
    float scale = dc_quantize_scale(dc_slice_max_abs_f32(vals, len), bits);
    int8_t qmax = (bits == DC_QUANT_INT4) ? 7 : 127;
    size_t plen = (bits == DC_QUANT_INT4) ? ((len + 1u) / 2u) : len;
    uint8_t *buf = (uint8_t *)calloc(plen, 1u);
    if (!buf) return false;
    for (size_t i = 0; i < len; i++) {
        int8_t q = dc_quantize_scalar_sym(vals[i], scale, qmax);
        if (bits == DC_QUANT_INT4) buf[i >> 1] |= (uint8_t)(((uint8_t)q & 0x0Fu) << ((i & 1u) * 4u));
        else buf[i] = (uint8_t)q;
    }
    p->scale = scale; p->len = len; p->packed = buf; p->packed_len = plen;
    return true;
}

static int8_t qkv_read_i8(const dc_quantized_kv_page_t *p, size_t idx) {
    if (p->bits == DC_QUANT_INT4) {
        uint8_t raw = (uint8_t)((p->packed[idx >> 1] >> ((idx & 1u) * 4u)) & 0x0Fu);
        return (raw & 0x08u) ? (int8_t)(raw | 0xF0u) : (int8_t)raw;
    }
    return (int8_t)p->packed[idx];
}

bool dc_quantized_kv_reconstruct(const dc_quantized_kv_page_t *p, float *out) {
    if (!p || (!out && p->len > 0)) return false;
    for (size_t i = 0; i < p->len; i++) out[i] = dc_dequantize_scalar_sym(qkv_read_i8(p, i), p->scale);
    return true;
}

void dc_cold_page_destroy(dc_cold_page_t *p) {
    if (!p) return;
    if (p->kind == DC_COLD_BITPACKED_U64) dc_bitpacked_u64_destroy(&p->u.bp64);
    else if (p->kind == DC_COLD_LOSSLESS_F64 || p->kind == DC_COLD_LOSSLESS_F32) dc_lossless_destroy(&p->u.flt);
    else if (p->kind == DC_COLD_QUANTIZED_KV) dc_quantized_kv_destroy(&p->u.qkv);
}

#define DC_FLOAT64_HDR_BYTES 16u
#define DC_FLOAT32_HDR_BYTES 12u

typedef struct dc_cold_entry_s {
    uint64_t hash;
    dc_cold_page_t page;
    struct dc_cold_entry_s *next;
    uint8_t key[];
} dc_cold_entry_t;

void dc_cold_page_sizes(const dc_cold_page_t *p, size_t *raw, size_t *pay, size_t *comp) {
    size_t r = 0, py = 0, c = 0;
    if (p) {
        if (p->kind == DC_COLD_BITPACKED_U64) {
            r = p->u.bp64.len * 8u; py = p->u.bp64.packed_len; c = p->u.bp64.len ? (DC_BITPACKED_HDR_BYTES + py) : 0u;
        } else if (p->kind == DC_COLD_LOSSLESS_F64 || p->kind == DC_COLD_LOSSLESS_F32) {
            bool f32 = (p->kind == DC_COLD_LOSSLESS_F32);
            r = p->u.flt.len * (f32 ? 4u : 8u); py = p->u.flt.data_len;
            c = p->u.flt.len ? ((f32 ? DC_FLOAT32_HDR_BYTES : DC_FLOAT64_HDR_BYTES) + py) : 0u;
        } else {
            r = p->u.qkv.len * 4u; py = p->u.qkv.packed_len; c = p->u.qkv.len ? (DC_QUANTIZED_HDR_BYTES + py) : 0u;
        }
    }
    if (raw) *raw = r;
    if (pay) *pay = py;
    if (comp) *comp = c;
}

static bool cold_eq_default(const void *a, const void *b, size_t sz, void *ctx) {
    (void)ctx; return memcmp(a, b, sz) == 0;
}

bool dc_cold_store_init(
    dc_cold_tier_store_t *s, size_t key_size, dc_hash_fn hash_fn, dc_eq_fn eq_fn, void *ctx) {
    if (!s || key_size == 0) return false;
    memset(s, 0, sizeof(*s));
    s->key_size = key_size; s->user_ctx = ctx;
    s->hash_fn = hash_fn ? hash_fn : dc_hash_bytes_default;
    s->eq_fn = eq_fn ? eq_fn : cold_eq_default;
    return true;
}

void dc_cold_store_destroy(dc_cold_tier_store_t *s) {
    if (!s) return;
    dc_cold_store_clear(s); free(s->buckets); memset(s, 0, sizeof(*s));
}

static dc_cold_entry_t **cold_find_slot(
    const dc_cold_tier_store_t *s, const void *key, size_t *out_b, uint64_t *out_h) {
    uint64_t h = s->hash_fn(key, s->key_size, s->user_ctx);
    size_t b = (size_t)h & (s->bucket_cap - 1u);
    if (out_b) *out_b = b;
    if (out_h) *out_h = h;
    dc_cold_entry_t **pp = &s->buckets[b];
    while (*pp && ((*pp)->hash != h || !s->eq_fn((*pp)->key, key, s->key_size, s->user_ctx))) pp = &(*pp)->next;
    return pp;
}

static void cold_account_page(dc_cold_tier_store_t *s, const dc_cold_page_t *p, int sign) {
    size_t r = 0, py = 0, c = 0;
    dc_cold_page_sizes(p, &r, &py, &c);
    s->raw_bytes += (uint64_t)(sign * (int64_t)r);
    s->compressed_bytes += (uint64_t)(sign * (int64_t)c);
    s->payload_bytes += (uint64_t)(sign * (int64_t)py);
}

bool dc_cold_store_insert_page(dc_cold_tier_store_t *s, const void *key, dc_cold_page_t page) {
    if (!s || !key) { dc_cold_page_destroy(&page); return false; }
    if (s->bucket_cap == 0u || s->len >= s->bucket_cap) {
        size_t nc = s->bucket_cap ? s->bucket_cap * 2u : 16u;
        dc_cold_entry_t **nb = (dc_cold_entry_t **)calloc(nc, sizeof(*nb));
        if (!nb) { dc_cold_page_destroy(&page); return false; }
        for (size_t i = 0; i < s->bucket_cap; i++) {
            for (dc_cold_entry_t *e = s->buckets[i], *nxt; e; e = nxt) {
                nxt = e->next; size_t b = (size_t)e->hash & (nc - 1u); e->next = nb[b]; nb[b] = e;
            }
        }
        free(s->buckets); s->buckets = nb; s->bucket_cap = nc;
    }
    size_t b = 0; uint64_t h = 0;
    dc_cold_entry_t **pp = cold_find_slot(s, key, &b, &h);
    if (*pp) {
        cold_account_page(s, &(*pp)->page, -1); dc_cold_page_destroy(&(*pp)->page);
        (*pp)->page = page; cold_account_page(s, &(*pp)->page, 1); s->demotions++;
        return true;
    }
    dc_cold_entry_t *ne = (dc_cold_entry_t *)malloc(sizeof(*ne) + s->key_size);
    if (!ne) { dc_cold_page_destroy(&page); return false; }
    memcpy(ne->key, key, s->key_size);
    ne->hash = h; ne->page = page; ne->next = s->buckets[b];
    s->buckets[b] = ne; s->len++; s->demotions++;
    cold_account_page(s, &ne->page, 1);
    return true;
}

bool dc_cold_store_insert_typed(
    dc_cold_tier_store_t *s, const void *key, dc_cold_page_kind_t kind,
    const void *vals, size_t len, dc_quant_bits_t bits) {
    dc_cold_page_t p = { .kind = kind };
    bool ok = (kind == DC_COLD_BITPACKED_U64) ? dc_bitpacked_u64_encode(&p.u.bp64, (const uint64_t *)vals, len)
        : (kind == DC_COLD_LOSSLESS_F64 || kind == DC_COLD_LOSSLESS_F32)
            ? dc_lossless_encode(&p.u.flt, vals, len, kind == DC_COLD_LOSSLESS_F32)
        : (kind == DC_COLD_QUANTIZED_KV && dc_quantized_kv_encode(&p.u.qkv, (const float *)vals, len, bits));
    return ok && dc_cold_store_insert_page(s, key, p);
}

static const dc_cold_page_t *cold_find_page(const dc_cold_tier_store_t *s, const void *key) {
    if (!s || !key || !s->bucket_cap) return NULL;
    dc_cold_entry_t **pp = cold_find_slot(s, key, NULL, NULL);
    return *pp ? &(*pp)->page : NULL;
}

const dc_cold_page_t *dc_cold_store_get_page(dc_cold_tier_store_t *s, const void *key) {
    const dc_cold_page_t *p = cold_find_page(s, key);
    if (s) DC_ADD_RLX(p ? &s->hits : &s->misses, 1ULL);
    return p;
}

bool dc_cold_store_promote(
    dc_cold_tier_store_t *s, const void *key, dc_cold_page_kind_t kind,
    void *out_vals, size_t max_len, size_t *out_len) {
    const dc_cold_page_t *p = cold_find_page(s, key);
    if (!p || p->kind != kind || kind == DC_COLD_QUANTIZED_KV) {
        if (s) DC_ADD_RLX(&s->misses, 1ULL);
        return false;
    }
    size_t n = (kind == DC_COLD_BITPACKED_U64) ? p->u.bp64.len : p->u.flt.len;
    if (n > max_len) { DC_ADD_RLX(&s->misses, 1ULL); return false; }
    bool ok = (kind == DC_COLD_BITPACKED_U64)
        ? dc_bitpacked_u64_decode_all(&p->u.bp64, (uint64_t *)out_vals)
        : dc_lossless_decode_all(&p->u.flt, out_vals);
    if (!ok) return false;
    (void)dc_cold_store_remove(s, key);
    s->promotions++;
    if (out_len) *out_len = n;
    return true;
}

bool dc_cold_store_remove(dc_cold_tier_store_t *s, const void *key) {
    if (!s || !key || s->bucket_cap == 0u) return false;
    dc_cold_entry_t **pp = cold_find_slot(s, key, NULL, NULL), *e = *pp;
    if (!e) return false;
    *pp = e->next;
    cold_account_page(s, &e->page, -1); dc_cold_page_destroy(&e->page);
    free(e); s->len--;
    return true;
}

bool dc_cold_store_contains(const dc_cold_tier_store_t *s, const void *key) {
    return cold_find_page(s, key) != NULL;
}

void dc_cold_store_clear(dc_cold_tier_store_t *s) {
    if (!s) return;
    for (size_t i = 0; i < s->bucket_cap; i++) {
        for (dc_cold_entry_t *e = s->buckets[i], *nxt; e; e = nxt) {
            nxt = e->next; dc_cold_page_destroy(&e->page); free(e);
        }
        s->buckets[i] = NULL;
    }
    s->len = 0u; s->raw_bytes = s->compressed_bytes = s->payload_bytes = 0ULL;
}

dc_cold_tier_stats_t dc_cold_store_stats(const dc_cold_tier_store_t *s) {
    return s ? (dc_cold_tier_stats_t){
        s->len, s->raw_bytes, s->compressed_bytes, s->payload_bytes,
        s->demotions, s->promotions, DC_LD_RLX(&s->hits), DC_LD_RLX(&s->misses)
    } : (dc_cold_tier_stats_t){ 0 };
}
