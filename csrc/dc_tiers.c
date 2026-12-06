#include "dualcache.h"

#define SWAR_LO16 0x7FFF7FFF7FFF7FFFULL
#define SWAR_HI16 0x8000800080008000ULL
#define SWAR_LO8  0x7F7F7F7F7F7F7F7FULL
#define SWAR_HI8  0x8080808080808080ULL

bool dc_select_victim_in_set(
    const uint64_t *metas,
    size_t ways,
    size_t hand,
    uint8_t incoming_priority,
    bool strict_priority,
    dc_victim_decision_t *out) {
    if (!metas || !out || ways == 0u || ways > DC_MAX_WAYS || (ways & (ways - 1u)) != 0u) {
        return false;
    }
    size_t mask = ways - 1u;
    size_t start = hand & mask;
    uint8_t min_prio = UINT8_MAX;
    bool any_unpinned = false;
    bool has_lookahead = false;

    for (size_t w = 0; w < ways; w++) {
        uint64_t m = metas[w];
        if (dc_meta_pin_count(m) == 0u) {
            any_unpinned = true;
            uint8_t p = dc_meta_priority(m);
            if (p < min_prio) min_prio = p;
        }
    }
    if (!any_unpinned || (strict_priority && min_prio > incoming_priority)) return false;

    for (size_t w = 0; w < ways; w++) {
        uint64_t m = metas[w];
        if (dc_meta_pin_count(m) == 0u &&
            dc_meta_priority(m) == min_prio &&
            dc_meta_dist(m) > 0u) {
            has_lookahead = true;
            break;
        }
    }

    if (has_lookahead) {
        size_t best_way = ways;
        uint32_t best_dist = 0;
        for (size_t step = 0; step < ways; step++) {
            size_t w = (start + step) & mask;
            uint64_t m = metas[w];
            if (dc_meta_pin_count(m) == 0u && dc_meta_priority(m) == min_prio) {
                uint32_t d = dc_meta_dist(m);
                if (best_way == ways || d > best_dist) {
                    best_dist = d;
                    best_way = w;
                }
            }
        }
        out->way = best_way;
        out->next_hand = (best_way + 1u) & mask;
        out->clear_visited_mask = 0u;
        return true;
    }

    uint16_t clear_mask = 0;
    for (size_t step = 0; step < ways; step++) {
        size_t w = (start + step) & mask;
        uint64_t m = metas[w];
        if (dc_meta_pin_count(m) == 0u && dc_meta_priority(m) == min_prio) {
            if (!dc_meta_visited(m)) {
                out->way = w;
                out->next_hand = (w + 1u) & mask;
                out->clear_visited_mask = clear_mask;
                return true;
            }
            clear_mask |= (uint16_t)(1u << w);
        }
    }

    for (size_t step = 0; step < ways; step++) {
        size_t w = (start + step) & mask;
        uint64_t m = metas[w];
        if (dc_meta_pin_count(m) == 0u && dc_meta_priority(m) == min_prio) {
            out->way = w;
            out->next_hand = (w + 1u) & mask;
            out->clear_visited_mask = clear_mask;
            return true;
        }
    }
    return false;
}

static inline bool is_pow2(size_t x) {
    return x > 0 && (x & (x - 1u)) == 0;
}

bool dc_set_table_init(dc_set_table_t *t, size_t num_sets, size_t ways) {
    if (!t || !is_pow2(num_sets) || !is_pow2(ways) || ways > DC_MAX_WAYS) {
        return false;
    }
    dc_cache_set_t *sets = (dc_cache_set_t *)dc_aligned_zalloc(DC_CACHE_LINE_BYTES, num_sets * sizeof(dc_cache_set_t));
    if (!sets) return false;
    for (size_t s = 0; s < num_sets; s++) {
        atomic_init(&sets[s].tags, 0ULL);
        atomic_init(&sets[s].hand, 0);
        atomic_init(&sets[s].version, 1ULL);
        for (size_t w = 0; w < DC_MAX_WAYS; w++) {
            atomic_init(&sets[s].slots[w].handle, DC_SLOT_EMPTY_RAW);
            atomic_init(&sets[s].slots[w].meta, 0ULL);
        }
    }
    t->sets = sets;
    t->num_sets = num_sets;
    t->ways = ways;
    return true;
}

void dc_set_table_destroy(dc_set_table_t *t) {
    if (!t) return;
    free(t->sets);
    t->sets = NULL;
    t->num_sets = 0;
    t->ways = 0;
}

uint64_t dc_cache_set_swar_mask(
    const dc_cache_set_t *set, size_t ways, uint64_t hash, uint32_t *out_shift) {
    if (!set || !out_shift) return 0ULL;
    if (ways <= 4u) {
        uint16_t raw16 = (uint16_t)(hash >> 48);
        uint64_t t16 = (uint64_t)(raw16 == 0u ? 1u : raw16);
        uint64_t pat = 0x0001000100010001ULL * t16;
        uint64_t tags = atomic_load_explicit(&set->tags, memory_order_acquire);
        uint64_t x = tags ^ pat;
        *out_shift = 4u;
        return (~(((x & SWAR_LO16) + SWAR_LO16) | x)) & SWAR_HI16;
    }
    if (ways == 8u) {
        uint8_t raw8 = (uint8_t)(hash >> 56);
        uint64_t t8 = (uint64_t)(raw8 == 0u ? 1u : raw8);
        uint64_t pat = 0x0101010101010101ULL * t8;
        uint64_t tags = atomic_load_explicit(&set->tags, memory_order_acquire);
        uint64_t x = tags ^ pat;
        *out_shift = 3u;
        return (~(((x & SWAR_LO8) + SWAR_LO8) | x)) & SWAR_HI8;
    }
    *out_shift = 0u;
    return (ways >= 64u) ? UINT64_MAX : ((1ULL << (ways & 63u)) - 1ULL);
}

static void update_lane_tags(dc_cache_set_t *set, uint64_t mask, uint64_t val_shifted) {
    uint64_t cur = atomic_load_explicit(&set->tags, memory_order_acquire);
    for (;;) {
        uint64_t next = (cur & ~mask) | val_shifted;
        if (atomic_compare_exchange_weak_explicit(
                &set->tags, &cur, next, memory_order_acq_rel, memory_order_acquire)) {
            return;
        }
    }
}

static void lane_tag_op(dc_cache_set_t *set, size_t ways, size_t way, uint64_t hash, bool clear) {
    if (!set || way >= ways || (ways > 4u && ways != 8u)) return;
    int b = (ways <= 4u) ? 16 : 8;
    uint64_t raw = hash >> (64 - b), t = clear ? 0ULL : (raw ? raw : 1ULL), mask = ((1ULL << b) - 1ULL) << (way * (size_t)b);
    update_lane_tags(set, mask, t << (way * (size_t)b));
}

void dc_cache_set_set_lane_tag(dc_cache_set_t *set, size_t ways, size_t way, uint64_t hash) {
    lane_tag_op(set, ways, way, hash, false);
}

void dc_cache_set_clear_lane_tag(dc_cache_set_t *set, size_t ways, size_t way) {
    lane_tag_op(set, ways, way, 0ULL, true);
}
