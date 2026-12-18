# duckdb-wacz

A DuckDB extension for querying [WACZ](https://specs.webrecorder.net/wacz/1.1.1/) web archives with SQL, locally or over HTTP, without downloading whole files.

It reads the indexes a WACZ already carries (the CDXJ, page lists, and manifest), so questions like "what did this crawl capture, and what went wrong?" are answered without touching WARC data. Over HTTP it uses range requests: a 300 KB test WACZ is queried with about 70 KB of traffic, and the ratio improves as archives grow.

Status: early. See [`duckdb-wacz-plan.md`](duckdb-wacz-plan.md) for the roadmap.

## Build and load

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

Each takes one WACZ path or URL.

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

One row per entry in `pages/*.jsonl` (the format header line is skipped). `list` is the file's stem (`pages`, `extraPages`). Columns: `wacz`, `list`, `id`, `url`, `ts`, `title`, `status`, `mime`, `seed`, `depth`, `load_state`. Extracted page text isn't exposed.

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

URLs captured in both of two crawls:

```sql
SELECT url FROM wacz_captures('a.wacz')
INTERSECT
SELECT url FROM wacz_captures('b.wacz');
```

## Layout

- `crates/wacz-core`: format handling in plain Rust (ZIP/ZIP64, CDXJ, page lists). No DuckDB dependency; all I/O goes through a `RangeReader` trait.
- `crates/duckdb-wacz`: the DuckDB adapter, on the stable C API. Implements `RangeReader` over DuckDB's filesystem and registers the table functions.
- `tests/corpus/make_corpus.py`: regenerates the fixtures in `tests/data` (`make corpus`, needs `uv`).
- `tests/sql/*.test`: SQL tests run against the built extension (`make test`). Remote tests use `tests/range_server.py`, which logs every request so tests can assert how many bytes a query fetched.
