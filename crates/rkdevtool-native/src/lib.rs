//! Native host services shared by the desktop application, CLI and MCP server.
//! Hardware and filesystem resources live here; firmware rules remain in core.

// The transition lock and the USB3 helpers are kept for the RockUSB backend that
// exposes the 0x10 capability bit; they stay inert until that backend returns.
#![allow(dead_code)]

mod connection;
mod library;
mod locks;
#[cfg(target_os = "linux")]
mod maskrom;
mod service;
pub mod source;
mod types;
pub mod usb;

pub use library::{
    ensure_kind, hash_file, unix_now, Library, LibraryEntry, IMAGE_KIND, LOADER_KIND,
};
pub use rkdevtool_core::CancellationToken;
pub use service::{parse_storage, NativeService};
pub use types::*;
