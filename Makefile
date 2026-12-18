# Build a loadable DuckDB extension.
#   make            release build -> build/release/wacz.duckdb_extension
#   make debug      debug build   -> build/debug/wacz.duckdb_extension
#   make test       Rust tests + SQL tests against the release build

DUCKDB      ?= duckdb
PLATFORM    ?= $(shell $(DUCKDB) -no-agent -noheader -list -c "PRAGMA platform" 2>/dev/null)
EXT_VERSION ?= $(shell sed -n 's/^version = "\(.*\)"/\1/p' crates/duckdb-wacz/Cargo.toml)
CAPI        := v1.5.6
UNAME       := $(shell uname)
LIBEXT      := $(if $(filter Darwin,$(UNAME)),dylib,so)

.PHONY: release debug test test-rust test-sql corpus clean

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

corpus:
	uv run --python 3.12 --with warcio --with wacz python tests/corpus/make_corpus.py

clean:
	cargo clean
	rm -rf build
