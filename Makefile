# DualCache-FF v6.0.0 — Pure C17 Zero-Heuristic Deterministic Single-Copy Cache

CC ?= cc
AR ?= ar
INFO_DIR ?= ../INFO
INFO_LIB := $(INFO_DIR)/build/libinfo.a
CFLAGS := -std=c17 -O2 -Wall -Wextra -Werror -Iinclude -I../FLOW/sdk -I$(INFO_DIR)/include
GPR_CFLAGS := $(CFLAGS) -mgeneral-regs-only -fno-jump-tables
LDFLAGS := -lpthread -lm

LEAN ?= $(shell command -v lean || echo $(HOME)/.elan/bin/lean)
LEANCHECKER ?= $(shell command -v leanchecker || echo $(HOME)/.elan/bin/leanchecker)
PYTHON ?= python3
AUDITOR ?= $(shell command -v auditor || echo $(HOME)/.local/bin/auditor)
JOBS ?= 4

BUILD_DIR := build
OBJ_DIR := $(BUILD_DIR)/obj
BUILD_LEAN := $(abspath $(BUILD_DIR)/lean)
OLEANS := $(BUILD_LEAN)/DualCache/Theory.olean $(BUILD_LEAN)/DualCache/V5Theorems.olean $(BUILD_LEAN)/DualCache/Wave5Cert.olean $(BUILD_LEAN)/DualCache.olean
LEAN_CHECKS := $(BUILD_LEAN)/DualCache/Theory.checked $(BUILD_LEAN)/DualCache/V5Theorems.checked $(BUILD_LEAN)/DualCache/Wave5Cert.checked $(BUILD_LEAN)/DualCache.checked

LIB_SRCS := csrc/dc_slab.c csrc/dc_tiers.c csrc/dc_engine.c csrc/dc_radix.c csrc/dc_timer.c csrc/dc_cold_tier.c csrc/dc_kv_superpos.c
LIB_OBJS := $(patsubst csrc/%.c,$(OBJ_DIR)/%.o,$(LIB_SRCS))
LIB_OUT := $(BUILD_DIR)/libdualcache.a
CLI_OUT := $(BUILD_DIR)/dualcache_cli
TEST_OUT := $(BUILD_DIR)/dc_tests

.PHONY: all build lean fast-lean test oracle audit verify verify-all fast-verify clean

all: build test

$(OBJ_DIR):
	@mkdir -p $(OBJ_DIR)

$(OBJ_DIR)/dc_tiers.o: csrc/dc_tiers.c include/dc_prim.h include/dualcache.h | $(OBJ_DIR)
	$(CC) $(GPR_CFLAGS) -c $< -o $@

$(OBJ_DIR)/dc_engine.o: csrc/dc_engine.c include/dc_prim.h include/dualcache.h | $(OBJ_DIR)
	$(CC) $(GPR_CFLAGS) -c $< -o $@

$(OBJ_DIR)/dc_radix.o: csrc/dc_radix.c include/dc_prim.h include/dualcache.h | $(OBJ_DIR)
	$(CC) $(GPR_CFLAGS) -c $< -o $@

$(OBJ_DIR)/dc_timer.o: csrc/dc_timer.c include/dc_prim.h include/dualcache.h | $(OBJ_DIR)
	$(CC) $(GPR_CFLAGS) -c $< -o $@

$(OBJ_DIR)/%.o: csrc/%.c include/dc_prim.h include/dualcache.h | $(OBJ_DIR)
	$(CC) $(CFLAGS) -c $< -o $@

$(INFO_LIB):
	$(MAKE) -C $(INFO_DIR) build/libinfo.a

$(LIB_OUT): $(LIB_OBJS)
	$(AR) rcs $@ $^

$(CLI_OUT): csrc/dc_cli.c $(LIB_OUT) $(INFO_LIB) include/dc_prim.h include/dualcache.h include/dc_kv_superpos.h
	$(CC) $(CFLAGS) $< $(LIB_OUT) $(INFO_LIB) $(LDFLAGS) -o $@

$(TEST_OUT): tests/dc_tests.c $(LIB_OUT) $(INFO_LIB) include/dc_prim.h include/dualcache.h include/dc_kv_superpos.h
	$(CC) $(CFLAGS) $< $(LIB_OUT) $(INFO_LIB) $(LDFLAGS) -o $@

build: $(LIB_OUT) $(CLI_OUT) $(TEST_OUT)

$(BUILD_LEAN)/DualCache/%.checked: $(BUILD_LEAN)/DualCache/%.olean
	LEAN_PATH="$(BUILD_LEAN)" $(LEANCHECKER) DualCache.$* && touch $@

$(BUILD_LEAN)/DualCache.checked: $(BUILD_LEAN)/DualCache.olean
	LEAN_PATH="$(BUILD_LEAN)" $(LEANCHECKER) DualCache && touch $@

fast-lean: $(LEAN_CHECKS)
	@echo "[GATE hygiene] Ensuring zero sorry / axiom / native_decide..."
	@! grep -rnE '\b(sorry|axiom|native_decide|set_option)\b' DualCache DualCache.lean
	@echo "[PASS] Pure-Init Lean 4 proofs verified (incremental)."

lean: $(OLEANS)
	@echo "[GATE leanchecker] Verifying DualCache.olean & DualCache.Wave5Cert..."
	@printf '%s\n' DualCache DualCache.Wave5Cert | xargs -P $(JOBS) -I {} sh -c 'LEAN_PATH="$(BUILD_LEAN)" "$(LEANCHECKER)" "$$1" || exit 255' _ {}
	@echo "[GATE hygiene] Ensuring zero sorry / axiom / native_decide..."
	@! grep -rnE '\b(sorry|axiom|native_decide|set_option)\b' DualCache DualCache.lean
	@echo "[PASS] Pure-Init Lean 4 proofs verified."

$(BUILD_LEAN)/DualCache/Theory.olean: DualCache/Theory.lean
	@mkdir -p $(BUILD_LEAN)/DualCache
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

$(BUILD_LEAN)/DualCache/V5Theorems.olean: DualCache/V5Theorems.lean
	@mkdir -p $(BUILD_LEAN)/DualCache
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

$(BUILD_LEAN)/DualCache/Wave5Cert.olean: DualCache/Wave5Cert.lean $(BUILD_LEAN)/DualCache/Theory.olean
	@mkdir -p $(BUILD_LEAN)/DualCache
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

$(BUILD_LEAN)/DualCache.olean: DualCache.lean $(BUILD_LEAN)/DualCache/Theory.olean $(BUILD_LEAN)/DualCache/V5Theorems.olean $(BUILD_LEAN)/DualCache/Wave5Cert.olean
	@mkdir -p $(BUILD_LEAN)
	LEAN_PATH="$(BUILD_LEAN)" $(LEAN) -DwarningAsError=true -R . -o $@ $<

test: build
	./$(TEST_OUT)
	./$(CLI_OUT) selftest
	./$(CLI_OUT) kv-superpos-bench

oracle: build
	$(PYTHON) oracles/verify_dualcache_oracle.py

audit: build
	$(AUDITOR) scan -C . --bugs
	$(AUDITOR) bug csrc/dc_kv_superpos.c -Iinclude -I../FLOW/sdk -I$(INFO_DIR)/include --check-nsw --strict

verify: verify-all

verify-all: lean build test oracle audit
	@echo "[ALL GATES PASSED] DualCache-FF v6.0.0 C17 verification complete."

fast-verify: fast-lean build test oracle audit
	@echo "[ALL GATES PASSED] DualCache-FF v6.0.0 C17 verification complete (incremental fast-verify)."

clean:
	rm -rf $(BUILD_DIR)
