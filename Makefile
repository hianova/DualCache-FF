# DualCache-FF v6.0.0 — Zero-Heuristic Deterministic Single-Copy Cache

LEAN ?= $(shell command -v lean || echo $(HOME)/.elan/bin/lean)
LEANCHECKER ?= $(shell command -v leanchecker || echo $(HOME)/.elan/bin/leanchecker)
CARGO ?= cargo
PYTHON ?= python3

BUILD_LEAN := $(abspath build/lean)
OLEANS := $(BUILD_LEAN)/DualCache/Theory.olean $(BUILD_LEAN)/DualCache/V5Theorems.olean $(BUILD_LEAN)/DualCache.olean

.PHONY: all lean check test clippy oracle verify-all clean

all: lean test

lean: $(OLEANS)
	@echo "[GATE leanchecker] Verifying DualCache.olean..."
	LEAN_PATH="$(BUILD_LEAN)" $(LEANCHECKER) DualCache
	@echo "[GATE hygiene] Ensuring zero sorry / axiom / native_decide..."
	@! grep -rnE '\b(sorry|axiom|native_decide)\b' DualCache DualCache.lean
	@echo "[PASS] Pure-Init Lean 4 proofs verified."

$(BUILD_LEAN)/DualCache/Theory.olean: DualCache/Theory.lean
	@mkdir -p $(BUILD_LEAN)/DualCache
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

$(BUILD_LEAN)/DualCache/V5Theorems.olean: DualCache/V5Theorems.lean
	@mkdir -p $(BUILD_LEAN)/DualCache
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

$(BUILD_LEAN)/DualCache.olean: DualCache.lean $(BUILD_LEAN)/DualCache/Theory.olean $(BUILD_LEAN)/DualCache/V5Theorems.olean
	@mkdir -p $(BUILD_LEAN)
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

check:
	$(CARGO) check --no-default-features
	$(CARGO) check --no-default-features --features alloc

test: check
	$(CARGO) test --all-features

clippy:
	$(CARGO) clippy --all-targets --all-features -- -D warnings

oracle:
	$(PYTHON) oracles/verify_dualcache_oracle.py

verify-all: lean test clippy oracle
	@echo "[ALL GATES PASSED] DualCache-FF v6.0.0 Zero-Heuristic verification complete."

clean:
	rm -rf build
