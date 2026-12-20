# duckdb-wacz: implementation plan

Draft, December 2026. Revised 2026-12-18 after review and Milestone 1.

A DuckDB extension, written in Rust, for querying WACZ files and multi-WACZ collections, locally or remotely over HTTP/S3, on demand.

## Goals

**Audience:** data scientists and archivists who want to understand what a crawl captured, report on it, and find where it went wrong.

**Principles**

- **Index-first.** The CDXJ, page lists, manifests, and logs answer most questions. WARC bytes are read only when a query asks for headers or bodies.
- **Remote on demand.** Read a WACZ over HTTP or S3 with range requests, never downloading whole files. Make the cost of a query visible.
- **Collections are first-class.** A multi-WACZ manifest is as easy to query as a single WACZ.
- **Reuse DuckDB.** All I/O goes through DuckDB's virtual filesystem, so httpfs, secrets, and `cache_httpfs` work without reimplementation.
- **Cost shows in the SQL.** Table functions read indexes. Anything that touches WARC bytes is an explicit scalar call, evaluated after `WHERE`.

**Non-goals for v1:** replay, writing WACZ, HTML-to-text extraction, full-text search.

## Function surface

All table functions take `src`: a WACZ path or URL, a glob, a list, or a multi-WACZ manifest. (Done: path, URL, list, local glob. Not yet: remote glob, manifest.)

### Table functions (index-only)

| Function | Rows | Notes |
|---|---|---|
| `wacz_files(src)` | one per WACZ member | collection tree, sizes, hashes, provenance within a multi-WACZ |
| `wacz_captures(src)` | one per CDXJ line | alias `read_wacz`; the main table; never opens a WARC |
| `wacz_pages(src)` | one per page-list entry | `pages/pages.jsonl` plus extra lists, with a `list` column |
| `wacz_metadata(src)` | one per WACZ | parsed `datapackage.json` |
| `wacz_logs(src)` | one per log line | Browsertrix crawl logs, JSON lines under `logs/`; `details` as JSON |
| `wacz_verify(src)` | one per member | hash check against the manifest; **downloads every member it checks** |
| `wacz_scan_stats()` | per query | requests made, bytes fetched (semantics to settle in the spike) |

### Scalar functions (touch WARC bytes)

| Function | Returns |
|---|---|
| `wacz_body(wacz, warc_file, offset, length[, decode])` | `BLOB`, capped by `wacz_max_body_bytes` |
| `wacz_http_headers(wacz, warc_file, offset, length)` | `LIST(STRUCT(name, value))` |
| `wacz_warc_headers(wacz, warc_file, offset, length)` | `LIST(STRUCT(name, value))` |
| `wacz_header(headers, name)` | first value for `name`, case-insensitive |

**Why scalars, not lazy columns.** The filter policy below returns a superset of rows and lets the engine apply `WHERE`. Projection pushdown decides which columns are read, not which rows, so a lazy `body` column on `wacz_captures` would fetch every body in the scan and then discard most of them. Scalar functions run after `WHERE`, receive rows in chunks of about 2048, and can sort and coalesce ranges per chunk. A `body` column for convenience can be a macro over `wacz_body`.

The earlier `wacz_records(src, …)` table function is dropped: a table function can't take join rows as input, so "join against filtered captures" had no workable shape.

### `wacz_captures` columns

`collection` (Phase 2), `wacz`, `surt`, `host`, `ts TIMESTAMP`, `url`, `status`, `mime`, `digest`, `warc_length`, `warc_offset`, `warc_file`, `record_type`, `timestamp` (raw CDX string).

- `warc_offset` / `warc_length`, not `offset` / `length`: `OFFSET` is reserved in DuckDB, so `SELECT offset` doesn't parse.
- `host` is NULL for non-hierarchical URIs (`urn:pageinfo:https://…`).
- `record_type` is inferred, since CDXJ rarely states it: `revisit` for `warc/revisit`, `response` when there's an HTTP status, otherwise `resource` (Browsertrix's `urn:pageinfo:`, `urn:text:`, `urn:view:` entries).

### Options

- `resolve_revisits := true`: join revisit records to originals by digest. Within one WACZ by default; across a collection needs a digest map over every WACZ and is opt-in.
- `decode := true`: de-chunk and decode `Content-Encoding` for bodies.
- `wacz_max_body_bytes` setting (done; default 16 MiB): a body over the cap is a query error naming the setting, never a silent truncation. A truncating variant with a `truncated` flag can come later if the error proves awkward.
- `record_types := […]`: include request and metadata records (default: response and revisit).
- `wacz_pruning` setting: turn index pruning on or off (used heavily in tests).

## Multi-WACZ

The aggregation format isn't standardized yet (see webrecorder/specs#112). Accept both shapes:

1. A `datapackage.json` whose resources use `url` (absolute or relative) instead of `path`.
2. The Browsertrix API / ReplayWeb.page MultiWACZ JSON.
3. `collections.json` (to parse as a collection source; format details still to pin down).

Behavior:

- Resolve relative URLs against the manifest's location.
- Walk nested aggregations recursively, with a depth limit and cycle detection.
- Every row carries `collection` and `wacz`.
- Use per-resource hashes as cache keys and for optional verification.

## Remote access design

Opening a WACZ:

1. Read the ZIP tail and parse the central directory, including ZIP64.
2. Fetch `datapackage.json`.
3. Fetch only the members the query needs.

Rules:

- **Random access needs stored members; everything else may be deflated.** py-wacz deflates `pages.jsonl`, `datapackage.json`, and `index.idx`, so rejecting deflated members would reject the reference tool's output. Small and sequentially read members are streamed through inflate. WARCs and ZipNum `.cdx.gz` must be stored, because records and blocks are read by offset; fail loudly when they aren't.
- **Member data offset needs the local header.** The central directory gives the local header offset, but the local header's extra-field length can differ from the central directory's. Read the 30-byte local header (plus name and extra) once per member before computing data offsets. CDXJ `offset` values are relative to the WARC member's data, so this applies to every WARC opened. Count it in the request budget.
- **Projection decides bytes.** No table function opens a WARC.
- **ZipNum indexes:** `index.cdx.gz` is a series of gzip members. Phase 1 streams all of them; Phase 3 uses `.idx` to fetch only relevant blocks.
- **Range coalescing for records:** per scalar chunk, sort needed ranges per WARC and merge neighbors within a gap threshold.
- **Parallelism:** one scan task per WACZ or index block, with a concurrency cap.
- **Caching:** central directories and index blocks keyed by content hash when the manifest provides one.
- **Transparency:** `wacz_scan_stats()` shows requests and bytes. `EXPLAIN ANALYZE` integration only if the C API allows custom metrics.
- **Servers without ranges:** httpfs warns and silently downloads the whole file (`auto_fallback_to_full_download`, default true). The extension can't see HTTP status through the stable API, so it doesn't override this; the docs tell users to `SET auto_fallback_to_full_download = false` to make it an error. Covered by `remote_no_ranges.test`.
- **Measured cost (Milestone 1):** opening a WACZ and scanning its index costs a HEAD, the ZIP tail (4 KiB; up to 64 KiB only for a long ZIP comment), the central directory, and a local-header read plus a data read per member scanned. Merging the local-header read into the data read (read header + name + a guessed extra length) would save one request per member.

## QA queries that should be easy

Use these to drive schema decisions and the docs cookbook. Checked items are in `tests/sql/qa.test` and the README (single WACZ; per-collection versions wait on Phase 2).

- [x] Seeds or pages listed in `pages.jsonl` with no matching capture, or with non-200 status
- [x] Status and MIME breakdown per host
- [ ] Crawler-trap detection: SURT prefixes with many distinct query-string variants
- [x] Redirect chains (`wacz_header(wacz_http_headers(...), 'location')`)
- [x] Revisit and duplicate rates
- [x] Crawl time span per WACZ and per collection
- [x] Same URL captured across WACZs (overlap between crawls)
- [ ] Log errors (timeouts, behavior failures) joined to URLs and what was captured anyway
- [x] Latest capture per URL: `QUALIFY row_number() OVER (PARTITION BY url ORDER BY ts DESC) = 1`

## Architecture

### Decision: start on the stable C API, move to v2 when pruning needs it

Findings from DuckDB v2.0.1 headers and duckdb-rs 1.20001.0 (from the web session; re-verified in the spike):

- **Stable v1 C API (since 1.5.6):** client context from table-function bind, the virtual filesystem (`open`, `read`, `seek`, `tell`, `size`), and projection pushdown. Lacks filter pushdown, positional reads, and glob.
- **v2 C API (`duckdb_v2.h`, new in 2.0):** adds `duckdb_v2_file_read_at`, `duckdb_v2_file_system_path_glob`, `path_is_remote`, and a table-function filter-pushdown callback. Nearly all of it is marked unstable, which pins the extension to an exact DuckDB build.
- **duckdb-rs:** a safe `vtab` wrapper exists for v1; filesystem functions exist only in raw bindings. v2 bindings sit behind the experimental `loadable-extension-v2` feature, without safe wrappers.

**Decision (revised):** Phases 1–2 need only `seek` + `read`, projection pushdown, and the filesystem, all of which are stable. Build them on the stable API so the first useful release isn't pinned to one DuckDB build. Switch the adapter to v2 in Phase 3, when filter pushdown, `read_at`, and glob are needed. The `RangeReader` trait keeps that switch confined to the adapter crate.

### Filter pushdown: prune, don't accept

The v2 callback receives predicates as bound expressions. Accepting one means the engine stops applying it, so the scan must filter exactly. Unaccepted predicates are still applied by the engine.

- **Default:** read `url`, `host`, and `ts` predicates to prune index ranges, return a superset, and accept nothing. A pruning bug costs performance, never correctness.
- Accept a predicate only once it's exact and covered by the pruning-on/off equivalence tests.

**What can actually prune.** The CDXJ is sorted by SURT, then timestamp.

- `url = …` and `url IN (…)`: canonicalize to SURT, seek to exact keys.
- `host = …` and host-anchored prefixes (`url LIKE 'https://example.com/%'`): SURT prefix range.
- `ts` alone: prunes nothing at the block level. It narrows only within a fixed URL or prefix.
- `url LIKE '%foo%'`, regexes: no pruning. Document this.

### Crates

- **`wacz-core`:** pure Rust, no DuckDB dependency. ZIP/ZIP64, CDXJ, ZipNum, SURT, WARC/HTTP parsing, multi-WACZ resolution, range planner. All I/O goes through a trait:

  ```rust
  pub trait RangeReader: Send + Sync {
      fn size(&self) -> Result<u64>;
      fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
  }
  ```

- **`duckdb-wacz`:** a thin adapter. It implements `RangeReader` on DuckDB's filesystem (seek+read now, `duckdb_v2_file_read_at` later), registers functions, and handles projection and filter callbacks. Keep it small, since it's the only code that churns with DuckDB releases.

## Phases

### Milestone 1: simplest useful thing (done 2026-12-18)

Goal: an archivist can point DuckDB at one local or `https://` WACZ and answer most of the QA questions that need only the index.

- [x] `wacz-core`: ZIP/ZIP64 central directory, local headers, stored and deflated member streams, CDXJ (plain, gzip, ZipNum streamed), pages JSONL
- [x] `wacz_files`, `wacz_captures` (+ `read_wacz`), `wacz_pages` on the stable C API (v1.5.6)
- [x] I/O through DuckDB's filesystem (local + httpfs, verified with range requests)
- [x] Projection pushdown
- [x] Test corpus (`tests/corpus/make_corpus.py`: py-wacz output, a handmade WACZ with ZIP64 local extras and a plain CDXJ, a WACZ without an index) and SQL tests with request-budget assertions
- [x] Checked against a real Browsertrix 1.14.3 crawl

Findings while building it:

- duckdb-rs's `VTab` wrapper hides the raw bind info, which is needed for the client context and filesystem. The adapter uses the C API directly through `libduckdb-sys` (no `duckdb` crate). That's also closer to what the v2 adapter will need.
- Loadable extensions need DuckDB's 512-byte metadata footer; `scripts/package_extension.py` writes it (`C_STRUCT`, C API `v1.5.6`). The header confirms the plan's claim: a v2 extension loads only on the exact DuckDB build it targets.
- Digest formats differ across tools: py-wacz writes `sha1:BASE32`, Browsertrix writes bare sha256 hex. Revisit resolution and cross-tool digest joins need to normalize, or they'll silently miss.
- Browsertrix stores every member uncompressed and writes a plain `indexes/index.cdxj` (no ZipNum) for small crawls. Text and screenshots live in separate WARCs referenced by `urn:text:` and `urn:view:` entries.

### Milestone 2: logs and multi-WACZ sources (done 2026-12-18)

- [x] `wacz_logs`, with `details` exposed as DuckDB's JSON type (a VARCHAR aliased `JSON`) and a `page` column from `details.page` / `details.url`
- [x] `src` as a list of paths/URLs, and local globs (expanded with the `glob` crate)
- [x] Scans chain lazily across sources; every row carries `wacz`
- [x] Checked against three public WACZs on GitHub Pages (~85 MB) as one list: 1.7 s

Findings:

- **DuckDB rejects subqueries in table-function arguments**, so `wacz_captures((SELECT list(file) FROM glob(...)))` can't work. Local globs are expanded in the adapter; remote globs need `duckdb_v2_file_system_path_glob` (Phase 3). Until then, remote collections are passed as lists.
- **C API value accessors throw C++ exceptions on NULL values**, and an exception unwinding into Rust aborts the process ("Rust cannot catch foreign exceptions"). `wacz_files(NULL::VARCHAR)` crashed DuckDB until every value is checked with `duckdb_is_null_value` first. Every C API call that can throw needs this kind of guard; worth auditing as the adapter grows, and a good target for the fuzzing in the testing plan.
- **macOS kills a process that loads a library rewritten in place** (cached code signature per inode, exit 137). The packaging script now writes a fresh file.
- **Page text can't be skipped.** It's inline in deflated JSONL, so `wacz_pages` reads it even though it doesn't output it. On one public crawl the page lists were 24 MB against a 0.7 MB index. Only a format change (or caching) can help; documented in the README.
- **One bad WACZ fails a multi-WACZ query** by default (loud beats silently partial). Since 2026-12-20, `ignore_errors := true` skips WACZs that can't be opened or lack an index, and `wacz_errors(src)` lists them with the reason; the C API can't raise warnings, so a separate function is how skips become visible. Corruption found partway through a WACZ still fails the query.
- **WACZs are opened at bind,** because only bind can reach the client context and filesystem in the stable API (there's no init-time equivalent). Since 2026-12-20 bind opens up to 16 at a time on its own threads, and the scan hands one WACZ at a time to each of up to 8 DuckDB threads, so a query holds at most 8 open files for the scan (plus one per thread when record functions run). Each WACZ gets its own `duckdb_file_system` wrapper, because a wrapper stores open errors without a lock. Measured: 200 remote WACZs at 20 ms per request went from 34.8 s to 2.5 s; page lists of 50 local WACZs (24 MB each, deflated) from 5.9 s to 0.67 s on 12 cores.
- **Files are closed after bind and reopened during the scan.** Bind reads each WACZ's central directory and manifest, then closes the file. The scan reopens it when it reaches that WACZ and closes it when its rows run out, so a glob over thousands of files holds one handle at a time. Reopening needs no bind info: the filesystem wrapper from `duckdb_client_context_get_file_system` refers to the connection's filesystem and stays valid. Over httpfs, reopening costs no extra request, because the file's metadata is cached.
- **A local path with glob characters that names an existing file is read as that file.** `crawl [1].wacz` would otherwise be a pattern matching `crawl 1.wacz`. Errors while reading directories during glob expansion fail the query instead of silently dropping files.

Not yet: remote globs, multi-WACZ manifests.

### Next (decided 2026-12-20)

The phases below are the long-term map; the near-term order cuts across them:

1. `wacz_metadata`, finishing Phase 1 (done).
2. (Done 2026-12-20.) A first version of record content from Phase 4: `wacz_http_headers`, `wacz_warc_headers`, `wacz_header`, `wacz_body`. One record per call, a body size cap, chunked and gzip decoding. Batching reads per chunk, revisit resolution, and other encodings come later. Feasible on the stable API: `duckdb_scalar_function_get_client_context` (scalar bind) is in v1.5.6.
3. Parallel opening and scanning of many WACZs from Phase 2, `ignore_errors`, and `wacz_errors` (done 2026-12-20).
4. Later (set aside 2026-12-20): multi-WACZ support and `collections.json` parsing, as described under Multi-WACZ.

Phase 3 (pruning on the v2 API) waits until index size is the bottleneck.

### Phase 0: spike, schema, corpus (1–2 weeks, overlaps Milestone 1)

- [ ] v2 filesystem: range-read an `https://` WACZ through httpfs from a Rust extension
- [ ] v2 filesystem picks up an S3 secret
- [ ] `duckdb_v2_file_system_path_glob` works for local and S3 globs
- [ ] Filter-pushdown callback receives `url`, `ts` predicates as expected
- [ ] `wacz_scan_stats()`: per-connection state, meaning of "last query", concurrency; can the C API add `EXPLAIN ANALYZE` metrics?
- [ ] Confirm how community-extensions handles unstable-C-API extensions (descriptor settings, release cadence)
- [ ] Corpus: Browsertrix crawl with logs; ZipNum-indexed WACZ; Browsertrix API multi-WACZ; ArchiveWeb.page export; py-wacz build
- [ ] Broken corpus: deflated members, missing index, odd CDXJ fields, truncated files, mismatched local/central extra fields
- [ ] Generate golden outputs with py-wacz and warcio
- [ ] Share schema with Webrecorder folks for format edge cases

### Phase 1: index-only core (rest of it)

- [x] `wacz_metadata` (done 2026-12-20; columns for the spec's fields plus the whole manifest as JSON)
- [x] Extra page lists (`pages/extraPages.jsonl`) with `list` column

### Phase 2: collections (~2–3 weeks)

- [ ] Multi-WACZ resolution (both shapes, relative URLs, recursion)
- [x] List `src` and local globs (remote globs wait on v2 in Phase 3)
- [x] Parallel scan, one task per WACZ (capped by DuckDB's `threads`), and parallel opening at bind (16 at a time)
- [ ] Hash-keyed cache for central directories and indexes
- [ ] `wacz_scan_stats()`

### Phase 3: pruning (~3 weeks; moves adapter to v2)

- [ ] Adapter on v2 (`read_at`, glob, filter callback)
- [ ] ZipNum `.idx` support
- [ ] SURT canonicalization matching wabac.js and pywb
- [ ] Filter-callback pruning on `url`, `host`, `ts` (no acceptance)
- [ ] `wacz_pruning` setting

### Phase 4: logs and records (~4–6 weeks; the largest)

- [x] `wacz_logs` (done early, in Milestone 2)
- [x] `wacz_body`, `wacz_http_headers`, `wacz_warc_headers`, `wacz_header`: per-record gunzip, WARC/HTTP parsing, chunked/gzip/deflate decoding, one file handle per thread
- [ ] Per-chunk range coalescing for records (each record is one read today)
- [ ] Revisit resolution (within WACZ default), body cap with truncation flag, decode option

### Phase 5: verify and release

- [ ] `wacz_verify`: member hashes (documented as a full download); signature check via `datapackage-digest.json` as a separate step with its own crypto dependency
- [ ] Community-extensions descriptor and CI across platforms
- [ ] Docs built around a QA cookbook (the queries above)

### v2 ideas

- [ ] `wacz_links()`: outlinks and embeds from captured HTML, for referenced-but-not-captured analysis
- [ ] `html_text(body)` as a separate scalar function
- [ ] Accept exact filters once proven
- [ ] DuckDB-Wasm build (stretch: Rust loadable extensions in Wasm are hard before CORS/range issues even arise)

## Testing

1. **Core unit and golden tests:** corpus fixtures against py-wacz and warcio outputs; SURT compared against wabac.js and pywb.
2. **Fuzzing and property tests:** `cargo-fuzz` on ZIP, CDXJ, and WARC parsers. A crash takes DuckDB down with it.
3. **SQL logic tests:** DuckDB `.test` files. Key invariant: identical results with `wacz_pruning` on and off, across the whole corpus.
4. **Remote and cost tests:** local HTTP server with ranges, a server that ignores ranges, MinIO with secrets. Assert upper bounds on requests and bytes per query (including local-header reads).
5. **Canary CI:** scheduled builds against DuckDB main or nightlies to catch v2 API changes before releases.

## Risks

- **v2 API churn:** deferred to Phase 3; contained by the thin adapter crate and canary CI.
- **Format drift:** CDXJ field variations across tools; multi-WACZ before the spec settles.
- **SURT mismatches:** silent lookup misses; test against reference implementations.
- **Servers without range support:** detect and fail clearly rather than downloading whole files.
- **Large manifests:** many WACZs means many central-directory reads; caching and concurrency limits matter.
- **Cross-collection revisits:** a digest map over every WACZ can be expensive; opt-in.
- **Maintenance:** rebuilds for every DuckDB release.

## Decided

- **Headers:** `LIST(STRUCT(name VARCHAR, value VARCHAR))`, not `MAP` (DuckDB maps need unique keys; `Set-Cookie` repeats) and not JSON. `wacz_header(h, name)` helper.
- **Pages text:** not exposed by default. Note that the first line of `pages.jsonl` is a format header (`json-pages-1.0`), not a page.
- **Record content:** scalar functions, not lazy columns (see above).
- **Browsertrix logs:** `logs/<timestamp>.log`, JSON lines with `timestamp`, `logLevel`, `context`, `message`, `details` (confirmed on a Browsertrix 1.14.3 crawl). `wacz_logs` can be the next small, useful function.

## Open questions

- Request and metadata records: same table with `record_types :=`, or separate functions?
- ~~Default `max_body_bytes`?~~ 16 MiB, as `wacz_max_body_bytes`.
- Name: `duckdb-wacz` / `wacz` extension?

## References

- WACZ spec 1.1.1: https://specs.webrecorder.net/wacz/1.1.1/
- Multi-WACZ spec issue: https://github.com/webrecorder/specs/issues/112
- CDXJ spec: https://specs.webrecorder.net/cdxj/0.1.0/
- DuckDB v2 C API header: https://github.com/duckdb/duckdb/blob/v2.0.1/src/include/duckdb_v2.h
- duckdb-rs: https://github.com/duckdb/duckdb-rs
- zipfs extension: https://github.com/isaacbrodsky/duckdb-zipfs
- warc community extension: https://github.com/midwork-finds-jobs/duckdb_warc
- Harvard LIL duckdb-warc: https://github.com/harvard-lil/duckdb-warc
- zim community extension (remote range-read precedent): https://duckdb.org/community_extensions/extensions/zim
- py-wacz: https://github.com/webrecorder/py-wacz
- warcio: https://github.com/webrecorder/warcio
