# Build a loadable DuckDB extension.
#   make            release build -> build/release/wacz.duckdb_extension
#   make debug      debug build   -> build/debug/wacz.duckdb_extension
#   make test       Rust tests + SQL tests against the release build
#   make fuzz       fuzz wacz-core (needs nightly and cargo-fuzz; FUZZ_TIME=seconds per target)

DUCKDB      ?= duckdb
PLATFORM    ?= $(shell $(DUCKDB) -no-agent -noheader -list -c "PRAGMA platform" 2>/dev/null)
EXT_VERSION ?= $(shell sed -n 's/^version = "\(.*\)"/\1/p' crates/duckdb-wacz/Cargo.toml)
CAPI        := v1.5.6
FUZZ_TIME   ?= 60
UNAME       := $(shell uname)
LIBEXT      := $(if $(filter Darwin,$(UNAME)),dylib,so)

.PHONY: release debug test test-rust test-sql fuzz corpus clean

release:
	cargo build --release -p duckdb-wacz
	mkdir -p build/release
	python3 scripts/package_extension.py target/release/libwacz.$(LIBEXT) build/release/wacz.duckdb_extension $(PLATFORM) v$(EXT_VERSION) $(CAPI)

debug:
	cargo build -p duckdb-wacz
	mkdir -p build/debug
	python3 scripts/package_extension.py target/debug/libwacz.$(LIBEXT) build/debug/wacz.duckdb_extension $(PLATFORM) v$(EXT_VERSION) $(CAPI)

test: test-rust test-sql

test-rust:
	cargo test --workspace

test-sql: release
	DUCKDB=$(DUCKDB) python3 tests/sql/run.py build/release/wacz.duckdb_extension

# New inputs go to fuzz/corpus (git-ignored); crashes to fuzz/artifacts.
# The WACZ target is seeded with the test fixtures so mutations start from
# valid archives. The RSS limit turns runaway allocations into failures, and
# -timeout reports any single input that takes over 10 seconds.
FUZZ_TARGETS          := wacz_open lines record
FUZZ_SEEDS_wacz_open  := ../tests/data
FUZZ_FLAGS_wacz_open  := -max_len=1048576 -rss_limit_mb=2048
FUZZ_SEEDS_lines      := seeds/lines
FUZZ_SEEDS_record     := seeds/record

fuzz: $(addprefix fuzz-,$(FUZZ_TARGETS))

fuzz-%:
	mkdir -p fuzz/corpus/$*
	cd fuzz && cargo +nightly fuzz run $* corpus/$* $(FUZZ_SEEDS_$*) -- \
		-max_total_time=$(FUZZ_TIME) -timeout=10 $(FUZZ_FLAGS_$*)

corpus:
	uv run --python 3.12 --with warcio --with wacz python tests/corpus/make_corpus.py

clean:
	cargo clean
	rm -rf build
