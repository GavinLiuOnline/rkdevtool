//! Native host services shared by the desktop application, CLI and MCP server.
//! Hardware and filesystem resources live here; firmware rules remain in core.
mod connection;
mod library;
mod locks;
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
