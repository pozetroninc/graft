use crate::core::{commit::Commit, page::Page};
use bilrost::{Message, OwnedMessage};
use bytes::{Bytes, BytesMut};

use crate::{
    local::fjall_storage::fjall_repr::{FjallRepr, FjallReprRef},
    volume::Volume,
};

use super::fjall_repr::DecodeErr;

impl FjallReprRef for Page {
    #[inline]
    fn as_slice(&self) -> impl AsRef<[u8]> {
        self
    }

    fn into_slice(self) -> fjall::Slice {
        self.into_bytes().into()
    }
}

impl FjallRepr for Page {
    fn try_from_slice(slice: fjall::Slice) -> Result<Self, DecodeErr> {
        Ok(Page::try_from(Bytes::from(slice))?)
    }
}

macro_rules! impl_fjallrepr_for_bilrost {
    ($($ty:ty),+) => {
        $(
            impl FjallReprRef for $ty {
                #[inline]
                fn as_slice(&self) -> impl AsRef<[u8]> {
                    self.encode_to_bytes()
                }

                #[inline]
                fn into_slice(self) -> fjall::Slice {
                    self.encode_to_bytes().into()
                }
            }

            impl FjallRepr for $ty {
                #[inline]
                fn try_from_slice(slice: fjall::Slice) -> Result<Self, DecodeErr> {
                    Ok(<$ty>::decode(Bytes::from(slice))?)
                }
            }
        )+
    };
}

// A present record with no boundary distinguishes an already scanned legacy log.
#[derive(Clone, Message)]
pub(super) struct LogIntegrity {
    #[bilrost(1)]
    pub leaf_hash_min_lsn: Option<crate::core::lsn::LSN>,
}

// Older log values are canonical bilrost Commits, whose first field has
// tag >= 1. A leading zero (tag 0) marks a locally verified Merkle header. Its leaves, if any, live in page_versions.
#[derive(Clone)]
pub(crate) struct StoredCommit {
    pub header: Commit,
    pub verified: bool,
}

impl FjallReprRef for StoredCommit {
    fn as_slice(&self) -> impl AsRef<[u8]> {
        let mut bytes =
            BytesMut::with_capacity(self.header.encoded_len() + usize::from(self.verified));
        if self.verified {
            bytes.extend_from_slice(&[0]);
        }
        self.header.encode(&mut bytes).expect("BytesMut grows");
        bytes.freeze()
    }
}

impl FjallRepr for StoredCommit {
    fn try_from_slice(slice: fjall::Slice) -> Result<Self, DecodeErr> {
        let bytes = Bytes::from(slice);
        let verified = bytes.first() == Some(&0);
        let header = Commit::decode(bytes.slice(usize::from(verified)..))?;
        Ok(Self { header, verified })
    }
}

// An empty value is the original page_versions row, also used for pages
// without a Merkle index. Indexed rows carry everything a cache hit needs.
#[derive(Clone, Default, Message)]
pub(crate) struct PageLeaf {
    #[bilrost(1)]
    pub sid: Option<crate::core::SegmentId>,
    #[bilrost(tag(2), encoding(plainbytes))]
    pub hash: [u8; 32],
}

impl_fjallrepr_for_bilrost!(Volume, Commit, LogIntegrity, PageLeaf);

impl FjallReprRef for () {
    #[inline]
    fn as_slice(&self) -> impl AsRef<[u8]> {
        []
    }

    #[inline]
    fn into_slice(self) -> fjall::Slice
    where
        Self: Sized,
    {
        Bytes::new().into()
    }
}

impl FjallRepr for () {
    fn try_from_slice(slice: fjall::Slice) -> Result<Self, DecodeErr> {
        if slice.is_empty() {
            Ok(())
        } else {
            Err(DecodeErr::NonemptyValue(slice.len()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_log::test;

    use crate::core::VolumeId;
    use crate::core::{LogId, PageCount, page::PAGESIZE};
    use crate::lsn;

    use crate::local::fjall_storage::fjall_repr::testutil::{
        test_empty_default, test_invalid, test_roundtrip,
    };

    #[test]
    fn test_page() {
        test_roundtrip(Page::test_filled(123));
        test_roundtrip(Page::EMPTY);
        test_invalid::<Page>(&b"a".repeat(PAGESIZE.as_usize() + 1));
    }

    #[test]
    fn test_volume() {
        test_roundtrip(Volume::new(
            VolumeId::random(),
            LogId::random(),
            LogId::random(),
            None,
            None,
        ));
        test_empty_default::<Volume>();
        test_invalid::<Volume>(&b"abc".repeat(123));
    }

    #[test]
    fn test_commit() {
        test_roundtrip(Commit::new(LogId::random(), lsn!(123), PageCount::new(456)));
        test_empty_default::<Commit>();
        test_invalid::<Commit>(&b"abc".repeat(123));
    }
}
