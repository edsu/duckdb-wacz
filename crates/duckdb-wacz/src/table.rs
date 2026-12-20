//! A small generic layer over DuckDB's C table-function API.
//!
//! duckdb-rs's `VTab` wrapper doesn't expose the raw bind info, which we need
//! to reach the client context and its filesystem, so this talks to the C API
//! directly. Each function describes its columns, opens a row iterator, and
//! says how to read a column from a row; this module handles bind, init,
//! projection pushdown, chunk writing, and turning errors and panics into
//! query errors.
//!
//! Bind opens the WACZs on several threads. The scan runs on up to
//! [`SCAN_THREADS`] DuckDB threads: each takes the next WACZ from a shared
//! counter and streams its rows, so one WACZ is read by one thread at a
//! time, and a query holds at most one open file per scan thread.

use std::ffi::{CStr, CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use libduckdb_sys as ffi;
use wacz_core::Wacz;

use crate::fs::{DuckFile, FileSystem};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Rows<R> = Box<dyn Iterator<Item = wacz_core::Result<R>> + Send>;

#[derive(Clone, Copy, Debug)]
pub enum ColType {
    Varchar,
    BigInt,
    Integer,
    Timestamp,
    Boolean,
    /// VARCHAR aliased as DuckDB's JSON type, so `col->>'key'` works.
    Json,
}

impl ColType {
    fn duckdb_type(self) -> ffi::duckdb_type {
        match self {
            ColType::Varchar | ColType::Json => ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR,
            ColType::BigInt => ffi::DUCKDB_TYPE_DUCKDB_TYPE_BIGINT,
            ColType::Integer => ffi::DUCKDB_TYPE_DUCKDB_TYPE_INTEGER,
            ColType::Timestamp => ffi::DUCKDB_TYPE_DUCKDB_TYPE_TIMESTAMP,
            ColType::Boolean => ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN,
        }
    }
}

/// A cell value, borrowed from the row where possible.
pub enum Val<'a> {
    Null,
    Str(&'a str),
    I64(i64),
    I32(i32),
    /// Microseconds since the epoch.
    Ts(i64),
    Bool(bool),
}

impl<'a> From<Option<&'a str>> for Val<'a> {
    fn from(v: Option<&'a str>) -> Self {
        v.map_or(Val::Null, Val::Str)
    }
}
impl From<Option<i64>> for Val<'_> {
    fn from(v: Option<i64>) -> Self {
        v.map_or(Val::Null, Val::I64)
    }
}
impl From<Option<i32>> for Val<'_> {
    fn from(v: Option<i32>) -> Self {
        v.map_or(Val::Null, Val::I32)
    }
}
impl From<Option<bool>> for Val<'_> {
    fn from(v: Option<bool>) -> Self {
        v.map_or(Val::Null, Val::Bool)
    }
}

/// One WACZ and the path or URL it came from.
pub struct Source {
    pub src: String,
    /// The opened WACZ, or the error opening it (I/O errors name the path;
    /// others don't). Only a table with [`Table::KEEPS_FAILED`] ever sees
    /// an error here.
    pub opened: Result<Wacz, String>,
    /// The file under the WACZ, kept to close it when not in use.
    file: Option<Arc<DuckFile>>,
}

impl Source {
    pub fn wacz(&self) -> Result<&Wacz, BoxError> {
        self.opened.as_ref().map_err(|e| e.clone().into())
    }

    fn close(&self) {
        if let Some(f) = &self.file {
            f.close();
        }
    }
}

pub trait Table: 'static {
    type Row: Send + 'static;

    const NAME: &'static str;

    /// Keep WACZs that fail to open, for `rows` to report, instead of
    /// failing the query. Such a table takes no `ignore_errors` option.
    const KEEPS_FAILED: bool = false;

    fn columns() -> &'static [(&'static str, ColType)];

    /// Rows from one WACZ. Multi-WACZ calls chain these lazily.
    fn rows(source: &Source) -> Result<Rows<Self::Row>, BoxError>;

    /// The value of column `col` (an index into [`Table::columns`]).
    fn value<'a>(source: &'a Source, row: &'a Self::Row, col: usize) -> Val<'a>;
}

struct BindData {
    sources: Arc<Vec<Source>>,
    /// `ignore_errors := true`: skip WACZs that fail to open or whose rows
    /// can't start (no index). Errors partway through a WACZ still fail.
    ignore_errors: bool,
}

/// Shared by every thread scanning one query.
struct GlobalState {
    /// Projected columns, as indices into `Table::columns()`, in output order.
    cols: Vec<usize>,
    /// Index of the next source to hand to a thread.
    next: AtomicUsize,
    /// Set when a thread fails, so the others stop taking sources.
    failed: AtomicBool,
}

/// One thread's scan: the source it is reading, if any.
struct LocalState<R> {
    sources: Arc<Vec<Source>>,
    current: Option<(usize, Rows<R>)>,
}

impl<R> LocalState<R> {
    /// Stop reading the current source and close its file, so a thread
    /// holds at most one handle. Rows already read don't need the file.
    fn finish(&mut self) {
        if let Some((i, _)) = self.current.take() {
            self.sources[i].close();
        }
    }
}

impl<R> Drop for LocalState<R> {
    // A query that stops early (LIMIT, an error elsewhere) still closes.
    fn drop(&mut self) {
        self.finish();
    }
}

/// Most WACZs opened at once during bind. Opening is mostly waiting on the
/// network for remote files.
const OPEN_THREADS: usize = 16;

/// Most threads scanning one query. Each holds one open file, so this
/// bounds a query's file handles whatever the core count.
const SCAN_THREADS: usize = 8;

/// Open every source, several at a time, keeping their order. Fails with the
/// first error in source order. `fss` holds one filesystem wrapper per
/// source: a wrapper records open errors unsynchronized, so threads mustn't
/// share one.
fn open_sources(fss: Vec<Arc<FileSystem>>, srcs: Vec<String>, stop_on_error: bool) -> Result<Vec<Source>, BoxError> {
    let open = |i: usize| -> Source {
        let src = &srcs[i];
        let opened = DuckFile::open_in(fss[i].clone(), src).map_err(|e| e.to_string()).and_then(|file| {
            let file = Arc::new(file);
            let wacz = Wacz::open(file.clone()).map_err(|e| e.to_string())?;
            // Closed until the scan reaches it, so a glob over many files
            // stays under the open-file limit.
            file.close();
            Ok((wacz, file))
        });
        match opened {
            Ok((wacz, file)) => Source { src: src.clone(), opened: Ok(wacz), file: Some(file) },
            Err(e) => Source { src: src.clone(), opened: Err(e), file: None },
        }
    };
    let workers = srcs.len().clamp(1, OPEN_THREADS);
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let mut results: Vec<Option<Source>> = (0..srcs.len()).map(|_| None).collect();
    let done: Vec<Vec<(usize, Source)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    while !(stop_on_error && failed.load(Ordering::Relaxed)) {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= srcs.len() {
                            break;
                        }
                        let s = open(i);
                        if s.opened.is_err() {
                            failed.store(true, Ordering::Relaxed);
                        }
                        out.push((i, s));
                    }
                    out
                })
            })
            .collect();
        // A panicking worker re-raises here, inside `guarded`.
        handles.into_iter().map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))).collect()
    });
    for (i, s) in done.into_iter().flatten() {
        results[i] = Some(s);
    }
    if stop_on_error {
        // After a failure no new sources are taken, but every source before
        // the failed one was already taken (the counter only goes up) and
        // finishes, so the first error in source order is among these.
        if let Some((src, e)) = results.iter().flatten().find_map(|s| Some((&s.src, s.opened.as_ref().err()?))) {
            return Err(if e.starts_with("I/O error") { e.clone() } else { format!("{src}: {e}") }.into());
        }
    }
    Ok(results.into_iter().map(|s| s.expect("every source tried")).collect())
}

unsafe extern "C" fn drop_box<T>(p: *mut c_void) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p.cast::<T>()) });
    }
}

fn panic_message(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

/// Run `f`, converting errors and panics into a message for DuckDB.
pub fn guarded(f: impl FnOnce() -> Result<(), BoxError>) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(p) => Err(format!("internal error (panic): {}", panic_message(p))),
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', " ")).unwrap()
}

/// The string in `v`, or `None` if it is NULL.
///
/// Check NULL first: the value accessors throw C++ exceptions on NULL values,
/// and an exception unwinding into Rust aborts the whole process.
unsafe fn value_string(v: ffi::duckdb_value) -> Option<String> {
    unsafe {
        if ffi::duckdb_is_null_value(v) {
            return None;
        }
        let p = ffi::duckdb_get_varchar(v);
        if p.is_null() {
            return None;
        }
        let s = CStr::from_ptr(p).to_string_lossy().into_owned();
        ffi::duckdb_free(p.cast());
        Some(s)
    }
}

unsafe fn value_type_id(v: ffi::duckdb_value) -> ffi::duckdb_type {
    unsafe {
        // The value owns its type; don't destroy it.
        ffi::duckdb_get_type_id(ffi::duckdb_get_value_type(v))
    }
}

/// The `src` argument: a path or URL, or a list of them.
unsafe fn get_sources_param(info: ffi::duckdb_bind_info) -> Result<Vec<String>, BoxError> {
    unsafe {
        let mut v = ffi::duckdb_bind_get_parameter(info, 0);
        if v.is_null() {
            return Err("missing src argument".into());
        }
        if ffi::duckdb_is_null_value(v) {
            ffi::duckdb_destroy_value(&mut v);
            return Err("src is NULL".into());
        }
        let result = match value_type_id(v) {
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR => value_string(v).map(|s| vec![s]).ok_or_else(|| "src is NULL".into()),
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_LIST => {
                let n = ffi::duckdb_get_list_size(v);
                let mut out = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let mut child = ffi::duckdb_get_list_child(v, i);
                    let ok = !child.is_null() && value_type_id(child) == ffi::DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR;
                    let s = if ok { value_string(child) } else { None };
                    ffi::duckdb_destroy_value(&mut child);
                    match s {
                        Some(s) => out.push(s),
                        None => {
                            out.clear();
                            break;
                        }
                    }
                }
                if out.len() as u64 != n {
                    Err("src list must contain only non-NULL strings".into())
                } else if out.is_empty() {
                    Err("src list is empty".into())
                } else {
                    Ok(out)
                }
            }
            ffi::DUCKDB_TYPE_DUCKDB_TYPE_SQLNULL => Err("src is NULL".into()),
            _ => Err("src must be a string or a list of strings".into()),
        };
        ffi::duckdb_destroy_value(&mut v);
        result
    }
}

/// A named BOOLEAN argument; `None` if it wasn't given or is NULL.
unsafe fn named_bool(info: ffi::duckdb_bind_info, name: &std::ffi::CStr) -> Result<Option<bool>, BoxError> {
    unsafe {
        let mut v = ffi::duckdb_bind_get_named_parameter(info, name.as_ptr());
        if v.is_null() {
            return Ok(None);
        }
        let r = if ffi::duckdb_is_null_value(v) { None } else { Some(ffi::duckdb_get_bool(v)) };
        ffi::duckdb_destroy_value(&mut v);
        Ok(r)
    }
}

unsafe extern "C" fn bind<T: Table>(info: ffi::duckdb_bind_info) {
    let r = guarded(|| unsafe {
        // Opened at bind, because only bind can reach the client context and
        // its filesystem.
        let srcs = crate::expand::expand(get_sources_param(info)?)?;
        let mut ctx: ffi::duckdb_client_context = std::ptr::null_mut();
        ffi::duckdb_table_function_get_client_context(info, &mut ctx);
        let fss: Result<Vec<_>, _> = srcs.iter().map(|_| FileSystem::from_context(ctx)).collect();
        if !ctx.is_null() {
            ffi::duckdb_destroy_client_context(&mut ctx);
        }
        let ignore_errors = !T::KEEPS_FAILED && named_bool(info, c"ignore_errors")?.unwrap_or(false);
        let mut sources = open_sources(fss?, srcs, !(T::KEEPS_FAILED || ignore_errors))?;
        if ignore_errors {
            sources.retain(|s| s.opened.is_ok());
        }
        for (name, ty) in T::columns() {
            let mut lt = ffi::duckdb_create_logical_type(ty.duckdb_type());
            if matches!(ty, ColType::Json) {
                ffi::duckdb_logical_type_set_alias(lt, c"JSON".as_ptr());
            }
            let cname = cstring(name);
            ffi::duckdb_bind_add_result_column(info, cname.as_ptr(), lt);
            ffi::duckdb_destroy_logical_type(&mut lt);
        }
        let data = Box::new(BindData { sources: Arc::new(sources), ignore_errors });
        ffi::duckdb_bind_set_bind_data(info, Box::into_raw(data).cast(), Some(drop_box::<BindData>));
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_bind_set_error(info, c.as_ptr()) };
    }
}

unsafe extern "C" fn init<T: Table>(info: ffi::duckdb_init_info) {
    let r = guarded(|| unsafe {
        let bind = &*ffi::duckdb_init_get_bind_data(info).cast::<BindData>();
        let n = ffi::duckdb_init_get_column_count(info);
        let cols = (0..n).map(|i| ffi::duckdb_init_get_column_index(info, i) as usize).collect();
        let data = Box::new(GlobalState { cols, next: AtomicUsize::new(0), failed: AtomicBool::new(false) });
        ffi::duckdb_init_set_init_data(info, Box::into_raw(data).cast(), Some(drop_box::<GlobalState>));
        ffi::duckdb_init_set_max_threads(info, bind.sources.len().clamp(1, SCAN_THREADS) as u64);
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_init_set_error(info, c.as_ptr()) };
    }
}

unsafe extern "C" fn local_init<T: Table>(info: ffi::duckdb_init_info) {
    let r = guarded(|| unsafe {
        let bind = &*ffi::duckdb_init_get_bind_data(info).cast::<BindData>();
        let data = Box::new(LocalState::<T::Row> { sources: bind.sources.clone(), current: None });
        ffi::duckdb_init_set_init_data(info, Box::into_raw(data).cast(), Some(drop_box::<LocalState<T::Row>>));
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_init_set_error(info, c.as_ptr()) };
    }
}

/// Fill up to `cap` rows from this thread's sources, taking the next source
/// from the shared counter whenever the current one runs out.
fn next_batch<T: Table>(
    bind: &BindData,
    global: &GlobalState,
    local: &mut LocalState<T::Row>,
    cap: usize,
) -> Result<Vec<(usize, T::Row)>, String> {
    let mut batch = Vec::with_capacity(cap);
    let fail = |local: &mut LocalState<T::Row>, i: usize, e: &dyn std::fmt::Display| {
        global.failed.store(true, Ordering::Relaxed);
        let msg = format!("{}: {e}", local.sources[i].src);
        local.sources[i].close();
        local.current = None;
        msg
    };
    while batch.len() < cap {
        if local.current.is_none() {
            if global.failed.load(Ordering::Relaxed) {
                break;
            }
            let i = global.next.fetch_add(1, Ordering::Relaxed);
            let Some(src) = local.sources.get(i) else { break };
            match T::rows(src) {
                Ok(rows) => local.current = Some((i, rows)),
                Err(_) if bind.ignore_errors => {
                    local.sources[i].close();
                    continue;
                }
                Err(e) => return Err(fail(local, i, &e)),
            }
        }
        let (i, rows) = local.current.as_mut().expect("set above");
        let i = *i;
        match rows.next() {
            Some(Ok(row)) => batch.push((i, row)),
            Some(Err(e)) => return Err(fail(local, i, &e)),
            None => local.finish(),
        }
    }
    Ok(batch)
}

unsafe extern "C" fn func<T: Table>(info: ffi::duckdb_function_info, output: ffi::duckdb_data_chunk) {
    let r = guarded(|| unsafe {
        let bind = &*ffi::duckdb_function_get_bind_data(info).cast::<BindData>();
        let global = &*ffi::duckdb_function_get_init_data(info).cast::<GlobalState>();
        // Each thread has its own local state, used only by that thread.
        let local = &mut *ffi::duckdb_function_get_local_init_data(info).cast::<LocalState<T::Row>>();
        let cap = ffi::duckdb_vector_size() as usize;
        let batch = next_batch::<T>(bind, global, local, cap)?;

        let columns = T::columns();
        for (out_idx, &col) in global.cols.iter().enumerate() {
            let vec = ffi::duckdb_data_chunk_get_vector(output, out_idx as u64);
            // Projection can ask for virtual columns (e.g. rowid); emit NULLs.
            let ty = columns.get(col).map(|c| c.1);
            for (row_idx, (src_idx, row)) in batch.iter().enumerate() {
                let v = match ty {
                    Some(_) => T::value(&bind.sources[*src_idx], row, col),
                    None => Val::Null,
                };
                write(vec, row_idx, ty, v);
            }
        }
        ffi::duckdb_data_chunk_set_size(output, batch.len() as u64);
        Ok(())
    });
    if let Err(msg) = r {
        let c = cstring(&msg);
        unsafe { ffi::duckdb_function_set_error(info, c.as_ptr()) };
    }
}

unsafe fn set_null(vec: ffi::duckdb_vector, row: usize) {
    unsafe {
        ffi::duckdb_vector_ensure_validity_writable(vec);
        let validity = ffi::duckdb_vector_get_validity(vec);
        ffi::duckdb_validity_set_row_invalid(validity, row as u64);
    }
}

unsafe fn write(vec: ffi::duckdb_vector, row: usize, ty: Option<ColType>, v: Val<'_>) {
    unsafe {
        let data = ffi::duckdb_vector_get_data(vec);
        match (ty, v) {
            (Some(ColType::Varchar | ColType::Json), Val::Str(s)) => {
                ffi::duckdb_vector_assign_string_element_len(vec, row as u64, s.as_ptr().cast(), s.len() as u64)
            }
            (Some(ColType::BigInt), Val::I64(x)) | (Some(ColType::Timestamp), Val::Ts(x)) => {
                *data.cast::<i64>().add(row) = x
            }
            (Some(ColType::Integer), Val::I32(x)) => *data.cast::<i32>().add(row) = x,
            (Some(ColType::Boolean), Val::Bool(x)) => *data.cast::<bool>().add(row) = x,
            (_, Val::Null) | (None, _) => set_null(vec, row),
            (Some(t), _) => panic!("value does not match column type {t:?}"),
        }
    }
}

/// Register `T` on `con` as `name(src)`, where `src` is a string or a list of
/// strings (checked at bind).
///
/// # Safety
/// `con` must be a live connection.
pub unsafe fn register<T: Table>(con: ffi::duckdb_connection, name: &str) -> Result<(), String> {
    unsafe {
        let mut tf = ffi::duckdb_create_table_function();
        let cname = cstring(name);
        ffi::duckdb_table_function_set_name(tf, cname.as_ptr());
        let mut any = ffi::duckdb_create_logical_type(ffi::DUCKDB_TYPE_DUCKDB_TYPE_ANY);
        ffi::duckdb_table_function_add_parameter(tf, any);
        ffi::duckdb_destroy_logical_type(&mut any);
        if !T::KEEPS_FAILED {
            let mut b = ffi::duckdb_create_logical_type(ffi::DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN);
            ffi::duckdb_table_function_add_named_parameter(tf, c"ignore_errors".as_ptr(), b);
            ffi::duckdb_destroy_logical_type(&mut b);
        }
        ffi::duckdb_table_function_set_bind(tf, Some(bind::<T>));
        ffi::duckdb_table_function_set_init(tf, Some(init::<T>));
        ffi::duckdb_table_function_set_local_init(tf, Some(local_init::<T>));
        ffi::duckdb_table_function_set_function(tf, Some(func::<T>));
        ffi::duckdb_table_function_supports_projection_pushdown(tf, true);
        let rc = ffi::duckdb_register_table_function(con, tf);
        ffi::duckdb_destroy_table_function(&mut tf);
        if rc != ffi::DuckDBSuccess {
            return Err(format!("failed to register {name}"));
        }
        Ok(())
    }
}
