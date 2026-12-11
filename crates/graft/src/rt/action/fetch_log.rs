use std::{collections::BTreeSet, sync::Arc};

use crate::core::{
    LogId,
    logref::LogRef,
    lsn::{LSN, LSNRangeExt},
};
use tokio_stream::StreamExt;

use crate::{
    err::LogicalErr,
    local::fjall_storage::FjallStorage,
    remote::Remote,
    rt::action::{Action, Result},
};

/// Fetches new commits and metadata from a remote.
#[derive(Debug)]
pub struct FetchLog {
    pub log: LogId,
    pub max_lsn: Option<LSN>,
    /// Additional requirement for this fetch (e.g. strict mode). The observed
    /// per-log boundary in storage always applies.
    pub leaf_hash_min_lsn: Option<LSN>,
}

impl Action for FetchLog {
    async fn run(self, storage: Arc<FjallStorage>, remote: Arc<Remote>) -> Result<()> {
        let start = storage
            .read()
            .latest_lsn(&self.log)?
            .map_or(LSN::FIRST, |lsn| lsn.next());
        let lsns = start..=self.max_lsn.unwrap_or(LSN::LAST);
        tracing::debug!(log = ?self.log, lsns = %lsns.to_string(), "fetching log");

        let mut fetched = Vec::new();
        let collected: Result<()> = async {
            let mut checkpoints = BTreeSet::new();
            let mut commits = remote.stream_commits_ordered(&self.log, lsns.iter());
            while let Some(commit) = commits.try_next().await? {
                for &lsn in commit.checkpoints() {
                    if lsn > commit.lsn {
                        return Err(LogicalErr::InvalidCheckpoint {
                            checkpoint: LogRef::new(self.log.clone(), lsn),
                        }
                        .into());
                    }
                    // The main stream already retrieved every LSN from start to this commit.
                    if lsn < start {
                        checkpoints.insert(lsn);
                    }
                }
                fetched.push(commit);
            }

            let mut commits = remote.stream_commits_ordered(&self.log, checkpoints.iter().copied());
            for &lsn in &checkpoints {
                let commit =
                    commits
                        .try_next()
                        .await?
                        .ok_or_else(|| LogicalErr::InvalidCheckpoint {
                            checkpoint: LogRef::new(self.log.clone(), lsn),
                        })?;
                fetched.push(commit);
            }
            Ok(())
        }
        .await;
        if let Err(err) = collected {
            // The fetch failed before anything could be stored. A binding
            // that checked out earlier in it has still been observed, so the
            // log keeps that boundary.
            if let Err(boundary_err) = storage.read_write().record_verified_boundary(
                &self.log,
                &fetched,
                self.leaf_hash_min_lsn,
            ) {
                tracing::warn!(?boundary_err, "failed to record the observed boundary");
            }
            return Err(err);
        }

        // Take the write lock only after network I/O. A concurrent push or
        // fetch may have stored one of these commits or established a boundary.
        Ok(storage.read_write().store_fetched_commits(
            &self.log,
            fetched,
            self.leaf_hash_min_lsn,
        )?)
    }
}
