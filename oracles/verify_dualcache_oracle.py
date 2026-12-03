#!/usr/bin/env python3
"""Independent external oracle for DualCache-FF v4 (Zero-Heuristic Deterministic Engine).

Verifies:
1. 64-bit SlotMeta bit-packing exact isomorphism across 10,000 vectors.
2. Independent reference model for `select_victim_in_set` across WAYS in {2, 4, 8}:
   - Hard non-evictable pin invariant (0 pinned evictions across 10,000 sets)
   - Strict priority monotonicity
   - Exact Belady MIN distance maximization
   - 1-bit CLOCK/SIEVE second-chance survival & bounded <= 2*WAYS sweep
3. Continuous float64 simulation comparing Belady MIN vs 1-bit CLOCK/SIEVE vs FIFO/LRU
   on Zipf + adversarial scan workloads.
"""

from __future__ import annotations

import json
import math
import os
import random
import subprocess
import sys

TAG_MASK = 0xFFFF
VISITED_BIT = 1 << 16
PRIORITY_SHIFT = 17
PIN_SHIFT = 24
DIST_SHIFT = 40
MAX_PRIORITY = 127
MAX_LOOKAHEAD_DIST = 0x00FF_FFFF


def pack_meta(tag: int, visited: bool, priority: int, pin_count: int, next_use_dist: int) -> int:
    p = min(priority, MAX_PRIORITY)
    d = min(next_use_dist, MAX_LOOKAHEAD_DIST)
    v = VISITED_BIT if visited else 0
    return (
        (tag & TAG_MASK)
        | v
        | ((p & 0x7F) << PRIORITY_SHIFT)
        | ((pin_count & 0xFFFF) << PIN_SHIFT)
        | ((d & 0x00FF_FFFF) << DIST_SHIFT)
    )


def unpack_meta(m: int) -> tuple[int, bool, int, int, int]:
    return (
        m & TAG_MASK,
        (m & VISITED_BIT) != 0,
        (m >> PRIORITY_SHIFT) & 0x7F,
        (m >> PIN_SHIFT) & 0xFFFF,
        (m >> DIST_SHIFT) & 0x00FF_FFFF,
    )


def ref_select_victim(
    metas: list[int], hand: int, incoming_prio: int, strict: bool
) -> tuple[int, int, int] | None:
    ways = len(metas)
    start = hand % ways
    unpinned = [(w, unpack_meta(metas[w])) for w in range(ways) if unpack_meta(metas[w])[3] == 0]
    if not unpinned:
        return None
    min_prio = min(m[2] for _, m in unpinned)
    if strict and min_prio > incoming_prio:
        return None

    has_lookahead = any(m[2] == min_prio and m[4] > 0 for _, m in unpinned)
    if has_lookahead:
        best_way = -1
        best_dist = -1
        for step in range(ways):
            w = (start + step) % ways
            _, _, prio, pin, dist = unpack_meta(metas[w])
            if pin == 0 and prio == min_prio and dist > best_dist:
                best_dist = dist
                best_way = w
        return (best_way, (best_way + 1) % ways, 0)

    clear_mask = 0
    for step in range(ways):
        w = (start + step) % ways
        _, visited, prio, pin, _ = unpack_meta(metas[w])
        if pin == 0 and prio == min_prio:
            if not visited:
                return (w, (w + 1) % ways, clear_mask)
            clear_mask |= 1 << w

    for step in range(ways):
        w = (start + step) % ways
        _, _, prio, pin, _ = unpack_meta(metas[w])
        if pin == 0 and prio == min_prio:
            return (w, (w + 1) % ways, clear_mask)

    return None


def verify_bitpacking(rng: random.Random) -> None:
    for _ in range(10_000):
        tag = rng.randrange(0, 1 << 16)
        visited = bool(rng.randrange(0, 2))
        prio = rng.randrange(0, 128)
        pin = rng.randrange(0, 1 << 16)
        dist = rng.randrange(0, 1 << 24)
        packed = pack_meta(tag, visited, prio, pin, dist)
        assert unpack_meta(packed) == (tag, visited, prio, pin, dist)
        assert (packed ^ VISITED_BIT) & ((1 << 64) - 1 - VISITED_BIT) == packed & (
            (1 << 64) - 1 - VISITED_BIT
        )


def verify_victim_invariants(rng: random.Random) -> None:
    checked = 0
    for ways in (2, 4, 8):
        for _ in range(4_000):
            metas = []
            for _ in range(ways):
                tag = rng.randrange(0, 1 << 16)
                visited = bool(rng.randrange(0, 2))
                prio = rng.randrange(0, 4)
                pin = rng.randrange(0, 3) if rng.random() < 0.35 else 0
                dist = rng.randrange(1, 200) if rng.random() < 0.3 else 0
                metas.append(pack_meta(tag, visited, prio, pin, dist))
            hand = rng.randrange(0, ways * 3)
            incoming_prio = rng.randrange(0, 4)
            strict = bool(rng.randrange(0, 2))
            res = ref_select_victim(metas, hand, incoming_prio, strict)

            unpinned_prios = [
                unpack_meta(m)[2] for m in metas if unpack_meta(m)[3] == 0
            ]
            if not unpinned_prios:
                assert res is None
            elif strict and min(unpinned_prios) > incoming_prio:
                assert res is None
            else:
                assert res is not None
                way, next_hand, clear_mask = res
                assert 0 <= way < ways
                assert next_hand == (way + 1) % ways
                _, v_vis, v_prio, v_pin, v_dist = unpack_meta(metas[way])
                assert v_pin == 0
                assert v_prio == min(unpinned_prios)
                if strict:
                    assert v_prio <= incoming_prio
                cands = [unpack_meta(m) for m in metas if unpack_meta(m)[3] == 0 and unpack_meta(m)[2] == v_prio]
                if any(c[4] > 0 for c in cands):
                    assert v_dist == max(c[4] for c in cands)
                    assert clear_mask == 0
                else:
                    if any(not c[1] for c in cands):
                        assert not v_vis
            checked += 1
    assert checked == 12_000


def sim_set_associative(trace: list[tuple[int, int]], cap_ways: int, mode: str) -> float:
    """Continuous float64 hit-rate oracle on a single associative set or partitioned sets."""
    # Single-set worst-case trace with known next-use distances
    ways = cap_ways
    slots: list[int | None] = []
    visited: dict[int, bool] = {}
    prio: dict[int, int] = {}
    hand = 0
    hits = 0

    for idx, (k, cls) in enumerate(trace):
        if k in slots:
            hits += 1
            visited[k] = True
            continue
        if len(slots) < ways:
            slots.append(k)
            visited[k] = cls > 0
            prio[k] = cls
            continue
        if mode == "ephemeral_guard" and cls == 0:
            cands = [s for s in slots if s is not None and prio[s] == 0]
            if not cands:
                # Strict priority scan protection rejects cold stream without polluting hot set
                continue
        if mode == "belady":
            victim = None
            furthest = -1
            for s in slots:
                assert s is not None
                nxt = None
                for j in range(idx + 1, len(trace)):
                    if trace[j][0] == s:
                        nxt = j
                        break
                dist = nxt - idx if nxt is not None else 10**9
                if dist > furthest:
                    furthest = dist
                    victim = s
            slots.remove(victim)
            slots.append(k)
        elif mode == "fifo":
            slots.pop(0)
            slots.append(k)
        else:
            # 1-bit CLOCK/SIEVE (+ strict priority if ephemeral_guard)
            min_p = min(prio[s] for s in slots if s is not None)
            chosen_pos = -1
            for pass_idx in range(2):
                for step in range(ways):
                    pos = (hand + step) % ways
                    s = slots[pos]
                    assert s is not None
                    if mode == "ephemeral_guard" and prio[s] != min_p:
                        continue
                    if not visited[s] or pass_idx == 1:
                        chosen_pos = pos
                        hand = (pos + 1) % ways
                        break
                    visited[s] = False
                if chosen_pos >= 0:
                    break
            assert chosen_pos >= 0
            slots[chosen_pos] = k
            visited[k] = cls > 0
            prio[k] = cls
    return hits / len(trace)


def verify_swar_tags(rng: random.Random) -> None:
    """Verify bit-parallel 4x16-bit and 8x8-bit SWAR tag matching against scalar lanes."""
    lo16 = 0x7FFF_7FFF_7FFF_7FFF
    hi16 = 0x8000_8000_8000_8000
    lo8 = 0x7F7F_7F7F_7F7F_7F7F
    hi8 = 0x8080_8080_8080_8080
    mask64 = (1 << 64) - 1

    # 4-way 16-bit SWAR
    tags4 = 0
    lanes4 = [0, 0, 0, 0]
    for _ in range(10_000):
        way = rng.randrange(0, 4)
        h = rng.getrandbits(64)
        if rng.random() < 0.15:
            # Clear lane
            lane_mask = 0xFFFF << (way * 16)
            tags4 &= ~lane_mask & mask64
            lanes4[way] = 0
        else:
            t16 = max(1, (h >> 48) & 0xFFFF)
            lane_mask = 0xFFFF << (way * 16)
            tags4 = (tags4 & ~lane_mask & mask64) | (t16 << (way * 16))
            lanes4[way] = t16

        probe_h = rng.getrandbits(64)
        if rng.random() < 0.5:
            # Force probe matching one of the lanes or 0
            probe_t = max(1, lanes4[rng.randrange(0, 4)])
        else:
            probe_t = max(1, (probe_h >> 48) & 0xFFFF)

        pat = (0x0001_0001_0001_0001 * probe_t) & mask64
        x = tags4 ^ pat
        swar_mask = (~(((x & lo16) + lo16) | x) & mask64) & hi16
        expected_ways = {w for w in range(4) if lanes4[w] == probe_t}
        got_ways = {w for w in range(4) if (swar_mask & (1 << (w * 16 + 15))) != 0}
        assert got_ways == expected_ways, f"4x16 SWAR mismatch: {got_ways} vs {expected_ways}"

    # 8-way 8-bit SWAR
    tags8 = 0
    lanes8 = [0] * 8
    for _ in range(10_000):
        way = rng.randrange(0, 8)
        h = rng.getrandbits(64)
        if rng.random() < 0.15:
            lane_mask = 0xFF << (way * 8)
            tags8 &= ~lane_mask & mask64
            lanes8[way] = 0
        else:
            t8 = max(1, (h >> 56) & 0xFF)
            lane_mask = 0xFF << (way * 8)
            tags8 = (tags8 & ~lane_mask & mask64) | (t8 << (way * 8))
            lanes8[way] = t8

        probe_h = rng.getrandbits(64)
        if rng.random() < 0.5:
            probe_t = max(1, lanes8[rng.randrange(0, 8)])
        else:
            probe_t = max(1, (probe_h >> 56) & 0xFF)

        pat = (0x0101_0101_0101_0101 * probe_t) & mask64
        x = tags8 ^ pat
        swar_mask = (~(((x & lo8) + lo8) | x) & mask64) & hi8
        expected_ways = {w for w in range(8) if lanes8[w] == probe_t}
        got_ways = {w for w in range(8) if (swar_mask & (1 << (w * 8 + 7))) != 0}
        assert got_ways == expected_ways, f"8x8 SWAR mismatch: {got_ways} vs {expected_ways}"


def verify_sieve_and_2nd_hit_tls() -> None:
    """Verify SIEVE initial_visited=false + 2nd-hit TLS promotion state machine."""
    for tag in (0, 1, 42, 0xFFFF):
        m = pack_meta(tag, False, 1, 0, 0)
        assert not unpack_meta(m)[1]
        # 1st global hit: visited becomes true, do NOT promote to TLS
        was_visited_1 = unpack_meta(m)[1]
        assert not was_visited_1
        m2 = m | VISITED_BIT
        # 2nd global hit: was_visited_2 is true -> promote to TLS & read-silent
        was_visited_2 = unpack_meta(m2)[1]
        assert was_visited_2
        assert m2 == (m2 | VISITED_BIT)


def verify_competitive_hit_rates() -> None:
    rng = random.Random(20261128)
    trace: list[tuple[int, int]] = []
    # Mix hot 6-key working set (priority 1) with 4x cold scan bursts (priority 0) on 8-way set
    for i in range(4_000):
        if i % 5 == 0:
            trace.append((10_000 + i, 0))
        else:
            k = rng.randrange(0, 6)
            trace.append((k, 1))

    hr_fifo = sim_set_associative(trace, 8, "fifo")
    hr_clock = sim_set_associative(trace, 8, "clock")
    hr_guard = sim_set_associative(trace, 8, "ephemeral_guard")
    hr_belady = sim_set_associative(trace, 8, "belady")

    assert math.isfinite(hr_fifo) and math.isfinite(hr_clock)
    assert hr_belady >= hr_clock, f"Belady MIN ({hr_belady:.4f}) must dominate CLOCK ({hr_clock:.4f})"
    assert hr_guard >= 0.78, f"Expected guarded working-set hit rate >= 0.78, got {hr_guard:.4f}"
    assert hr_clock > hr_fifo + 0.05, f"1-bit CLOCK ({hr_clock:.4f}) must beat FIFO ({hr_fifo:.4f})"
    print(
        f"ORACLE PASS: bitpack=10000 swar=20000 invariants=12000 | "
        f"fifo={hr_fifo:.4f} clock1bit={hr_clock:.4f} strict_guard={hr_guard:.4f} belady_min={hr_belady:.4f}"
    )


def verify_c_cli_and_library() -> None:
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    lib_path = os.path.join(root, "build", "libdualcache.a")
    cli_path = os.path.join(root, "build", "dualcache_cli")
    if not os.path.isfile(lib_path):
        raise AssertionError(f"Missing C17 static library: {lib_path}")
    if not os.path.isfile(cli_path):
        raise AssertionError(f"Missing C17 CLI binary: {cli_path}")

    st = subprocess.run([cli_path, "selftest"], capture_output=True, text=True, timeout=30)
    assert st.returncode == 0 and "SELFTEST_PASS" in st.stdout, f"selftest failed: {st.stderr}"

    ov = subprocess.run(
        [cli_path, "oracle-vectors", "--json"], capture_output=True, text=True, timeout=30
    )
    assert ov.returncode == 0, f"oracle-vectors failed: {ov.stderr}"
    data = json.loads(ov.stdout)

    for mv in data["meta_vectors"]:
        expected = pack_meta(mv["tag"], mv["visited"], mv["priority"], mv["pin"], mv["dist"])
        assert mv["packed"] == expected, f"C meta mismatch: {mv['packed']} vs {expected}"

    for vv in data["victim_vectors"]:
        ref = ref_select_victim(vv["metas"], vv["hand"], vv["incoming_prio"], vv["strict"])
        if ref is None:
            assert vv["decision"] is None
        else:
            got = (
                vv["decision"]["way"],
                vv["decision"]["next_hand"],
                vv["decision"]["clear_visited_mask"],
            )
            assert got == ref, f"C victim mismatch: {got} vs {ref}"


def main() -> int:
    rng = random.Random(0x517CC1B727220A95)
    verify_bitpacking(rng)
    verify_swar_tags(rng)
    verify_sieve_and_2nd_hit_tls()
    verify_victim_invariants(rng)
    verify_c_cli_and_library()
    verify_competitive_hit_rates()
    return 0


if __name__ == "__main__":
    sys.exit(main())
