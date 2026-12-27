//! maw CLI crate — all CLI-specific modules live here.
//!
//! The binary entry point is in `main.rs`. This lib.rs exposes CLI modules
//! so that `main.rs` can use them as `crate::module`.

pub mod agents;
pub mod audit;
pub mod changes;
pub mod doctor;
pub mod epoch;
pub mod epoch_gc;
pub mod epoch_lock;
#[allow(dead_code)]
pub mod error;
pub mod exec;
pub mod format;
pub mod fsck;
pub mod git_env;
pub mod git_hook;
pub mod init;
#[cfg(feature = "lfs")]
pub mod lfs_push;
pub mod merge_cmd;
pub mod migrate;
pub mod ops_log;
pub mod push;
pub mod ref_gc;
pub mod release;
pub mod release_prepare;
pub mod status;
pub mod telemetry;
pub mod tldr;
pub mod transport;
#[cfg(feature = "tui")]
pub mod tui;
pub mod undo;
pub mod upgrade;
pub mod vocab_hints;
pub mod workspace;
