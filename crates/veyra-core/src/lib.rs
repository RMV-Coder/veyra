//! `veyra-core` — the repository facade Veyra is built on.
//!
//! Everything here reads and writes a standard Git repository through
//! [gitoxide](https://github.com/GitoxideLabs/gitoxide). Nothing in this crate stores
//! history in a non-Git format.
//!
//! The central abstraction is [`FlatTree`]: a sorted map from repository-relative path
//! to `(mode, object id)`. HEAD, the index, worktree snapshots and arbitrary trees can
//! all be flattened into one, which lets status, diff, switch, reset and undo share the
//! same comparison and application logic.

pub mod annotate;
pub mod archive;
pub mod attest;
pub mod autostash;
pub mod bundle;
pub mod checkout;
pub mod colour;
pub mod commit;
pub mod config;
pub mod conflicts;
pub mod dates;
pub mod delta;
pub mod diff;
pub mod fetch;
pub mod fetched;
pub mod file_text;
pub mod flat;
pub mod forkpoint;
pub mod fsck;
pub mod history;
pub mod hooks;
pub mod impact;
pub mod index;
pub mod listing;
pub mod log;
pub mod magic;
pub mod mailmap;
pub mod maintenance;
pub mod marks;
pub mod merge;
mod merge_names;
pub mod names;
pub mod needed;
pub mod notes;
pub mod objects;
pub mod partial;
pub mod patch;
pub mod patches;
pub mod pattern;
pub mod pick;
pub mod pretty;
pub mod progress;
pub mod promisor;
pub mod push;
mod racy;
mod receive;
pub mod reflog;
pub mod refs;
pub mod release;
pub mod remote;
pub mod repo;
pub mod rerere;
pub mod saving;
pub mod semantic;
pub mod sign;
pub mod sparse;
pub mod stash;
pub mod submodules;
pub mod text;
pub mod time;
pub mod trailers;
pub mod worktree;
pub mod worktrees;

pub use flat::{FlatEntry, FlatTree, PathChange};
pub use marks::IndexMarks;
pub use repo::{HeadState, Repo};

/// Re-export of the gitoxide crate so downstream crates use the exact same version.
pub use gix;
pub use gix::ObjectId;
pub use gix::bstr::{BStr, BString, ByteSlice, ByteVec};
pub use veyra_semantic as semantic_engine;

/// Short, human-friendly form of an object id (git's default abbreviation length).
pub fn short(id: &ObjectId) -> String {
    id.to_hex_with_len(7).to_string()
}
