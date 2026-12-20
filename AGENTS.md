# Notes for coding agents

See README.md for what the extension does and how the repository is laid out, and `duckdb-wacz-plan.md` for the roadmap.

## Commands

- `make test` runs the Rust tests, builds the extension, and runs the SQL tests in `tests/sql/`.
- `make fuzz` fuzzes wacz-core (needs nightly Rust and `cargo install cargo-fuzz`). `FUZZ_TIME=<seconds>` sets the time per target; `make fuzz-lines` or `make fuzz-wacz_open` runs one target.
- `make corpus` regenerates the fixtures in `tests/data` (needs `uv`).

## Input is untrusted

WACZ files come from anywhere on the web, and the extension runs inside the user's DuckDB process. A malformed or hostile file must produce an error, never a panic, a hang, or a huge allocation.

- **Fuzz every input path.** `crates/wacz-core/tests/fuzz_coverage.rs` fails when a public wacz-core function isn't called from a target in `fuzz/fuzz_targets/`. When you add a parser or reader, call it from a fuzz target (`lines.rs` for line parsers, `record.rs` for WARC record parsing, `wacz_open.rs` for whole-archive readers). For an accessor that parses nothing, or a helper that a fuzzed function already calls, add it to `NOT_FUZZED_DIRECTLY` in that test, with the reason.
- **Bound every size that comes from the file.** Lengths, counts, and offsets read from a WACZ must be checked against a limit before allocating (see `MAX_CENTRAL_DIR`, `MAX_DATAPACKAGE`, `MAX_LINE`). Decompressed data can be far larger than the file, so a limit on compressed size isn't enough.
- **Use checked arithmetic on values from the file**, or bound them first. Release builds don't check for overflow, so an overflow there silently produces a wrong value instead of panicking.
- After changing parsing code, run `make fuzz` for a few minutes. Any crash input it saves under `fuzz/artifacts/` becomes a unit test once fixed.

## The DuckDB adapter

`crates/duckdb-wacz` calls DuckDB's C API directly. DuckDB's C++ exceptions abort the process if they unwind into Rust, so check for NULL before reading a value (see `value_string` in `table.rs`). A new table function needs SQL tests in `tests/sql/`, including how it handles bad arguments.
