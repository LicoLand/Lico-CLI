//! Bounded stdio RPC composition facade.
//!
//! Session dispatch, request decoding, line framing, response encoding, and
//! error projection are separate leaves so each protocol responsibility can be
//! changed and tested without coupling it to the CLI entry point.

use anyhow::{Result, anyhow};
use lico_contracts::domains::DomainId;
use lico_contracts::rpc::{STDIO_RPC_MAX_REQUEST_BYTES, STDIO_RPC_MAX_RESPONSE_BYTES};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicU64},
};

#[path = "stdio_rpc/context.rs"]
mod context;
#[path = "stdio_rpc/error.rs"]
mod error;
#[path = "stdio_rpc/frame_lane.rs"]
mod frame_lane;
#[path = "stdio_rpc/line.rs"]
mod line;
#[path = "stdio_rpc/model.rs"]
mod model;
#[path = "stdio_rpc/request.rs"]
mod request;
#[path = "stdio_rpc/response.rs"]
mod response;
#[path = "stdio_rpc/selection.rs"]
mod selection;
#[path = "stdio_rpc/server.rs"]
mod server;

pub use context::*;
pub use error::*;
#[cfg(any(test, feature = "test-support"))]
pub use frame_lane::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use frame_lane::*;
#[cfg(any(test, feature = "test-support"))]
pub use line::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use line::*;
#[cfg(any(test, feature = "test-support"))]
pub use model::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use model::*;
#[cfg(any(test, feature = "test-support"))]
pub use request::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use request::*;
#[cfg(any(test, feature = "test-support"))]
pub use response::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use response::*;
#[cfg(any(test, feature = "test-support"))]
pub use selection::*;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use selection::*;
pub use server::*;
