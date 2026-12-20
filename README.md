# duckdb-wacz

A DuckDB extension for querying [WACZ](https://specs.webrecorder.net/wacz/1.1.1/) web archives with SQL, locally or over HTTP, without downloading whole files.

It reads the indexes a WACZ already carries (the CDXJ, page lists, and manifest), so questions like "what did this crawl capture, and what went wrong?" are answered without touching WARC data. Over HTTP it uses range requests: a 300 KB test WACZ is queried with about 70 KB of traffic, and the ratio improves as archives grow.

Status: early. See [`duckdb-wacz-plan.md`](duckdb-wacz-plan.md) for the roadmap.

## Install

Prebuilt extensions for macOS (arm64, x86-64), Linux (x86-64, arm64; glibc 2.28+), and Windows (x86-64) are published at <https://edsu.github.io/duckdb-wacz>. They aren't signed by DuckDB, so start DuckDB (v1.5.6 or later) with `-unsigned`:

```sql
INSTALL wacz FROM 'https://edsu.github.io/duckdb-wacz';
LOAD wacz;
```

In Python, connect with `duckdb.connect(config={"allow_unsigned_extensions": "true"})`.

The same builds are attached to each [GitHub release](https://github.com/edsu/duckdb-wacz/releases) as `wacz-<platform>.duckdb_extension`. To load one directly, rename it to `wacz.duckdb_extension` first: DuckDB takes the extension's name from the file name.

## Build from source

Needs Rust and the DuckDB CLI (v1.5.6 or later; tested on v2.0.1).

```sh
make                       # -> build/release/wacz.duckdb_extension
duckdb -unsigned
```

```sql
LOAD 'build/release/wacz.duckdb_extension';
SELECT status, count(*) FROM wacz_captures('crawl.wacz') GROUP BY ALL;
```

For remote files, load httpfs first:

```sql
LOAD httpfs;
SELECT count(*) FROM wacz_captures('https://example.org/crawl.wacz');
```

S3 works the same way through DuckDB secrets.

**Servers without range support.** By default httpfs warns and then downloads the whole file. To make that an error instead:

```sql
SET auto_fallback_to_full_download = false;
```

## Functions

Each takes `src`: a WACZ path or URL, a list of them, or a local glob.

```sql
SELECT * FROM wacz_captures('crawl.wacz');
SELECT * FROM wacz_captures(['a.wacz', 'https://example.org/b.wacz']);
SELECT * FROM wacz_captures('crawls/*.wacz');          -- local paths only for now
SELECT * FROM wacz_captures(['old/*.wacz', 'new.wacz']);
```

Every row's `wacz` column says which WACZ it came from. If any WACZ fails (missing, not a ZIP, no index), the whole query fails with that file's name. Remote globs (`s3://bucket/*.wacz`) aren't supported yet; pass a list of URLs instead.

### `wacz_captures(src)` (alias `read_wacz`)

One row per CDXJ index line. Never reads WARC data.

| column | type | notes |
|---|---|---|
| `wacz` | VARCHAR | the `src` argument |
| `surt` | VARCHAR | SURT key from the index |
| `host` | VARCHAR | lowercased; NULL for `urn:` entries |
| `ts` | TIMESTAMP | capture time |
| `url` | VARCHAR | |
| `status` | INTEGER | HTTP status; NULL for resource records |
| `mime` | VARCHAR | `warc/revisit` for revisits |
| `digest` | VARCHAR | payload digest, in whatever format the writing tool used |
| `warc_length`, `warc_offset` | BIGINT | location of the record in its WARC |
| `warc_file` | VARCHAR | WARC file name under `archive/` |
| `record_type` | VARCHAR | inferred: `response`, `revisit`, or `resource` |
| `timestamp` | VARCHAR | the raw 14-digit CDX timestamp |

### `wacz_pages(src)`

One row per entry in `pages/*.jsonl` (the format header line is skipped). `list` is the file's stem (`pages`, `extraPages`). Columns: `wacz`, `list`, `id`, `url`, `ts`, `title`, `status`, `mime`, `seed`, `depth`, `load_state`.

Extracted page text isn't exposed, but it is still read: it sits inline in the page lists, which are usually deflated, so there's no way to skip it. On crawls with text extraction, page lists can be much larger than the index (24 MB vs 0.7 MB in one public example), and `wacz_pages` costs correspondingly more over the network.

### `wacz_logs(src)`

One row per line of each file under `logs/` (Browsertrix crawl logs). Columns: `wacz`, `file`, `ts`, `level`, `context`, `message`, `page` (from `details.page` or `details.url`), and `details` as JSON, so `details->>'workerid'` works. Lines that aren't JSON come through with only `message` set. WACZs without logs give zero rows.

### `wacz_metadata(src)`

One row per WACZ, from its `datapackage.json`: `wacz`, `title`, `description`, `created`, `modified` (TIMESTAMP), `software`, `wacz_version`, `main_page_url`, `main_page_date`, `profile`, `resources` (how many files the manifest lists), `has_datapackage_digest` (whether `datapackage-digest.json` is present; it isn't checked), and `datapackage`, the whole manifest as JSON. Missing or unparsable fields are NULL, and a WACZ without a manifest still gets a row.

```sql
SELECT wacz, title, software, created FROM wacz_metadata('crawls/*.wacz') ORDER BY created;
```

### `wacz_files(src)`

One row per ZIP member, joined to `datapackage.json`. Columns: `wacz`, `path`, `method` (`stored`/`deflate`), `compressed_size`, `size`, `crc32`, `local_header_offset`, `hash`, `manifest_bytes`.

## QA cookbook

Pages listed in the crawl that were never captured:

```sql
SELECT p.url
FROM wacz_pages('crawl.wacz') p
ANTI JOIN wacz_captures('crawl.wacz') c ON c.url = p.url;
```

Status breakdown per host:

```sql
SELECT host, status, count(*) AS n
FROM wacz_captures('crawl.wacz')
WHERE record_type = 'response'
GROUP BY ALL ORDER BY host, n DESC;
```

Revisit rate:

```sql
SELECT avg((record_type = 'revisit')::INT) FROM wacz_captures('crawl.wacz');
```

Crawl time span:

```sql
SELECT min(ts), max(ts), max(ts) - min(ts) FROM wacz_captures('crawl.wacz');
```

Latest capture of each URL:

```sql
SELECT * FROM wacz_captures('crawl.wacz')
QUALIFY row_number() OVER (PARTITION BY url ORDER BY ts DESC) = 1;
```

Log warnings and errors, with what was captured anyway:

```sql
SELECT l.ts, l.level, l.message, l.page, c.status
FROM wacz_logs('crawl.wacz') l
LEFT JOIN wacz_captures('crawl.wacz') c ON c.url = l.page
WHERE l.level IN ('warn', 'error')
ORDER BY l.ts;
```

Captures per crawl across a collection:

```sql
SELECT wacz, count(*), min(ts), max(ts)
FROM wacz_captures('crawls/*.wacz')
GROUP BY ALL ORDER BY min(ts);
```

A report as CSV (or `.parquet`) for a spreadsheet or dashboard:

```sql
COPY (
  SELECT wacz, host, status, count(*) AS n
  FROM wacz_captures('crawls/*.wacz')
  GROUP BY ALL ORDER BY n DESC
) TO 'report.csv';
```

URLs captured in both of two crawls:

```sql
SELECT url FROM wacz_captures('a.wacz')
INTERSECT
SELECT url FROM wacz_captures('b.wacz');
```

## Layout

- `crates/wacz-core`: format handling in plain Rust (ZIP/ZIP64, CDXJ, page lists, logs). No DuckDB dependency; all I/O goes through a `RangeReader` trait.
- `crates/duckdb-wacz`: the DuckDB adapter, on the stable C API. Implements `RangeReader` over DuckDB's filesystem and registers the table functions.
- `tests/corpus/make_corpus.py`: regenerates the fixtures in `tests/data` (`make corpus`, needs `uv`).
- `fuzz/`: cargo-fuzz targets for wacz-core (`make fuzz`, needs nightly). `.github/workflows/fuzz.yml` runs them on every push and for longer each week. `crates/wacz-core/tests/fuzz_coverage.rs` fails when a public wacz-core function isn't fuzzed; see `AGENTS.md`.
- `site/`: the web page at <https://edsu.github.io/duckdb-wacz>. `scripts/build_site.py` adds the extension repository next to it (one folder per DuckDB version, since `INSTALL` looks up `<repo>/<duckdb version>/<platform>/`).
- `.github/workflows/build.yml`: builds and tests every platform on each push. A `v*` tag matching the Cargo version also creates a release and runs `pages.yml`, which publishes the site. `pages.yml` also runs weekly, to add folders for new DuckDB releases.
- `tests/sql/*.test`: SQL tests run against the built extension (`make test`). Remote tests use `tests/range_server.py`, which logs every request so tests can assert how many bytes a query fetched.

## License

MIT; see [LICENSE](LICENSE).
