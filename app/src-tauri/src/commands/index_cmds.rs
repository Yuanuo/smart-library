// Index maintenance shared by search, source scans, and the desktop commands.
use std::collections::VecDeque;
use std::time::Instant;
use super::*;

mod props_dirty;
mod dirty_index;
mod report;
mod folder_changes;
mod queue;
mod props_cmds;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod lost_id_tests;
#[cfg(test)]
mod deferred_dirty_tests;

pub(crate) use props_dirty::*;
pub use dirty_index::*;
pub use report::*;
pub use folder_changes::*;
pub use queue::*;
pub use props_cmds::*;

pub const DIRTY_IDLE_SECS: u64 = 3 * 60;
pub const DIRTY_MAX_WAIT_SECS: u64 = 10 * 60;
pub const DIRTY_POLL_SECS: u64 = 60;
