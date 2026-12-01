RUSTC ?= rustc
RUSTFLAGS = --edition 2024 -C opt-level=3 -C target-cpu=native -D warnings

BUILD_DIR = ../build

BIN_ATOMICS  = $(BUILD_DIR)/01_m1_atomics_probe
JSON_ATOMICS = $(BUILD_DIR)/01_m1_atomics.json

BIN_RECLAIM  = $(BUILD_DIR)/02_reclaim_probe
JSON_RECLAIM = $(BUILD_DIR)/02_reclaim_results.json

BIN_TAGS     = $(BUILD_DIR)/03_tag_lookup_probe
JSON_TAGS    = $(BUILD_DIR)/03_tag_lookup.json

BIN_EVICTION  = $(BUILD_DIR)/04_eviction_hitrate_probe
JSON_EVICTION = $(BUILD_DIR)/04_eviction_hitrate.json

BIN_ABLATION  = $(BUILD_DIR)/05_e2e_readpath_ablation
JSON_ABLATION = $(BUILD_DIR)/05_e2e_ablation.json

.PHONY: all run-atomics run-reclaim run-tags run-eviction run-ablation run-all clean

all: $(BIN_ATOMICS) $(BIN_RECLAIM) $(BIN_TAGS) $(BIN_EVICTION) $(BIN_ABLATION)

$(BIN_ATOMICS): 01_m1_atomics_probe.rs Makefile
	@mkdir -p $(BUILD_DIR)
	$(RUSTC) $(RUSTFLAGS) $< -o $@

$(BIN_RECLAIM): 02_reclaim_probe.rs Makefile
	@mkdir -p $(BUILD_DIR)
	$(RUSTC) $(RUSTFLAGS) $< -o $@

$(BIN_TAGS): 03_tag_lookup_probe.rs Makefile
	@mkdir -p $(BUILD_DIR)
	$(RUSTC) $(RUSTFLAGS) $< -o $@

$(BIN_EVICTION): 04_eviction_hitrate_probe.rs Makefile
	@mkdir -p $(BUILD_DIR)
	$(RUSTC) $(RUSTFLAGS) $< -o $@

$(BIN_ABLATION): 05_e2e_readpath_ablation.rs Makefile
	@mkdir -p $(BUILD_DIR)
	$(RUSTC) $(RUSTFLAGS) $< -o $@

run-atomics: $(BIN_ATOMICS)
	$(BIN_ATOMICS) --json $(JSON_ATOMICS)

run-reclaim: $(BIN_RECLAIM)
	$(BIN_RECLAIM) --json $(JSON_RECLAIM)

run-tags: $(BIN_TAGS)
	$(BIN_TAGS) --json $(JSON_TAGS)

run-eviction: $(BIN_EVICTION)
	$(BIN_EVICTION) --json $(JSON_EVICTION)

run-ablation: $(BIN_ABLATION)
	$(BIN_ABLATION) --json $(JSON_ABLATION)

run-all: run-atomics run-reclaim run-tags run-eviction run-ablation

clean:
	rm -rf $(BUILD_DIR)
