use std::fmt::Debug;
use std::sync::Arc;

use crate::core::commit::SegmentRangeRef;
use crate::local::fjall_storage::PageHashes;

use crate::{
    LogicalErr,
    local::fjall_storage::FjallStorage,
    remote::{Remote, RemoteErr, segment::segment_frame_iter},
    rt::action::{Action, Result},
};

/// Fetches one or more Segment frames and loads the pages into Storage.
#[derive(Debug)]
pub struct FetchSegment {
    pub range: SegmentRangeRef,
    pub leaf_hashes: PageHashes,
}

impl Action for FetchSegment {
    async fn run(self, storage: Arc<FjallStorage>, remote: Arc<Remote>) -> Result<()> {
        let bytes = remote
            .get_segment_range(&self.range.sid, self.range.bytes)
            .await?;
        let mut pages = segment_frame_iter(&bytes);
        let reader = storage.read();
        let mut batch = storage.batch();
        for pageidx in self.range.pageset.iter() {
            let page = pages
                .next()
                .transpose()
                .map_err(|source| RemoteErr::InvalidSegment {
                    sid: self.range.sid.clone(),
                    source,
                })?
                .ok_or_else(|| LogicalErr::PageNotFound { sid: self.range.sid.clone(), pageidx })?;
            self.leaf_hashes
                .verify_page(&reader, &self.range.sid, pageidx, &page)?;
            batch.write_page(self.range.sid.clone(), pageidx, page);
        }
        // The range holds exactly the expected pages. Anything after them is
        // a malformed segment, even though the expected pages verified.
        if pages.next().is_some() {
            return Err(RemoteErr::InvalidSegment {
                sid: self.range.sid.clone(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "data after the expected pages",
                ),
            }
            .into());
        }
        batch.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{PageIdx, SegmentId, page::Page, pageset::PageSet},
        remote::{RemoteConfig, segment::SegmentBuilder},
    };

    #[tokio::test]
    async fn short_frame_leaves_cache_empty() {
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let sid = SegmentId::random();
        let mut segment = SegmentBuilder::new();
        segment.write(PageIdx::FIRST, &Page::EMPTY);
        let (frames, chunks) = segment.finish();
        remote.put_segment(&sid, chunks).await.unwrap();
        let range = SegmentRangeRef {
            sid: sid.clone(),
            bytes: 0..frames[0].frame_size(),
            pageset: PageSet::from_range(PageIdx::FIRST..=PageIdx::FIRST.saturating_next()),
        };
        let result = FetchSegment {
            range,
            leaf_hashes: PageHashes::Inline(Default::default()),
        }
        .run(storage.clone(), remote)
        .await;
        assert!(
            matches!(result, Err(crate::GraftErr::Logical(LogicalErr::PageNotFound { pageidx, .. }))
            if pageidx == PageIdx::FIRST.saturating_next())
        );
        assert!(!storage.read().has_page(sid, PageIdx::FIRST).unwrap());
    }

    #[tokio::test]
    async fn data_after_expected_pages_is_rejected() {
        let storage = Arc::new(FjallStorage::open_temporary().unwrap());
        let remote = Arc::new(RemoteConfig::Memory.build().unwrap());
        let sid = SegmentId::random();
        let mut segment = SegmentBuilder::new();
        segment.write(PageIdx::FIRST, &Page::EMPTY);
        segment.write(PageIdx::FIRST.saturating_next(), &Page::EMPTY);
        let (frames, chunks) = segment.finish();
        remote.put_segment(&sid, chunks).await.unwrap();
        // The range claims one page but its bytes hold two.
        let range = SegmentRangeRef {
            sid: sid.clone(),
            bytes: 0..frames[0].frame_size(),
            pageset: PageSet::from_range(PageIdx::FIRST..=PageIdx::FIRST),
        };
        let result = FetchSegment {
            range,
            leaf_hashes: PageHashes::Inline(Default::default()),
        }
        .run(storage.clone(), remote)
        .await;
        assert!(
            matches!(
                result,
                Err(crate::GraftErr::Remote(RemoteErr::InvalidSegment { .. }))
            ),
            "{result:?}"
        );
        assert!(!storage.read().has_page(sid, PageIdx::FIRST).unwrap());
    }
}
