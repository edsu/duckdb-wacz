//! Read WACZ web archives through a range-reading abstraction.
//!
//! Nothing in this crate knows about DuckDB. All I/O goes through
//! [`RangeReader`], so the same code reads local files, HTTP, or S3 depending
//! on what the caller plugs in.

pub mod cdxj;
pub mod logs;
pub mod pages;
pub mod read;
pub mod time;
pub mod wacz;
pub mod warc;
pub mod zip;

use std::fmt;

pub use read::{MemReader, RangeReader};
pub use wacz::Wacz;

/// Errors from reading a WACZ.
#[derive(Debug)]
pub enum Error {
    /// The underlying reader failed.
    Io(String),
    /// The ZIP container is malformed or uses a feature we don't support.
    Zip(String),
    /// A member's contents could not be parsed.
    Format(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(m) => write!(f, "I/O error: {m}"),
            Error::Zip(m) => write!(f, "ZIP error: {m}"),
            Error::Format(m) => write!(f, "format error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
