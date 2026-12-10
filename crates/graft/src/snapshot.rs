use std::{
    hash::{Hash, Hasher},
    ops::RangeInclusive,
};

use crate::LogicalErr;
use crate::core::{
    LogId, PageCount,
    commit::Commit,
    logref::LogRef,
    lsn::{LSN, LSNRangeExt},
};
use thin_vec::{ThinVec, thin_vec};

/// A `Snapshot` represents a logical view of a Volume, possibly made
/// up of LSN ranges from multiple Logs.
#[derive(Clone)]
pub struct Snapshot {
    pub page_count: PageCount,
    path: ThinVec<LogRangeRef>,
    // Only volume snapshots can identify their first range as the local log.
    local_head: bool,
}

// SQLite derives its file change counter from snapshot identity. The role of
// a log on this peer is separate from the contents of the snapshot.
impl Hash for Snapshot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.page_count.hash(state);
        self.path.hash(state);
    }
}

/// A reference to a Log and a range of LSNs within that Log.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct LogRangeRef {
    pub log: LogId,
    pub lsns: RangeInclusive<LSN>,
}

impl std::fmt::Debug for LogRangeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}[{}]", self.log, self.lsns.to_string())
    }
}

impl LogRangeRef {
    pub fn start_ref(&self) -> LogRef {
        LogRef::new(self.log.clone(), *self.lsns.start())
    }

    pub fn end_ref(&self) -> LogRef {
        LogRef::new(self.log.clone(), *self.lsns.end())
    }
}

impl Snapshot {
    pub fn new(log: LogId, lsns: RangeInclusive<LSN>, page_count: PageCount) -> Self {
        assert!(!lsns.is_empty());
        Self {
            page_count,
            local_head: false,
            path: thin_vec![LogRangeRef { log, lsns }],
        }
    }

    pub(crate) fn new_local(log: LogId, lsns: RangeInclusive<LSN>, page_count: PageCount) -> Self {
        Self {
            local_head: true,
            ..Self::new(log, lsns, page_count)
        }
    }

    fn is_local_log(&self, log: &LogId) -> bool {
        self.local_head && self.head().is_some_and(|(head, _)| log == head)
    }

    pub(crate) fn check_required_leaf_hashes(
        &self,
        commit: &Commit,
        required: bool,
    ) -> Result<(), LogicalErr> {
        if required && commit.leaf_hashes.is_empty() && !self.is_local_log(&commit.log) {
            return Err(LogicalErr::MissingLeafHashes {
                log: commit.log.clone(),
                lsn: commit.lsn,
                min_lsn: LSN::FIRST,
            });
        }
        Ok(())
    }

    pub fn empty() -> Self {
        Self {
            page_count: PageCount::ZERO,
            local_head: false,
            path: thin_vec![],
        }
    }

    pub fn head(&self) -> Option<(&LogId, LSN)> {
        self.path
            .first()
            .map(|entry| (&entry.log, *entry.lsns.end()))
    }

    pub fn is_empty(&self) -> bool {
        self.path.is_empty()
    }

    pub fn append(&mut self, log: LogId, lsns: RangeInclusive<LSN>) {
        assert!(!lsns.is_empty());
        self.path.push(LogRangeRef { log, lsns });
    }

    /// iterate through all of the log range references in the snapshot
    pub fn iter(&self) -> std::slice::Iter<'_, LogRangeRef> {
        self.path.iter()
    }
}

impl IntoIterator for Snapshot {
    type Item = LogRangeRef;
    type IntoIter = thin_vec::IntoIter<LogRangeRef>;
    fn into_iter(self) -> Self::IntoIter {
        self.path.into_iter()
    }
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Snapshot").field(&self.path).finish()
    }
}
