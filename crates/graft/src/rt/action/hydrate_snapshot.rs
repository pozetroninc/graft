use std::sync::Arc;

use futures::TryStreamExt;
use itertools::Itertools;

use crate::{
    GraftErr, LogicalErr,
    core::{PageIdx, commit::SegmentRangeRef, lsn::LSN, pageset::PageSet},
    local::fjall_storage::FjallStorage,
    remote::Remote,
    rt::action::{Action, fetch_segment::FetchSegment},
    snapshot::Snapshot,
};

const HYDRATE_CONCURRENCY: usize = 5;

/// Downloads missing frames and verifies all visible cached pages.
#[derive(Debug)]
pub struct HydrateSnapshot {
    pub snapshot: Snapshot,
    pub require_leaf_hashes: bool,
}

impl Action for HydrateSnapshot {
    async fn run(self, storage: Arc<FjallStorage>, remote: Arc<Remote>) -> Result<(), GraftErr> {
        let reader = storage.read();
        let mut remaining = self
            .snapshot
            .page_count
            .last_pageidx()
            .map(|last| PageSet::from_range(PageIdx::FIRST..=last))
            .unwrap_or_default();
        let mut fetches = Vec::new();
        for stored in reader.commit_headers(&self.snapshot) {
            let stored = stored?;
            let commit = &stored.header;
            if !stored.verified {
                // Old inline indexes may predate fetch-time validation. A
                // strict reader may also be opening an existing permissive store.
                if self.snapshot.is_local_log(&commit.log) {
                    if !commit.leaf_hashes.is_empty() {
                        commit.verify_leaf_index(None)?;
                    }
                } else {
                    let required = if self.require_leaf_hashes {
                        Some(LSN::FIRST)
                    } else {
                        reader.log_boundary(&commit.log)?
                    };
                    commit.verify_leaf_index(required)?;
                }
            }
            let Some(idx) = commit.nonempty_segment() else {
                continue;
            };
            let hashes = stored.page_hashes();
            let mut missing = PageSet::EMPTY;
            for pageidx in remaining.cut(&idx.pageset).iter() {
                if let Some(page) = reader.read_page(idx.sid.clone(), pageidx)? {
                    hashes.verify_page(&reader, &idx.sid, pageidx, &page)?;
                } else {
                    missing.insert(pageidx);
                }
            }
            if missing.is_empty() {
                continue;
            }
            let frames = idx
                .iter_frames(|range| missing.contains_any(range))
                .coalesce(SegmentRangeRef::coalesce)
                .collect_vec();
            for range in frames {
                missing.cut(&range.pageset);
                fetches.push(FetchSegment { range, leaf_hashes: hashes.clone() });
            }
            if let Some(pageidx) = missing.first() {
                return Err(LogicalErr::PageNotFound { sid: idx.sid.clone(), pageidx }.into());
            }
        }
        futures::stream::iter(fetches.into_iter().map(Ok))
            .try_for_each_concurrent(HYDRATE_CONCURRENCY, |fetch| {
                fetch.run(storage.clone(), remote.clone())
            })
            .await
    }
}
