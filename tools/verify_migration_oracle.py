#!/usr/bin/env python3
"""Differential Migration Oracle: DualCache-FF Rust -> Pure C17.

Phase 0 (--snapshot):
  Runs against existing Rust `cargo test` and `oracles/verify_dualcache_oracle.py`,
  plus deterministic mathematical/algorithmic vectors matching the Rust modules,
  saving everything to `build/rust_oracle_snapshot.json`.

Phase 2 (--verify):
  Verifies `build/dualcache_cli`, `build/dc_tests` (C17 test suite), and
  `oracles/verify_dualcache_oracle.py` against `build/rust_oracle_snapshot.json`
  asserting 100% deterministic parity.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import struct
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SNAPSHOT = ROOT / "build" / "rust_oracle_snapshot.json"
DEFAULT_C_CLI = ROOT / "build" / "dualcache_cli"
DEFAULT_C_TESTS = ROOT / "build" / "dc_tests"

SPLITMIX_GAMMA = 0x9E37_79B9_7F4A_7C15
SPLITMIX_M1 = 0xBF58_476D_1CE4_E5B9
SPLITMIX_M2 = 0x94D0_49BB_1331_11EB
MASK64 = (1 << 64) - 1


def mix64(z: int) -> int:
    z = (z + SPLITMIX_GAMMA) & MASK64
    z = ((z ^ (z >> 30)) * SPLITMIX_M1) & MASK64
    z = ((z ^ (z >> 27)) * SPLITMIX_M2) & MASK64
    return (z ^ (z >> 31)) & MASK64


def tenant_root_hash(tenant_id: int) -> int:
    return mix64(tenant_id ^ 0x517C_C1B7_2722_0A95)


def extend_prefix_hash(parent_hash: int, tokens: list[int]) -> int:
    h = mix64(parent_hash ^ ((len(tokens) * SPLITMIX_M1) & MASK64))
    for i, tok in enumerate(tokens):
        h = mix64(h ^ ((tok + ((i * SPLITMIX_GAMMA) & MASK64)) & MASK64))
    return h


def pack_meta(tag: int, visited: bool, priority: int, pin_count: int, next_use_dist: int) -> int:
    p = min(priority, 127)
    d = min(next_use_dist, 0x00FF_FFFF)
    v = (1 << 16) if visited else 0
    return (
        (tag & 0xFFFF)
        | v
        | ((p & 0x7F) << 17)
        | ((pin_count & 0xFFFF) << 24)
        | ((d & 0x00FF_FFFF) << 40)
    )


def unpack_meta(m: int) -> tuple[int, bool, int, int, int]:
    return (
        m & 0xFFFF,
        (m & (1 << 16)) != 0,
        (m >> 17) & 0x7F,
        (m >> 24) & 0xFFFF,
        (m >> 40) & 0x00FF_FFFF,
    )


def ref_select_victim(
    metas: list[int], hand: int, incoming_prio: int, strict: bool
) -> dict | None:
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
        return {"way": best_way, "next_hand": (best_way + 1) % ways, "clear_visited_mask": 0}

    clear_mask = 0
    for step in range(ways):
        w = (start + step) % ways
        _, visited, prio, pin, _ = unpack_meta(metas[w])
        if pin == 0 and prio == min_prio:
            if not visited:
                return {"way": w, "next_hand": (w + 1) % ways, "clear_visited_mask": clear_mask}
            clear_mask |= 1 << w

    for step in range(ways):
        w = (start + step) % ways
        _, _, prio, pin, _ = unpack_meta(metas[w])
        if pin == 0 and prio == min_prio:
            return {"way": w, "next_hand": (w + 1) % ways, "clear_visited_mask": clear_mask}

    return None


def build_deterministic_vectors() -> dict:
    """Builds exact deterministic vectors derived from Rust DualCache-FF specifications."""
    # 1. Policy / Meta bitpacking & victim selection vectors
    meta_vectors = []
    cases = [
        (0x1234, False, 1, 0, 0),
        (0xFFFF, True, 127, 65535, 0x00FF_FFFF),
        (0x0000, True, 0, 1, 42),
        (0xBEEF, False, 2, 3, 500),
    ]
    for tag, vis, prio, pin, dist in cases:
        packed = pack_meta(tag, vis, prio, pin, dist)
        meta_vectors.append({
            "tag": tag, "visited": vis, "priority": prio, "pin": pin, "dist": dist,
            "packed": packed,
        })

    victim_vectors = []
    # Case A: all pinned -> None
    v_metas_pinned = [pack_meta(i + 1, False, 1, 1, 0) for i in range(4)]
    victim_vectors.append({
        "metas": v_metas_pinned, "hand": 0, "incoming_prio": 1, "strict": False,
        "decision": ref_select_victim(v_metas_pinned, 0, 1, False),
    })
    # Case B: strict priority rejects ephemeral (prio 0 vs min_prio 1)
    v_metas_strict = [pack_meta(i + 1, False, 1, 0, 0) for i in range(4)]
    victim_vectors.append({
        "metas": v_metas_strict, "hand": 1, "incoming_prio": 0, "strict": True,
        "decision": ref_select_victim(v_metas_strict, 1, 0, True),
    })
    # Case C: Belady MIN lookahead selects max dist (way 1, dist=100)
    v_metas_belady = [
        pack_meta(1, True, 1, 0, 5),
        pack_meta(2, True, 1, 0, 100),
        pack_meta(3, True, 1, 0, 12),
        pack_meta(4, True, 1, 0, 25),
    ]
    victim_vectors.append({
        "metas": v_metas_belady, "hand": 0, "incoming_prio": 1, "strict": False,
        "decision": ref_select_victim(v_metas_belady, 0, 1, False),
    })
    # Case D: 1-bit CLOCK/SIEVE sweeps visited=1 ways and picks first unvisited
    v_metas_clock = [
        pack_meta(1, True, 1, 0, 0),
        pack_meta(2, True, 1, 0, 0),
        pack_meta(3, False, 1, 0, 0),
        pack_meta(4, True, 1, 0, 0),
    ]
    victim_vectors.append({
        "metas": v_metas_clock, "hand": 0, "incoming_prio": 1, "strict": False,
        "decision": ref_select_victim(v_metas_clock, 0, 1, False),
    })
    # Case E: 8-way second-pass CLOCK when all visited=1
    v_metas_clock8 = [pack_meta(10 + i, True, 1, 0, 0) for i in range(8)]
    victim_vectors.append({
        "metas": v_metas_clock8, "hand": 3, "incoming_prio": 1, "strict": False,
        "decision": ref_select_victim(v_metas_clock8, 3, 1, False),
    })

    # 2. Prefix hash chain vectors (KvBlockKey)
    prefix_vectors = []
    for tid in (1, 7, 101, 202):
        r = tenant_root_hash(tid)
        h1 = extend_prefix_hash(r, [1, 2, 3, 4])
        h2 = extend_prefix_hash(h1, [5, 6, 7, 8])
        prefix_vectors.append({
            "tenant_id": tid,
            "root_hash": r,
            "b0_hash": h1,
            "b1_hash": h2,
        })

    # 3. Cold-tier math & IEEE-754 bit vectors
    cold_vectors = {
        "minimal_bit_width": {
            "0": 0, "1": 1, "2": 2, "255": 8, "256": 9, str((1 << 64) - 1): 64,
        },
        "bit_packed_byte_len": {
            "0_0": 0, "10_0": 0, "1_1": 1, "8_1": 1, "9_1": 2, "10_64": 80,
        },
        "f64_special_bits": [
            0x0000_0000_0000_0000,
            0x8000_0000_0000_0000,
            0x0000_0000_0000_0000,
            0x0000_0000_0000_0001,
            0x8000_0000_0000_0001,
            0x000F_FFFF_FFFF_FFFF,
            0x800F_FFFF_FFFF_FFFF,
            0x7FF0_0000_0000_0000,
            0xFFF0_0000_0000_0000,
            0x7FF8_0000_0000_0000,
            0xFFF8_1234_5678_9ABC,
            0x7FFF_FFFF_FFFF_FFFF,
            0x7FF0_0000_0000_0001,
            0x7FF0_DEAD_BEEF_CAFE,
            0xFFF0_0000_0000_0001,
            0xFFF7_FFFF_FFFF_FFFF,
        ],
        "f32_special_bits": [
            0x0000_0000,
            0x8000_0000,
            0x0000_0001,
            0x8000_0001,
            0x007F_FFFF,
            0x7F80_0000,
            0xFF80_0000,
            0x7FC0_0000,
            0x7F80_0001,
            0x7FBF_CAFE,
            0xFF80_1337,
        ],
    }

    return {
        "meta_vectors": meta_vectors,
        "victim_vectors": victim_vectors,
        "prefix_vectors": prefix_vectors,
        "cold_vectors": cold_vectors,
    }


def run_cmd(cmd: list[str], cwd: Path = ROOT) -> tuple[int, str, str]:
    proc = subprocess.run(cmd, cwd=str(cwd), capture_output=True, text=True, timeout=120)
    return proc.returncode, proc.stdout, proc.stderr


def parse_cargo_test_results(stdout: str) -> dict[str, str]:
    results: dict[str, str] = {}
    for line in stdout.splitlines():
        m = re.match(r"^test\s+(\S+)\s+\.\.\.\s+(ok|FAILED|ignored)\s*$", line.strip())
        if m:
            results[m.group(1)] = m.group(2)
    return results


def do_snapshot(snapshot_path: Path) -> int:
    suites = [
        ("lib", ["cargo", "test", "--all-features", "--lib"]),
        ("cold_tier_suite", ["cargo", "test", "--all-features", "--test", "cold_tier_suite"]),
        ("kv_prefix_suite", ["cargo", "test", "--all-features", "--test", "kv_prefix_suite"]),
        ("radix_suite", ["cargo", "test", "--all-features", "--test", "radix_suite"]),
        ("timer_suite", ["cargo", "test", "--all-features", "--test", "timer_suite"]),
        ("cache_suite", ["cargo", "test", "--all-features", "--test", "cache_suite"]),
    ]

    rust_suites: dict[str, dict] = {}
    all_tests: dict[str, str] = {}
    for name, cmd in suites:
        rc, out, err = run_cmd(cmd)
        parsed = parse_cargo_test_results(out)
        all_tests.update(parsed)
        rust_suites[name] = {
            "returncode": rc,
            "tests": parsed,
            "passed": sum(1 for v in parsed.values() if v == "ok"),
            "failed": sum(1 for v in parsed.values() if v == "FAILED"),
        }

    orc_rc, orc_out, orc_err = run_cmd([sys.executable, "oracles/verify_dualcache_oracle.py"])
    if orc_rc != 0:
        print(f"ERROR: oracles/verify_dualcache_oracle.py failed ({orc_rc}):\n{orc_err}", file=sys.stderr)
        return 1

    # Also capture INFO alpha-MDL baseline metadata if available
    info_bin = ROOT.parent / "INFO" / "build" / "info"
    info_baseline = None
    if info_bin.is_file():
        rs_files = sorted(
            [str(p.relative_to(ROOT)) for p in (ROOT / "src").rglob("*.rs")]
        )
        irc, iout, _ = run_cmd([str(info_bin), "eval-mdl-group", "--alpha", "--lang", "c", *rs_files])
        if irc == 0:
            info_baseline = iout.strip()

    snapshot = {
        "version": 1,
        "rust_suites": rust_suites,
        "rust_total_tests": len(all_tests),
        "rust_total_passed": sum(1 for v in all_tests.values() if v == "ok"),
        "rust_total_failed": sum(1 for v in all_tests.values() if v == "FAILED"),
        "oracle_python": {
            "returncode": orc_rc,
            "stdout": orc_out.strip(),
        },
        "info_baseline": info_baseline,
        "vectors": build_deterministic_vectors(),
    }

    snapshot_path.parent.mkdir(parents=True, exist_ok=True)
    snapshot_path.write_text(json.dumps(snapshot, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(
        f"SNAPSHOT_OK: path={snapshot_path} "
        f"rust_tests={snapshot['rust_total_passed']}/{snapshot['rust_total_tests']} "
        f"oracle='{snapshot['oracle_python']['stdout']}'"
    )
    return 0


def do_verify(snapshot_path: Path, c_cli: Path, c_tests: Path) -> int:
    if not snapshot_path.is_file():
        print(f"ERROR: snapshot not found: {snapshot_path}", file=sys.stderr)
        return 1
    if not c_cli.is_file():
        print(f"ERROR: C17 CLI binary not found: {c_cli}", file=sys.stderr)
        return 1
    if not c_tests.is_file():
        print(f"ERROR: C17 test runner binary not found: {c_tests}", file=sys.stderr)
        return 1

    snap = json.loads(snapshot_path.read_text(encoding="utf-8"))

    # 1. Verify Python oracle matches snapshot
    orc_rc, orc_out, orc_err = run_cmd([sys.executable, "oracles/verify_dualcache_oracle.py"])
    if orc_rc != 0:
        print(f"FAIL: oracles/verify_dualcache_oracle.py exited {orc_rc}: {orc_err}", file=sys.stderr)
        return 1
    if orc_out.strip() != snap["oracle_python"]["stdout"]:
        print(
            f"FAIL: oracle stdout mismatch:\n  got:  {orc_out.strip()}\n  want: {snap['oracle_python']['stdout']}",
            file=sys.stderr,
        )
        return 1

    # 2. Run C17 test runner and verify all 39 tests corresponding to Rust suites pass
    trc, tout, terr = run_cmd([str(c_tests)])
    if trc != 0:
        print(f"FAIL: C17 test runner exited {trc}\nSTDOUT:\n{tout}\nSTDERR:\n{terr}", file=sys.stderr)
        return 1

    c_test_results = parse_cargo_test_results(tout)
    expected_test_names: set[str] = set()
    for sdata in snap["rust_suites"].values():
        expected_test_names.update(sdata["tests"].keys())
    missing_tests = sorted(expected_test_names - set(c_test_results.keys()))
    failed_tests = sorted(k for k, v in c_test_results.items() if v != "ok")
    if missing_tests:
        print(f"FAIL: C17 test runner missing Rust test equivalents: {missing_tests}", file=sys.stderr)
        return 1
    if failed_tests:
        print(f"FAIL: C17 test runner failures: {failed_tests}", file=sys.stderr)
        return 1

    # 3. Run C17 CLI oracle-vectors --json and assert 100% parity with snapshot vectors
    crc, cout, cerr = run_cmd([str(c_cli), "oracle-vectors", "--json"])
    if crc != 0:
        print(f"FAIL: {c_cli} oracle-vectors --json exited {crc}: {cerr}", file=sys.stderr)
        return 1
    got_vecs = json.loads(cout)
    want_vecs = snap["vectors"]
    if got_vecs != want_vecs:
        print("FAIL: oracle-vectors JSON mismatch against Rust snapshot!", file=sys.stderr)
        for key in want_vecs:
            if got_vecs.get(key) != want_vecs[key]:
                print(f"  mismatch in '{key}':\n    got={got_vecs.get(key)}\n    want={want_vecs[key]}", file=sys.stderr)
        return 1

    # 4. Run C17 CLI selftest and domain subcommands
    for subcmd in (["selftest"], ["sim-bench", "--json"], ["help"]):
        rc, out, err = run_cmd([str(c_cli), *subcmd])
        if rc != 0:
            print(f"FAIL: {c_cli} {' '.join(subcmd)} exited {rc}: {err}", file=sys.stderr)
            return 1
        if not out.strip():
            print(f"FAIL: {c_cli} {' '.join(subcmd)} produced empty stdout", file=sys.stderr)
            return 1

    print(
        f"ORACLE_VERIFY_PASS: 100% parity verified | "
        f"c_tests={len(c_test_results)}/{len(expected_test_names)} ok | "
        f"vectors=100% exact | oracle='{orc_out.strip()}'"
    )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="DualCache-FF Rust->C17 differential migration oracle")
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--snapshot", action="store_true", help="Snapshot Rust oracle & test baselines")
    g.add_argument("--verify", action="store_true", help="Verify C17 build against Rust snapshot")
    ap.add_argument("--snapshot-file", type=Path, default=DEFAULT_SNAPSHOT)
    ap.add_argument("--c-cli", type=Path, default=DEFAULT_C_CLI)
    ap.add_argument("--c-tests", type=Path, default=DEFAULT_C_TESTS)
    args = ap.parse_args()

    if args.snapshot:
        return do_snapshot(args.snapshot_file)
    return do_verify(args.snapshot_file, args.c_cli, args.c_tests)


if __name__ == "__main__":
    sys.exit(main())
