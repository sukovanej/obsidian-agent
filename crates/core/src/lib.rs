//! Types and logic shared by the obsidian-agent server and client.

pub mod fsutil;
pub mod hash;
pub mod ignore;
pub mod merge;
pub mod path;
pub mod protocol;

pub use hash::content_hash;
pub use ignore::IgnoreRules;
pub use path::{PathError, VaultPath};
pub use protocol::{Base, ChangesResponse, FileEntry};
