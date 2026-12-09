#ifndef DC_PRIM_H
#define DC_PRIM_H

#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif

#include <limits.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#if (defined(__aarch64__) || defined(_M_ARM64)) && defined(__ARM_NEON) && !defined(DC_NO_NEON)
#include <arm_neon.h>
#define DC_HAS_NEON 1
#else
#define DC_HAS_NEON 0
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* =========================================================================
 * 1. Hardware Cache-Line Padding (128B Apple Silicon / AArch64, 64B else)
 * ========================================================================= */
#if defined(__aarch64__) || defined(_M_ARM64) || defined(__powerpc64__)
#define DC_CACHE_LINE_BYTES 128u
#define DC_CACHE_ALIGN _Alignas(128)
#else
#define DC_CACHE_LINE_BYTES 64u
#define DC_CACHE_ALIGN _Alignas(64)
#endif

static inline void *dc_aligned_zalloc(size_t align, size_t size) {
    if (align < sizeof(void *)) align = sizeof(void *);
    if (size == 0u) size = align;
    void *ptr = NULL;
    if (posix_memalign(&ptr, align, size) != 0) return NULL;
    memset(ptr, 0, size);
    return ptr;
}

static inline void dc_cpu_relax(void) {
#if defined(__aarch64__) || defined(_M_ARM64)
    __asm__ __volatile__("yield" ::: "memory");
#elif defined(__x86_64__) || defined(_M_X64)
    __asm__ __volatile__("pause" ::: "memory");
#else
    atomic_signal_fence(memory_order_seq_cst);
#endif
}

#define DC_LD_ACQ(p) atomic_load_explicit((p), memory_order_acquire)
#define DC_LD_RLX(p) atomic_load_explicit((p), memory_order_relaxed)
#define DC_LD_SC(p) atomic_load_explicit((p), memory_order_seq_cst)
#define DC_ST_REL(p, v) atomic_store_explicit((p), (v), memory_order_release)
#define DC_ST_RLX(p, v) atomic_store_explicit((p), (v), memory_order_relaxed)
#define DC_ST_SC(p, v) atomic_store_explicit((p), (v), memory_order_seq_cst)
#define DC_ADD_RLX(p, v) atomic_fetch_add_explicit((p), (v), memory_order_relaxed)
#define DC_ADD_REL(p, v) atomic_fetch_add_explicit((p), (v), memory_order_release)
#define DC_ADD_SC(p, v) atomic_fetch_add_explicit((p), (v), memory_order_seq_cst)
#define DC_CAS_SC(p, e, d) atomic_compare_exchange_strong_explicit((p), (e), (d), memory_order_seq_cst, memory_order_relaxed)
#define DC_CAS_AR(p, e, d) atomic_compare_exchange_strong_explicit((p), (e), (d), memory_order_acq_rel, memory_order_acquire)
#define DC_WCAS_AR(p, e, d) atomic_compare_exchange_weak_explicit((p), (e), (d), memory_order_acq_rel, memory_order_acquire)

/* =========================================================================
 * 2. SpinMutex & Backoff (<stdatomic.h>)
 * ========================================================================= */
typedef struct {
    DC_CACHE_ALIGN atomic_bool locked;
} dc_spin_mutex_t;

typedef struct {
    uint32_t spins;
} dc_backoff_t;

static inline void dc_backoff_init(dc_backoff_t *b) {
    b->spins = 0;
}

static inline void dc_backoff_snooze(dc_backoff_t *b) {
    dc_cpu_relax();
    if (b->spins < UINT32_MAX) b->spins++;
    if (b->spins > 16u && (b->spins & 15u) == 0u) sched_yield();
}

static inline void dc_spin_mutex_init(dc_spin_mutex_t *m) { atomic_init(&m->locked, false); }

static inline bool dc_spin_mutex_try_lock(dc_spin_mutex_t *m) {
    bool expected = false;
    return atomic_compare_exchange_weak_explicit(
        &m->locked, &expected, true, memory_order_acquire, memory_order_relaxed);
}

static inline void dc_spin_mutex_lock(dc_spin_mutex_t *m) {
    for (uint32_t spins = 0; !dc_spin_mutex_try_lock(m); ) {
        while (DC_LD_RLX(&m->locked)) {
            dc_cpu_relax();
            if ((++spins & 1023u) == 0u) sched_yield();
        }
    }
}

static inline void dc_spin_mutex_unlock(dc_spin_mutex_t *m) { DC_ST_REL(&m->locked, false); }

/* =========================================================================
 * 3. QSBR Epoch Reclamation (QsbrDomain, QsbrParticipant, QsbrCollector, RcuCell)
 * ========================================================================= */
#define DC_QSBR_MAX_THREADS 64u
#define DC_QSBR_EPOCH_OFFLINE 0ULL
#define DC_QSBR_EPOCH_QUIESCENT 1ULL
#define DC_QSBR_EPOCH_INITIAL 2ULL

typedef void (*dc_drop_fn)(void *ptr);

typedef struct {
    DC_CACHE_ALIGN _Atomic uint64_t epoch;
} dc_qsbr_slot_t;

typedef struct {
    DC_CACHE_ALIGN _Atomic uint64_t global_epoch;
    DC_CACHE_ALIGN _Atomic uint64_t active_mask;
    dc_qsbr_slot_t slots[DC_QSBR_MAX_THREADS];
    size_t max_threads;
} dc_qsbr_domain_t;

typedef struct {
    dc_qsbr_domain_t *domain;
    uint32_t idx;
    bool registered;
} dc_qsbr_participant_t;

typedef struct {
    dc_qsbr_domain_t *domain;
    uint32_t idx;
} dc_qsbr_guard_t;

typedef struct {
    void *ptr;
    dc_drop_fn drop_fn;
    uint64_t epoch;
} dc_retired_item_t;

typedef struct {
    dc_qsbr_domain_t domain;
    dc_spin_mutex_t lock;
    dc_retired_item_t *items;
    size_t len;
    size_t cap;
} dc_qsbr_collector_t;

typedef struct {
    DC_CACHE_ALIGN _Atomic(void *) ptr;
} dc_rcu_cell_t;

void dc_qsbr_domain_init(dc_qsbr_domain_t *d, size_t max_threads);
bool dc_qsbr_register(dc_qsbr_domain_t *d, dc_qsbr_participant_t *out);
void dc_qsbr_unregister(dc_qsbr_participant_t *p);
uint64_t dc_qsbr_advance_epoch(dc_qsbr_domain_t *d);
uint64_t dc_qsbr_current_epoch(const dc_qsbr_domain_t *d);
uint64_t dc_qsbr_min_active_epoch(const dc_qsbr_domain_t *d);

static inline dc_qsbr_guard_t dc_qsbr_pin(dc_qsbr_participant_t *p) {
    uint64_t ep = DC_LD_ACQ(&p->domain->global_epoch);
    DC_ST_SC(&p->domain->slots[p->idx].epoch, ep);
    return (dc_qsbr_guard_t){ p->domain, p->idx };
}

static inline void dc_qsbr_unpin(dc_qsbr_guard_t *g) {
    if (g && g->domain) {
        DC_ST_REL(&g->domain->slots[g->idx].epoch, DC_QSBR_EPOCH_QUIESCENT);
        g->domain = NULL;
    }
}

bool dc_qsbr_collector_init(dc_qsbr_collector_t *c, size_t max_threads);
void dc_qsbr_collector_destroy(dc_qsbr_collector_t *c);
bool dc_qsbr_collector_retire(dc_qsbr_collector_t *c, void *ptr, dc_drop_fn drop_fn);
size_t dc_qsbr_collector_collect(dc_qsbr_collector_t *c);

static inline void dc_rcu_cell_init(dc_rcu_cell_t *c, void *init) { atomic_init(&c->ptr, init); }
static inline void *dc_rcu_cell_load(const dc_rcu_cell_t *c, const dc_qsbr_guard_t *g) {
    (void)g; return DC_LD_ACQ(&c->ptr);
}
static inline bool dc_rcu_cell_swap(
    dc_rcu_cell_t *c, void *nv, dc_qsbr_collector_t *col, dc_drop_fn df) {
    void *prev = atomic_exchange_explicit(&c->ptr, nv, memory_order_seq_cst);
    return (prev && df) ? dc_qsbr_collector_retire(col, prev, df) : true;
}
static inline void dc_rcu_cell_destroy(dc_rcu_cell_t *c, dc_drop_fn df) {
    void *p = DC_LD_RLX(&c->ptr); DC_ST_RLX(&c->ptr, NULL);
    if (p && df) df(p);
}

/* =========================================================================
 * 4. ABA-Tagged SlotHandle, TaggedSlab & LocalSlabPool
 * ========================================================================= */
#define DC_SLOT_EMPTY_RAW UINT64_MAX
#define DC_SLOT_SENTINEL_IDX UINT32_MAX
#define DC_SLAB_BATCH_CAP 256u
#define DC_SLAB_RING_CAP 256u

typedef struct {
    uint32_t index;
    uint32_t generation;
} dc_slot_handle_t;

static inline uint64_t dc_slot_to_u64(dc_slot_handle_t h) {
    return ((uint64_t)h.generation << 32) | (uint64_t)h.index;
}

static inline bool dc_slot_from_u64(uint64_t raw, dc_slot_handle_t *out) {
    uint32_t index = (uint32_t)(raw & 0xFFFFFFFFULL);
    if (raw == DC_SLOT_EMPTY_RAW || index == DC_SLOT_SENTINEL_IDX) {
        return false;
    }
    if (out != NULL) {
        out->index = index;
        out->generation = (uint32_t)(raw >> 32);
    }
    return true;
}

typedef struct {
    uint32_t idx;
    uint32_t gen_num;
    uint64_t epoch;
} dc_retired_entry_t;

typedef struct {
    uint32_t free_indices[DC_SLAB_BATCH_CAP];
    size_t free_len;
    dc_retired_entry_t retired_buf[DC_SLAB_RING_CAP];
    size_t retired_head;
    size_t retired_len;
} dc_local_slab_pool_t;

typedef struct {
    _Atomic uint64_t state;
    _Atomic uint32_t next_free;
    _Atomic uint64_t retired_epoch;
} dc_slab_slot_meta_t;

typedef struct {
    DC_CACHE_ALIGN _Atomic uint32_t bump;
    DC_CACHE_ALIGN _Atomic uint64_t free_head;
    size_t capacity;
    size_t elem_size;
    dc_drop_fn drop_elem;
    dc_slab_slot_meta_t *meta;
    uint8_t *storage;
} dc_tagged_slab_t;

bool dc_tagged_slab_init(
    dc_tagged_slab_t *slab, size_t capacity, size_t elem_size, dc_drop_fn drop_elem);
void dc_tagged_slab_destroy(dc_tagged_slab_t *slab);
size_t dc_tagged_slab_high_water(const dc_tagged_slab_t *slab);

bool dc_tagged_slab_alloc_pooled(
    dc_tagged_slab_t *slab, const void *elem, dc_qsbr_domain_t *domain,
    dc_local_slab_pool_t *pool, dc_slot_handle_t *out);
const void *dc_tagged_slab_get(
    dc_tagged_slab_t *slab, dc_slot_handle_t handle, const dc_qsbr_guard_t *guard);
bool dc_tagged_slab_retire_pooled(
    dc_tagged_slab_t *slab, dc_slot_handle_t handle, dc_qsbr_domain_t *domain,
    dc_local_slab_pool_t *pool);
static inline bool dc_tagged_slab_retire(
    dc_tagged_slab_t *s, dc_slot_handle_t h, dc_qsbr_domain_t *d) {
    return dc_tagged_slab_retire_pooled(s, h, d, NULL);
}
size_t dc_tagged_slab_drain_retired_pooled(
    dc_tagged_slab_t *slab, dc_qsbr_domain_t *domain, dc_local_slab_pool_t *pool);
void dc_tagged_slab_drain_pool_on_drop(dc_tagged_slab_t *slab, dc_local_slab_pool_t *pool);
size_t dc_tagged_slab_reclaim_scan(
    dc_tagged_slab_t *slab,
    dc_qsbr_domain_t *domain,
    size_t start_idx,
    size_t budget,
    size_t *out_next_cursor);

/* =========================================================================
 * 5. Wait-Free MPSC BoundedQueue (power-of-two capacity)
 * ========================================================================= */
typedef struct {
    DC_CACHE_ALIGN atomic_size_t tail;
    DC_CACHE_ALIGN atomic_size_t head;
    size_t capacity;
    size_t elem_size;
    atomic_uchar *states;
    uint8_t *data;
    dc_drop_fn drop_elem;
} dc_bounded_queue_t;

bool dc_bounded_queue_init(
    dc_bounded_queue_t *q, size_t capacity_pow2, size_t elem_size, dc_drop_fn drop_elem);
void dc_bounded_queue_destroy(dc_bounded_queue_t *q);
bool dc_bounded_queue_push(dc_bounded_queue_t *q, const void *item);
bool dc_bounded_queue_pop(dc_bounded_queue_t *q, void *out_item);

/* =========================================================================
 * 6. Masked SIMD Columnar Kernels (ARM64 NEON + Portable Scalar)
 * ========================================================================= */
typedef enum {
    DC_CMP_GT = 0,
    DC_CMP_GE = 1,
    DC_CMP_LT = 2,
    DC_CMP_LE = 3,
    DC_CMP_EQ = 4
} dc_cmp_op_t;

static inline bool dc_cmp_eval_u32(dc_cmp_op_t op, uint32_t lhs, uint32_t rhs) {
    switch (op) {
    case DC_CMP_GT: return lhs > rhs;
    case DC_CMP_GE: return lhs >= rhs;
    case DC_CMP_LT: return lhs < rhs;
    case DC_CMP_LE: return lhs <= rhs;
    case DC_CMP_EQ: return lhs == rhs;
    default: return false;
    }
}

#define dc_simd_backend_name() (DC_HAS_NEON ? "neon" : "scalar")
/* mode: 0=count, 1=sum, 2=filter, 3=min_valid, 4=max_valid */
uint64_t dc_simd_cmp_u32(
    const uint32_t *col, size_t col_len, const uint64_t *valid, size_t valid_words,
    dc_cmp_op_t op, uint32_t threshold, int mode, uint32_t *out, size_t out_cap,
    bool force_scalar);
size_t dc_simd_count_valid_u32(
    const uint32_t *col, size_t col_len, const uint64_t *valid, size_t valid_words);

#define dc_simd_count_cmp_u32(c, l, v, w, op, t) ((size_t)dc_simd_cmp_u32((c), (l), (v), (w), (op), (t), 0, NULL, 0u, false))
#define dc_simd_sum_cmp_u32(c, l, v, w, op, t) dc_simd_cmp_u32((c), (l), (v), (w), (op), (t), 1, NULL, 0u, false)
#define dc_simd_filter_cmp_u32(c, l, v, w, op, t, o, cap) ((size_t)dc_simd_cmp_u32((c), (l), (v), (w), (op), (t), 2, (o), (cap), false))
#define dc_simd_min_valid_u32(c, l, v, w, o) (dc_simd_cmp_u32((c), (l), (v), (w), DC_CMP_GE, 0u, 3, (o), 1u, false) != 0ULL)
#define dc_simd_max_valid_u32(c, l, v, w, o) (dc_simd_cmp_u32((c), (l), (v), (w), DC_CMP_GE, 0u, 4, (o), 1u, false) != 0ULL)

#ifdef __cplusplus
}
#endif

#endif /* DC_PRIM_H */
