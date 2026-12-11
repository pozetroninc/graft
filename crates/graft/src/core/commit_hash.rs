use std::{
    fmt::{Debug, Display},
    str::FromStr,
};

use crate::core::{
    LogId,
    cbe::CBE64,
    commit::LeafHashIndex,
    lsn::LSN,
    page::Page,
    page_count::PageCount,
    pageidx::PageIdx,
    zerocopy_ext::{self, ZerocopyErr},
};
use crate::derive_zerocopy_encoding;
use rs_merkle::{Hasher as MerkleHasher, MerkleTree};
use thiserror::Error;
use zerocopy::{Immutable, IntoBytes, KnownLayout, TryFromBytes, Unaligned};

/// The size of a `CommitHash` in bytes.
const COMMIT_HASH_SIZE: usize = 32;

/// The size of the hash portion of the `CommitHash` in bytes.
const HASH_SIZE: usize = 31;

/// Magic number to initialize commit hash computation
const COMMIT_HASH_MAGIC: [u8; 4] = [0x68, 0xA4, 0x19, 0x30];

// The length of an encoded CommitHash in base58.
// To calculate this compute ceil(32 * (log2(256) / log2(58)))
//
// Note: we require that CommitHash's always are their maximum length
// This is currently guaranteed for well-constructed CommitHash's due to the
// CommitHashPrefix occupying the most significant byte.
const ENCODED_LEN: usize = 44;

/// BLAKE3 hasher adapter for rs-merkle.
#[derive(Clone)]
pub struct Blake3Algorithm;

impl MerkleHasher for Blake3Algorithm {
    type Hash = [u8; 32];
    fn hash(data: &[u8]) -> [u8; 32] {
        blake3::hash(data).into()
    }
}

/// Computes the leaf hash for a single page.
///
/// This is the canonical leaf hash used both when building the Merkle tree
/// (in `CommitHashBuilder`) and when verifying individual pages on the read path.
pub fn compute_leaf_hash(pageidx: PageIdx, page: &Page) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&pageidx.to_u32().to_be_bytes());
    hasher.update(page.as_ref());
    *hasher.finalize().as_bytes()
}

/// Domain separator for the Merkle tree leaf nodes of a commit hash.
const MERKLE_NODE_DOMAIN: &[u8] = b"graft.merkle.node.v1";

/// Computes the Merkle tree node for a page from its leaf hash.
///
/// The node binds the leaf hash to its page index, so the commit hash commits
/// to which page each leaf belongs to and not only to the leaf values. The
/// `LeafHashIndex` stores the inner `leaf_hash`; this wrapping is applied
/// whenever a Merkle root is built or verified.
pub(crate) fn compute_merkle_node(pageidx: PageIdx, leaf_hash: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MERKLE_NODE_DOMAIN);
    hasher.update(&pageidx.to_u32().to_be_bytes());
    hasher.update(leaf_hash);
    *hasher.finalize().as_bytes()
}

/// Errors that can occur when generating or deserializing a Merkle inclusion proof.
#[derive(Error, Debug)]
pub enum MerkleProofError {
    #[error("cannot generate proof for empty tree")]
    EmptyTree,
    #[error("page index {0} not found in tree")]
    PageNotFound(PageIdx),
    #[error("proof deserialization failed: {0}")]
    Deserialize(String),
    #[error("cannot generate proof for an empty set of pages")]
    EmptyRequest,
    #[error("proof is too large to be encoded")]
    TooLarge,
}

/// Errors returned by the checked `CommitHashBuilder::try_build*` methods when
/// the written pages disagree with the counts declared to `CommitHashBuilder::new`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CommitHashBuildErr {
    #[error("commit declares {declared} changed pages but {written} were written")]
    CommitPagesMismatch { declared: PageCount, written: usize },
    #[error("page {pageidx} is beyond the declared volume page count {vol_pages}")]
    PageOutOfRange {
        pageidx: PageIdx,
        vol_pages: PageCount,
    },
}

#[derive(Debug, Error, PartialEq)]
pub enum CommitHashParseErr {
    #[error("invalid base58 encoding")]
    DecodeErr(#[from] bs58::decode::Error),

    #[error("invalid zerocopy encoding")]
    ZerocopyErr(#[from] zerocopy_ext::ZerocopyErr),

    #[error("invalid length")]
    InvalidLength,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    TryFromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
#[repr(u8)]
pub enum CommitHashPrefix {
    #[default]
    Value = b'C',
}

#[derive(
    Clone, PartialEq, Eq, Default, TryFromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
#[repr(C)]
pub struct CommitHash {
    prefix: CommitHashPrefix,
    hash: [u8; HASH_SIZE],
}

static_assertions::assert_eq_size!(CommitHash, [u8; COMMIT_HASH_SIZE]);

impl CommitHash {
    pub const ZERO: Self = Self {
        prefix: CommitHashPrefix::Value,
        hash: [0; HASH_SIZE],
    };

    #[cfg(any(test, feature = "testutil"))]
    pub fn testonly_random() -> Self {
        Self {
            prefix: CommitHashPrefix::Value,
            hash: rand::random(),
        }
    }

    pub(crate) fn from_root(metadata: &[u8], root: &[u8; 32]) -> Self {
        let mut final_hasher = blake3::Hasher::new();
        final_hasher.update(metadata);
        final_hasher.update(root);
        let hash = final_hasher.finalize();
        let mut bytes = *hash.as_bytes();
        bytes[0] = CommitHashPrefix::Value as u8;
        zerocopy::try_transmute!(bytes).expect("prefix byte manually set")
    }

    /// Encodes the `CommitHash` to base58 and returns it as a string
    #[inline]
    pub fn pretty(&self) -> String {
        bs58::encode(self.as_bytes()).into_string()
    }
}

impl TryFrom<[u8; COMMIT_HASH_SIZE]> for CommitHash {
    type Error = CommitHashParseErr;

    #[inline]
    fn try_from(value: [u8; COMMIT_HASH_SIZE]) -> Result<Self, Self::Error> {
        Ok(zerocopy::try_transmute!(value).map_err(ZerocopyErr::from)?)
    }
}

impl From<CommitHash> for [u8; COMMIT_HASH_SIZE] {
    #[inline]
    fn from(value: CommitHash) -> Self {
        zerocopy::transmute!(value)
    }
}

impl FromStr for CommitHash {
    type Err = CommitHashParseErr;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // verify the length
        if value.len() != ENCODED_LEN {
            return Err(CommitHashParseErr::InvalidLength);
        }

        // parse from base58
        let bytes: [u8; COMMIT_HASH_SIZE] = bs58::decode(value.as_bytes()).into_array_const()?;
        bytes.try_into()
    }
}

impl Debug for CommitHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CommitHash({})", self.pretty())
    }
}

impl Display for CommitHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.pretty())
    }
}

derive_zerocopy_encoding!(
    encode type (CommitHash)
    with size (COMMIT_HASH_SIZE)
    with empty (CommitHash::ZERO)
);

/// Metadata needed to verify a Merkle inclusion proof against a commit hash.
///
/// Contains the same fields fed to `CommitHashBuilder::new()`:
/// magic + `LogId` + LSN + `vol_pages` + `commit_pages`.
#[derive(Clone, Debug)]
pub struct CommitMetadata {
    commit_pages: PageCount,
    bytes: Vec<u8>,
}

impl CommitMetadata {
    /// Build metadata bytes from the same parameters as `CommitHashBuilder::new()`.
    pub fn new(log: LogId, lsn: LSN, vol_pages: PageCount, commit_pages: PageCount) -> Self {
        let mut bytes = Vec::with_capacity(4 + 16 + 8 + 4 + 4);
        bytes.extend_from_slice(&COMMIT_HASH_MAGIC);
        bytes.extend_from_slice(log.as_bytes());
        bytes.extend_from_slice(CBE64::from(lsn).as_bytes());
        bytes.extend_from_slice(&vol_pages.to_u32().to_be_bytes());
        bytes.extend_from_slice(&commit_pages.to_u32().to_be_bytes());
        Self { bytes, commit_pages }
    }

    /// Returns the raw metadata bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Builder for computing commit hashes using a Merkle tree of BLAKE3 hashes.
///
/// The hash incorporates the Log ID, LSN, page count, and page data
/// to ensure uniqueness and integrity verification. Each page becomes
/// a leaf in the Merkle tree (see `compute_merkle_node`), enabling per-page
/// inclusion proofs.
pub struct CommitHashBuilder {
    vol_pages: PageCount,
    commit_pages: PageCount,
    metadata_bytes: Vec<u8>,
    leaves: Vec<[u8; 32]>,
    leaf_page_indices: Vec<PageIdx>,
    last_pageidx: Option<PageIdx>,
}

impl CommitHashBuilder {
    /// Creates a new `CommitHashBuilder` initialized with the given metadata.
    pub fn new(log: LogId, lsn: LSN, vol_pages: PageCount, commit_pages: PageCount) -> Self {
        let metadata = CommitMetadata::new(log, lsn, vol_pages, commit_pages);
        Self {
            vol_pages,
            commit_pages,
            metadata_bytes: metadata.bytes,
            leaves: Vec::new(),
            leaf_page_indices: Vec::new(),
            last_pageidx: None,
        }
    }

    /// Writes a page to the hash computation.
    ///
    /// # Panics
    /// This method will panic if pages are written out of order by pageidx
    pub fn write_page(&mut self, pageidx: PageIdx, page: &Page) {
        // Ensure pages are written in order
        if let Some(last_pageidx) = self.last_pageidx.replace(pageidx) {
            assert!(
                pageidx > last_pageidx,
                "Pages must be written in order by pageidx. Last: {last_pageidx}, Current: {pageidx}"
            );
        }

        self.leaves.push(compute_leaf_hash(pageidx, page));
        self.leaf_page_indices.push(pageidx);
    }

    /// Checks the written pages against the counts declared to `new`: exactly
    /// `commit_pages` pages must have been written, and none may lie beyond
    /// `vol_pages`. A hash built from a builder that fails this check binds
    /// metadata that disagrees with its own tree: either no proof verifies
    /// against it, or commit ingestion rejects its page set.
    pub fn validate(&self) -> Result<(), CommitHashBuildErr> {
        if self.leaves.len() != self.commit_pages.to_usize() {
            return Err(CommitHashBuildErr::CommitPagesMismatch {
                declared: self.commit_pages,
                written: self.leaves.len(),
            });
        }
        // Pages are written in strictly increasing order, so only the last
        // one needs to be checked against the volume size.
        if let Some(pageidx) = self.last_pageidx
            && !self.vol_pages.contains(pageidx)
        {
            return Err(CommitHashBuildErr::PageOutOfRange { pageidx, vol_pages: self.vol_pages });
        }
        Ok(())
    }

    /// Internal method that computes the Merkle tree and commit hash.
    ///
    /// Constructs the tree once and reuses it, using the EMPTY_MERKLE sentinel
    /// as the root for empty trees.
    #[allow(clippy::type_complexity)]
    fn build_inner(
        self,
    ) -> (
        CommitHash,
        MerkleTree<Blake3Algorithm>,
        [u8; 32],
        Vec<[u8; 32]>,
        Vec<PageIdx>,
        Vec<u8>,
    ) {
        debug_assert!(
            self.validate().is_ok(),
            "BUG: CommitHashBuilder finalized with inconsistent pages: {:?}",
            self.validate()
        );

        let nodes: Vec<[u8; 32]> = self
            .leaf_page_indices
            .iter()
            .zip(&self.leaves)
            .map(|(pageidx, leaf)| compute_merkle_node(*pageidx, leaf))
            .collect();
        let tree = MerkleTree::<Blake3Algorithm>::from_leaves(&nodes);

        let merkle_root: [u8; 32] = if self.leaves.is_empty() {
            blake3::hash(b"EMPTY_MERKLE").into()
        } else {
            tree.root().expect("non-empty tree must have root")
        };

        let commit_hash = CommitHash::from_root(&self.metadata_bytes, &merkle_root);

        (
            commit_hash,
            tree,
            merkle_root,
            self.leaves,
            self.leaf_page_indices,
            self.metadata_bytes,
        )
    }

    /// Finalizes the hash computation and returns the `CommitHash`.
    ///
    /// The pages written must agree with the counts declared to `new` (see
    /// `validate`). This is checked with a debug assertion only; use
    /// `try_build` to get an error instead. The same applies to
    /// `build_with_leaf_hashes` and `build_with_tree`.
    pub fn build(self) -> CommitHash {
        self.build_inner().0
    }

    /// Like `build`, but returns an error if the pages written disagree with
    /// the declared counts.
    pub fn try_build(self) -> Result<CommitHash, CommitHashBuildErr> {
        self.validate()?;
        Ok(self.build())
    }

    /// Like `build_with_leaf_hashes`, but returns an error if the pages
    /// written disagree with the declared counts.
    pub fn try_build_with_leaf_hashes(
        self,
    ) -> Result<(CommitHash, LeafHashIndex), CommitHashBuildErr> {
        self.validate()?;
        Ok(self.build_with_leaf_hashes())
    }

    /// Like `build_with_tree`, but returns an error if the pages written
    /// disagree with the declared counts.
    pub fn try_build_with_tree(self) -> Result<(CommitHash, CommitMerkleTree), CommitHashBuildErr> {
        self.validate()?;
        Ok(self.build_with_tree())
    }

    /// Finalizes the hash computation and returns the `CommitHash` plus a
    /// `LeafHashIndex` mapping each page index to its leaf hash.
    pub fn build_with_leaf_hashes(self) -> (CommitHash, LeafHashIndex) {
        let (commit_hash, _tree, _root, leaves, indices, _metadata) = self.build_inner();
        let entries: Vec<(PageIdx, [u8; 32])> =
            indices.into_iter().zip(leaves.into_iter()).collect();
        let leaf_hashes = LeafHashIndex::new(&entries);
        (commit_hash, leaf_hashes)
    }

    /// Finalizes the hash computation and returns both the `CommitHash`
    /// and a `CommitMerkleTree` for generating inclusion proofs.
    pub fn build_with_tree(self) -> (CommitHash, CommitMerkleTree) {
        let (hash, tree, merkle_root, leaves, indices, metadata_bytes) = self.build_inner();
        (
            hash,
            CommitMerkleTree {
                tree,
                merkle_root,
                leaves,
                leaf_page_indices: indices,
                metadata_bytes,
            },
        )
    }
}

/// A Merkle tree built from a commit's pages, used to generate inclusion proofs.
pub struct CommitMerkleTree {
    tree: MerkleTree<Blake3Algorithm>,
    merkle_root: [u8; 32],
    leaves: Vec<[u8; 32]>,
    leaf_page_indices: Vec<PageIdx>,
    metadata_bytes: Vec<u8>,
}

impl CommitMerkleTree {
    /// Returns the Merkle root hash (including the EMPTY_MERKLE sentinel for empty trees).
    pub fn root(&self) -> [u8; 32] {
        self.merkle_root
    }

    /// Returns the total number of leaves in the tree.
    pub fn total_leaves(&self) -> usize {
        self.leaves.len()
    }

    /// Returns the metadata bytes used to bind the Merkle root to the commit hash.
    pub fn metadata_bytes(&self) -> &[u8] {
        &self.metadata_bytes
    }

    /// Generates a Merkle inclusion proof for the given page indices.
    ///
    /// The request must name at least one page. Repeated page indices are
    /// collapsed, so the proof covers each requested page once and `verify`
    /// expects one entry per distinct page.
    ///
    /// Returns an error if the request is empty or if any of the requested
    /// page indices are not in the tree.
    ///
    /// Note: `rs_merkle` computes the helper set with repeated linear scans,
    /// so generating a proof for `k` pages costs `O(k^2)` index comparisons.
    pub fn proof(
        &self,
        page_indices: &[PageIdx],
    ) -> Result<MerkleInclusionProof, MerkleProofError> {
        if self.leaves.is_empty() {
            return Err(MerkleProofError::EmptyTree);
        }
        if page_indices.is_empty() {
            return Err(MerkleProofError::EmptyRequest);
        }
        let total_leaves = self.leaves.len();
        if u32::try_from(total_leaves).is_err() {
            return Err(MerkleProofError::TooLarge);
        }

        // Map PageIdx -> leaf position using binary search (leaf_page_indices is sorted)
        let mut paired: Vec<(usize, PageIdx)> = Vec::with_capacity(page_indices.len());
        for pidx in page_indices {
            let pos = self
                .leaf_page_indices
                .binary_search(pidx)
                .map_err(|_| MerkleProofError::PageNotFound(*pidx))?;
            paired.push((pos, *pidx));
        }

        // Sort and deduplicate by position (rs-merkle requires sorted indices)
        paired.sort_unstable_by_key(|(pos, _)| *pos);
        paired.dedup_by_key(|(pos, _)| *pos);

        let (positions, leaf_page_indices): (Vec<usize>, Vec<PageIdx>) = paired.into_iter().unzip();

        let proof = self.tree.proof(&positions);
        debug_assert_eq!(
            Ok(proof.proof_hashes().len()),
            proof_shape(total_leaves, &positions, &leaf_page_indices),
            "BUG: helper count disagrees with rs_merkle"
        );
        let proof_bytes = proof.to_bytes();
        // The wire format carries the helper payload length as a u32.
        if u32::try_from(proof_bytes.len()).is_err() {
            return Err(MerkleProofError::TooLarge);
        }

        Ok(MerkleInclusionProof {
            proof_bytes,
            leaf_positions: positions,
            leaf_page_indices,
            total_leaves,
        })
    }
}

/// The size in bytes of one Merkle helper hash in a proof.
const HELPER_HASH_SIZE: usize = 32;

/// Validates the shape of a multiproof and returns the number of helper hashes
/// it must carry.
///
/// A well-formed proof for a tree of `total_leaves` leaves names between one
/// and `total_leaves` leaf positions, in strictly increasing order and all
/// below `total_leaves`, each paired with a page index, the page indexes also
/// strictly increasing. (Leaves are ordered by page index, so both sequences
/// increase together.) These rules make every proven position and every page
/// index unique, which is what lets `verify` match caller entries one to one.
///
/// The helper count is computed by walking up the tree: on each layer a known
/// node needs a helper unless its sibling is also known or does not exist (the
/// unpaired last node of an odd layer is promoted unchanged). This runs in
/// `O(k log n)` for `k` positions.
fn proof_shape(
    total_leaves: usize,
    positions: &[usize],
    page_indices: &[PageIdx],
) -> Result<usize, &'static str> {
    if positions.len() != page_indices.len() {
        return Err("position and page index counts differ");
    }
    if positions.is_empty() {
        return Err("proof covers no pages");
    }
    if positions.len() > total_leaves {
        return Err("proof covers more pages than the tree has leaves");
    }
    if !positions.is_sorted_by(|a, b| a < b) {
        return Err("leaf positions are not strictly increasing");
    }
    if positions.last().is_some_and(|last| *last >= total_leaves) {
        return Err("leaf position out of range");
    }
    if !page_indices.is_sorted_by(|a, b| a < b) {
        return Err("page indexes are not strictly increasing");
    }

    let mut helpers = 0usize;
    let mut layer = positions.to_vec();
    let mut width = total_leaves;
    while width > 1 {
        // Rewrite `layer` in place with the parent indices. The write cursor
        // never passes the read cursor.
        let (mut read, mut write) = (0, 0);
        while read < layer.len() {
            let node = layer[read];
            let sibling = node ^ 1;
            if node.is_multiple_of(2) && layer.get(read + 1) == Some(&sibling) {
                // Both children are known.
                read += 2;
            } else {
                // A left sibling that was known would have consumed this node
                // in the branch above, so the sibling is unknown here.
                if sibling < width {
                    helpers += 1;
                }
                read += 1;
            }
            layer[write] = node / 2;
            write += 1;
        }
        layer.truncate(write);
        width = width.div_ceil(2);
    }
    Ok(helpers)
}

/// A serializable Merkle inclusion proof for one or more pages in a commit.
///
/// Every value of this type is well formed (see `proof_shape`) and carries
/// exactly the helper hashes its positions imply: `CommitMerkleTree::proof`
/// and `from_bytes` are the only constructors and both enforce this.
#[derive(Clone, Debug)]
pub struct MerkleInclusionProof {
    proof_bytes: Vec<u8>,
    leaf_positions: Vec<usize>,
    leaf_page_indices: Vec<PageIdx>,
    total_leaves: usize,
}

impl MerkleInclusionProof {
    /// Verifies that the given pages are included in the commit identified by `commit_hash`.
    ///
    /// Reconstructs leaf hashes from the provided page entries, uses the Merkle proof
    /// to compute the root, then binds it to the metadata and checks against the commit hash.
    ///
    /// `page_entries` must contain exactly the pages the proof covers, each
    /// once, in any order. A `true` result authenticates every entry.
    ///
    /// Graft's own work here is linear in the number of entries when they are
    /// sorted by page index, and `O(k log k)` otherwise. `rs_merkle` still
    /// derives the helper positions with repeated linear scans, so its part of
    /// the reconstruction remains `O(k^2)` index comparisons for `k` pages.
    pub fn verify(
        &self,
        commit_hash: &CommitHash,
        metadata: &CommitMetadata,
        page_entries: &[(PageIdx, &Page)],
    ) -> bool {
        if self.total_leaves != metadata.commit_pages.to_usize()
            || page_entries.len() != self.leaf_page_indices.len()
        {
            return false;
        }

        // Re-check the shape before handing anything to rs_merkle, which
        // tolerates repeated positions and surplus helper hashes.
        let Ok(helpers) = proof_shape(
            self.total_leaves,
            &self.leaf_positions,
            &self.leaf_page_indices,
        ) else {
            return false;
        };
        if helpers.checked_mul(HELPER_HASH_SIZE) != Some(self.proof_bytes.len()) {
            return false;
        }

        // The proof's page indexes are strictly increasing. Put the caller's
        // entries in the same order and merge, so each entry is matched to
        // exactly one proven leaf. A repeated or foreign page index cannot
        // line up with a strictly increasing sequence of the same length.
        let sorted_entries;
        let entries = if page_entries.is_sorted_by(|a, b| a.0 < b.0) {
            page_entries
        } else {
            sorted_entries = {
                let mut entries = page_entries.to_vec();
                entries.sort_unstable_by_key(|(pidx, _)| *pidx);
                entries
            };
            &sorted_entries
        };

        let mut nodes: Vec<[u8; 32]> = Vec::with_capacity(entries.len());
        for (expected_pidx, (pidx, page)) in self.leaf_page_indices.iter().zip(entries) {
            if pidx != expected_pidx {
                return false;
            }
            let leaf = compute_leaf_hash(*pidx, page);
            nodes.push(compute_merkle_node(*pidx, &leaf));
        }

        // Deserialize the proof
        let proof = match rs_merkle::MerkleProof::<Blake3Algorithm>::try_from(
            self.proof_bytes.as_slice(),
        ) {
            Ok(p) => p,
            Err(_) => return false,
        };

        // Compute the root from the proof
        let computed_root = match proof.root(&self.leaf_positions, &nodes, self.total_leaves) {
            Ok(root) => root,
            Err(_) => return false,
        };

        // Bind metadata to the computed root, same as build_inner
        CommitHash::from_root(metadata.as_bytes(), &computed_root) == *commit_hash
    }

    /// Serializes the proof to bytes.
    ///
    /// Layout, all integers big-endian `u32`: `total_leaves`, `k`, then `k`
    /// pairs of (leaf position, page index), then the helper payload length in
    /// bytes followed by that many bytes of 32-byte helper hashes.
    pub fn to_bytes(&self) -> Vec<u8> {
        // Both constructors guarantee that every length and position fits the
        // wire format, so a failure here is a bug, never a silent truncation.
        let wire = |n: usize| -> [u8; 4] {
            u32::try_from(n)
                .expect("BUG: proof value does not fit the wire format")
                .to_be_bytes()
        };

        let mut out = Vec::new();

        out.extend_from_slice(&wire(self.total_leaves));
        out.extend_from_slice(&wire(self.leaf_positions.len()));

        // each (leaf position as u32, page index as u32) pair
        for (&pos, pidx) in self.leaf_positions.iter().zip(&self.leaf_page_indices) {
            out.extend_from_slice(&wire(pos));
            out.extend_from_slice(&pidx.to_u32().to_be_bytes());
        }

        out.extend_from_slice(&wire(self.proof_bytes.len()));
        out.extend_from_slice(&self.proof_bytes);

        out
    }

    /// Deserializes a proof from bytes.
    ///
    /// Accepts only the canonical encoding of a well-formed proof: the shape
    /// rules of `proof_shape` hold, the helper payload is exactly as long as
    /// the positions imply, and the input ends with the helper payload.
    pub fn from_bytes(data: &[u8]) -> Result<Self, MerkleProofError> {
        fn err(msg: &str) -> MerkleProofError {
            MerkleProofError::Deserialize(msg.to_string())
        }
        fn read_u32(data: &mut &[u8]) -> Result<u32, MerkleProofError> {
            let (head, rest) = data
                .split_first_chunk::<4>()
                .ok_or_else(|| err("proof data too short"))?;
            *data = rest;
            Ok(u32::from_be_bytes(*head))
        }
        fn to_usize(n: u32) -> Result<usize, MerkleProofError> {
            usize::try_from(n).map_err(|_| err("value does not fit in memory"))
        }

        let mut rest = data;

        let total_leaves = to_usize(read_u32(&mut rest)?)?;
        let num_positions = to_usize(read_u32(&mut rest)?)?;
        if num_positions == 0 {
            return Err(err("proof covers no pages"));
        }
        if num_positions > total_leaves {
            return Err(err("proof covers more pages than the tree has leaves"));
        }

        // Each entry is a (u32 position, u32 page_idx) pair = 8 bytes. Take
        // the table from what is left of the input before allocating for it.
        let (table, mut rest) = num_positions
            .checked_mul(8)
            .and_then(|len| rest.split_at_checked(len))
            .ok_or_else(|| err("proof data too short for positions"))?;

        let mut leaf_positions = Vec::with_capacity(num_positions);
        let mut leaf_page_indices = Vec::with_capacity(num_positions);
        let mut entry = table;
        while !entry.is_empty() {
            let pos = to_usize(read_u32(&mut entry)?)?;
            let pidx_raw = read_u32(&mut entry)?;
            let pidx = PageIdx::try_new(pidx_raw)
                .ok_or_else(|| err(&format!("invalid page index: {pidx_raw}")))?;
            leaf_positions.push(pos);
            leaf_page_indices.push(pidx);
        }

        let helpers =
            proof_shape(total_leaves, &leaf_positions, &leaf_page_indices).map_err(err)?;

        // The helper payload must be exactly the hashes the positions imply
        // and must be the last thing in the input. Check before copying it.
        let proof_len = to_usize(read_u32(&mut rest)?)?;
        if helpers.checked_mul(HELPER_HASH_SIZE) != Some(proof_len) {
            return Err(err("helper payload length does not match proof shape"));
        }
        if rest.len() < proof_len {
            return Err(err("proof data too short for proof bytes"));
        }
        if rest.len() > proof_len {
            return Err(err("trailing bytes after proof"));
        }

        Ok(Self {
            proof_bytes: rest.to_vec(),
            leaf_positions,
            leaf_page_indices,
            total_leaves,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::panic;

    use super::*;
    use crate::{lsn, pageidx};
    use bilrost::{Message, OwnedMessage};
    use test_log::test;

    #[test]
    fn test_commit_hash_bilrost() {
        #[derive(Message, Debug, PartialEq, Eq)]
        struct TestMsg {
            hash: Option<CommitHash>,
        }

        let msg = TestMsg {
            hash: Some(CommitHash::testonly_random()),
        };
        let b = msg.encode_to_bytes();
        let decoded: TestMsg = TestMsg::decode(b).unwrap();
        assert_eq!(decoded, msg, "Decoded message does not match original");
    }

    #[test]
    fn test_commit_hash_builder_table() {
        let log: LogId = "74ggbzxuMf-2uAmM7FwXntwW".parse().unwrap();

        struct TestCase {
            name: &'static str,
            log: LogId,
            lsn: LSN,
            page_count: PageCount,
            pages: Vec<(PageIdx, Page)>,
            expected_hash: &'static str,
        }

        let test_cases = vec![
            TestCase {
                name: "empty_log",
                log: log.clone(),
                lsn: lsn!(1),
                page_count: PageCount::ZERO,
                pages: vec![],
                expected_hash: "5XLfiYoRNuPT236PErRR4MDrx3SRnoCjtzg2tDwAoBf8",
            },
            TestCase {
                name: "single_page",
                log: log.clone(),
                lsn: lsn!(42),
                page_count: PageCount::new(1),
                pages: vec![(pageidx!(1), Page::test_filled(0xAA))],
                expected_hash: "5X6K5QFnKe6YpjDfv72RxnqPFVxbcYPFXHcTb4BoZxbJ",
            },
            TestCase {
                name: "multiple_pages",
                log,
                lsn: lsn!(123),
                page_count: PageCount::new(2),
                pages: vec![
                    (pageidx!(1), Page::test_filled(0x11)),
                    (pageidx!(2), Page::test_filled(0x22)),
                ],
                expected_hash: "5Z6q5epmz4Bh5GZqgzsfmrZCYaKmsDYiyKX6hoimEYM1",
            },
        ];

        for test_case in test_cases {
            let commit_pages = PageCount::new(test_case.pages.len() as u32);
            let mut builder = CommitHashBuilder::new(
                test_case.log,
                test_case.lsn,
                test_case.page_count,
                commit_pages,
            );

            for (pageidx, page) in test_case.pages {
                builder.write_page(pageidx, &page);
            }

            let hash = builder.build();
            println!("hash for case {}: {}", test_case.name, hash.pretty());
            let expected_hash: CommitHash = test_case.expected_hash.parse().unwrap();

            assert_eq!(
                hash,
                expected_hash,
                "Hash mismatch for test case: {}. Expected: {}, Got: {}",
                test_case.name,
                test_case.expected_hash,
                hash.pretty()
            );
            assert_eq!(
                &hash.pretty(),
                test_case.expected_hash,
                "Pretty format mismatch for test case: {}. Expected: {}, Got: {}",
                test_case.name,
                test_case.expected_hash,
                hash.pretty()
            );
        }
    }

    #[test]
    #[should_panic(expected = "Pages must be written in order by pageidx")]
    fn test_commit_hash_builder_page_order_panic() {
        let mut builder = CommitHashBuilder::new(
            LogId::random(),
            LSN::FIRST,
            PageCount::ZERO,
            PageCount::ZERO,
        );
        builder.write_page(pageidx!(2), &Page::test_filled(0x22));
        builder.write_page(pageidx!(1), &Page::test_filled(0x11)); // This should panic
    }

    #[test]
    fn test_commit_hash_from_str() {
        let hash: CommitHash = "5aNs8RN7tSRqfi66ubcPqSVqrWBGbaPU6C4mBVp6NYgo"
            .parse()
            .unwrap();
        let encoded = hash.pretty();
        let decoded: CommitHash = encoded.parse().unwrap();
        assert_eq!(hash, decoded);
    }

    #[test]
    fn test_commit_hash_from_str_invalid() {
        // Test various invalid inputs
        let invalid_cases = vec![
            "",      // empty string
            "short", // too short
            "verylongstringthatiswaytoologtobeahashverylongstringthatiswaytoologtobeahashverylongstringthatiswaytoologtobeahash", // too long
            "invalid!@#$%^&*()characters", // invalid characters
            "5aNs8RN7tSRqfi66ubcPqSVqrWBGbaPU6C4mBVp6NYg", // wrong length (43 chars)
            "5aNs8RN7tSRqfi66ubcPqSVqrWBGbaPU6C4mBVp6NYgoY", // wrong length (45 chars)
            "4aNs8RN7tSRqfi66ubcPqSVqrWBGbaPU6C4mBVp6NYgo", // wrong prefix
        ];

        for case in invalid_cases {
            if let Ok(hash) = case.parse::<CommitHash>() {
                panic!(
                    "Expected error for case: `{}`, but parsed successfully: {}",
                    case,
                    hash.pretty()
                )
            }
        }
    }

    #[test]
    fn test_build_matches_build_with_tree() {
        let log = LogId::random();
        let lsn = lsn!(10);
        let vol_pages = PageCount::new(3);
        let commit_pages = PageCount::new(3);

        let pages = vec![
            (pageidx!(1), Page::test_filled(0x01)),
            (pageidx!(2), Page::test_filled(0x02)),
            (pageidx!(3), Page::test_filled(0x03)),
        ];

        // Build with build()
        let mut builder1 = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder1.write_page(*idx, page);
        }
        let hash1 = builder1.build();

        // Build with build_with_tree()
        let mut builder2 = CommitHashBuilder::new(log, lsn, vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder2.write_page(*idx, page);
        }
        let (hash2, _tree) = builder2.build_with_tree();

        assert_eq!(
            hash1, hash2,
            "build() and build_with_tree() must produce the same hash"
        );
    }

    #[test]
    fn test_merkle_proof_single_page() {
        let log = LogId::random();
        let lsn = lsn!(1);
        let vol_pages = PageCount::new(1);
        let commit_pages = PageCount::new(1);
        let page = Page::test_filled(0xAB);

        let mut builder = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
        builder.write_page(pageidx!(1), &page);
        let (hash, tree) = builder.build_with_tree();

        let proof = tree
            .proof(&[pageidx!(1)])
            .expect("proof generation should succeed");

        let metadata = CommitMetadata::new(log, lsn, vol_pages, commit_pages);
        assert!(
            proof.verify(&hash, &metadata, &[(pageidx!(1), &page)]),
            "proof should verify for correct page"
        );
    }

    #[test]
    fn proof_rejects_leaf_count_inconsistent_with_bound_metadata() {
        let log = LogId::random();
        let page = Page::test_filled(1);
        let count = PageCount::new(2);
        let metadata = CommitMetadata::new(log.clone(), LSN::FIRST, count, count);
        // The root and hash agree, but only one of the declared two leaves exists.
        // The builder refuses to produce this, so bind the root by hand.
        let mut builder = CommitHashBuilder::new(log, LSN::FIRST, count, PageCount::ONE);
        builder.write_page(PageIdx::FIRST, &page);
        let (_, tree) = builder.build_with_tree();
        let hash = CommitHash::from_root(metadata.as_bytes(), &tree.root());
        let proof = tree.proof(&[PageIdx::FIRST]).unwrap();
        assert!(!proof.verify(&hash, &metadata, &[(PageIdx::FIRST, &page)]));
    }

    #[test]
    fn test_merkle_proof_multi_page() {
        let log = LogId::random();
        let lsn = lsn!(5);
        let vol_pages = PageCount::new(4);
        let commit_pages = PageCount::new(4);

        let pages = vec![
            (pageidx!(1), Page::test_filled(0x10)),
            (pageidx!(2), Page::test_filled(0x20)),
            (pageidx!(3), Page::test_filled(0x30)),
            (pageidx!(4), Page::test_filled(0x40)),
        ];

        let mut builder = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder.write_page(*idx, page);
        }
        let (hash, tree) = builder.build_with_tree();

        let metadata = CommitMetadata::new(log.clone(), lsn, vol_pages, commit_pages);

        // Prove a subset (pages 2 and 4)
        let proof = tree
            .proof(&[pageidx!(2), pageidx!(4)])
            .expect("proof generation should succeed");
        assert!(
            proof.verify(
                &hash,
                &metadata,
                &[(pageidx!(2), &pages[1].1), (pageidx!(4), &pages[3].1)]
            ),
            "proof should verify for subset of pages"
        );

        // Prove all pages
        let proof_all = tree
            .proof(&[pageidx!(1), pageidx!(2), pageidx!(3), pageidx!(4)])
            .expect("proof generation should succeed");
        let all_entries: Vec<(PageIdx, &Page)> = pages.iter().map(|(i, p)| (*i, p)).collect();
        assert!(
            proof_all.verify(&hash, &metadata, &all_entries),
            "proof should verify for all pages"
        );
    }

    #[test]
    fn test_merkle_proof_roundtrip() {
        let log = LogId::random();
        let lsn = lsn!(1);
        let vol_pages = PageCount::new(2);
        let commit_pages = PageCount::new(2);

        let pages = vec![
            (pageidx!(1), Page::test_filled(0xAA)),
            (pageidx!(2), Page::test_filled(0xBB)),
        ];

        let mut builder = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder.write_page(*idx, page);
        }
        let (hash, tree) = builder.build_with_tree();

        let proof = tree
            .proof(&[pageidx!(1)])
            .expect("proof generation should succeed");

        // Serialize and deserialize
        let serialized = proof.to_bytes();
        let deserialized =
            MerkleInclusionProof::from_bytes(&serialized).expect("deserialization should succeed");

        let metadata = CommitMetadata::new(log, lsn, vol_pages, commit_pages);
        assert!(
            deserialized.verify(&hash, &metadata, &[(pageidx!(1), &pages[0].1)]),
            "deserialized proof should still verify"
        );
    }

    #[test]
    fn test_merkle_proof_wrong_page_fails() {
        let log = LogId::random();
        let lsn = lsn!(1);
        let vol_pages = PageCount::new(2);
        let commit_pages = PageCount::new(2);

        let pages = vec![
            (pageidx!(1), Page::test_filled(0xAA)),
            (pageidx!(2), Page::test_filled(0xBB)),
        ];

        let mut builder = CommitHashBuilder::new(log.clone(), lsn, vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder.write_page(*idx, page);
        }
        let (hash, tree) = builder.build_with_tree();

        // Generate proof for page 1
        let proof = tree
            .proof(&[pageidx!(1)])
            .expect("proof generation should succeed");

        let metadata = CommitMetadata::new(log, lsn, vol_pages, commit_pages);

        // Try to verify with wrong page data
        let wrong_page = Page::test_filled(0xCC);
        assert!(
            !proof.verify(&hash, &metadata, &[(pageidx!(1), &wrong_page)]),
            "proof should NOT verify with wrong page data"
        );
    }

    fn node_root(leaves: &[(PageIdx, [u8; 32])]) -> [u8; 32] {
        let nodes: Vec<[u8; 32]> = leaves
            .iter()
            .map(|(pageidx, leaf)| compute_merkle_node(*pageidx, leaf))
            .collect();
        MerkleTree::<Blake3Algorithm>::from_leaves(&nodes)
            .root()
            .unwrap()
    }

    #[test]
    fn merkle_node_preimage_and_determinism() {
        let leaf = [0x5A; 32];
        let mut preimage = b"graft.merkle.node.v1".to_vec();
        preimage.extend_from_slice(&7u32.to_be_bytes());
        preimage.extend_from_slice(&leaf);
        let expected: [u8; 32] = blake3::hash(&preimage).into();
        assert_eq!(compute_merkle_node(pageidx!(7), &leaf), expected);
        assert_eq!(
            compute_merkle_node(pageidx!(7), &leaf),
            compute_merkle_node(pageidx!(7), &leaf)
        );
        assert_ne!(
            compute_merkle_node(pageidx!(7), &leaf),
            compute_merkle_node(pageidx!(8), &leaf)
        );
    }

    #[test]
    fn commit_hash_wraps_each_leaf_with_its_pageidx() {
        let log = LogId::random();
        let (p1, p2) = (Page::test_filled(0x11), Page::test_filled(0x22));
        let count = PageCount::new(2);
        let mut builder = CommitHashBuilder::new(log.clone(), lsn!(3), count, count);
        builder.write_page(pageidx!(1), &p1);
        builder.write_page(pageidx!(2), &p2);
        let (hash, leaves) = builder.build_with_leaf_hashes();

        // The leaf index keeps the inner leaf hashes.
        let l1 = compute_leaf_hash(pageidx!(1), &p1);
        let l2 = compute_leaf_hash(pageidx!(2), &p2);
        assert_eq!(
            leaves.iter().collect::<Vec<_>>(),
            [(pageidx!(1), l1), (pageidx!(2), l2)]
        );

        // Rebuild the hash from first principles.
        // Nodes are built from raw preimages, so this pins the construction
        // independently of `compute_merkle_node`.
        let node = |idx: u32, leaf: &[u8; 32]| -> [u8; 32] {
            let mut preimage = b"graft.merkle.node.v1".to_vec();
            preimage.extend_from_slice(&idx.to_be_bytes());
            preimage.extend_from_slice(leaf);
            blake3::hash(&preimage).into()
        };
        let (n1, n2) = (node(1, &l1), node(2, &l2));
        let root: [u8; 32] = blake3::hash(&[n1, n2].concat()).into();
        let metadata = CommitMetadata::new(log, lsn!(3), count, count);
        let mut bytes: [u8; 32] = blake3::hash(&[metadata.as_bytes(), &root].concat()).into();
        bytes[0] = b'C';
        assert_eq!(hash, CommitHash::try_from(bytes).unwrap());
    }

    #[test]
    fn relabelling_leaves_changes_the_root() {
        let (a, b) = ([0xAA; 32], [0xBB; 32]);
        let genuine = node_root(&[(pageidx!(1), a), (pageidx!(2), b)]);
        // Same leaf values in the same tree positions, page indexes swapped.
        assert_ne!(genuine, node_root(&[(pageidx!(2), a), (pageidx!(1), b)]));
        // Same leaf values, one leaf moved to another page index.
        assert_ne!(genuine, node_root(&[(pageidx!(1), a), (pageidx!(3), b)]));
        // The raw-leaf tree cannot tell these apart.
        let raw = MerkleTree::<Blake3Algorithm>::from_leaves(&[a, b])
            .root()
            .unwrap();
        assert_ne!(genuine, raw);
    }

    #[test]
    fn merkle_proof_roundtrip_rejects_tampering_and_relabel() {
        let log = LogId::random();
        let lsn = lsn!(9);
        let count = PageCount::new(3);
        let pages: Vec<(PageIdx, Page)> = (1..=3)
            .map(|i| (PageIdx::try_new(i).unwrap(), Page::test_filled(i as u8)))
            .collect();
        let mut builder = CommitHashBuilder::new(log.clone(), lsn, count, count);
        for (idx, page) in &pages {
            builder.write_page(*idx, page);
        }
        let (hash, tree) = builder.build_with_tree();
        let metadata = CommitMetadata::new(log, lsn, count, count);
        let page2 = &pages[1].1;

        let bytes = tree.proof(&[pageidx!(2)]).unwrap().to_bytes();
        let proof = MerkleInclusionProof::from_bytes(&bytes).unwrap();
        assert!(proof.verify(&hash, &metadata, &[(pageidx!(2), page2)]));

        // Tampered page bytes.
        let tampered = Page::test_filled(0xEE);
        assert!(!proof.verify(&hash, &metadata, &[(pageidx!(2), &tampered)]));

        // Same position and page bytes, claimed under a different page index.
        let mut relabelled = bytes;
        relabelled[12..16].copy_from_slice(&3u32.to_be_bytes());
        let relabelled = MerkleInclusionProof::from_bytes(&relabelled).unwrap();
        assert!(!relabelled.verify(&hash, &metadata, &[(pageidx!(3), page2)]));
        assert!(!proof.verify(&hash, &metadata, &[(pageidx!(3), page2)]));
    }

    type Fixture = (
        CommitHash,
        CommitMerkleTree,
        CommitMetadata,
        Vec<(PageIdx, Page)>,
    );

    /// A commit of `n` pages at page indexes 2, 4, .., 2n, so that leaf
    /// positions and page indexes never coincide.
    fn fixture(n: u32) -> Fixture {
        let log = LogId::random();
        let pages: Vec<(PageIdx, Page)> = (1..=n)
            .map(|i| (PageIdx::try_new(i * 2).unwrap(), Page::test_filled(i as u8)))
            .collect();
        let vol_pages = PageCount::new(n * 2);
        let commit_pages = PageCount::new(n);
        let mut builder = CommitHashBuilder::new(log.clone(), lsn!(7), vol_pages, commit_pages);
        for (idx, page) in &pages {
            builder.write_page(*idx, page);
        }
        let (hash, tree) = builder.try_build_with_tree().unwrap();
        let metadata = CommitMetadata::new(log, lsn!(7), vol_pages, commit_pages);
        (hash, tree, metadata, pages)
    }

    /// Hand-encodes a proof. `proof_len` is the declared helper payload length.
    fn encode_raw(total: u32, entries: &[(u32, u32)], proof_len: u32, helpers: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (pos, pidx) in entries {
            out.extend_from_slice(&pos.to_be_bytes());
            out.extend_from_slice(&pidx.to_be_bytes());
        }
        out.extend_from_slice(&proof_len.to_be_bytes());
        out.extend_from_slice(helpers);
        out
    }

    fn encode(total: u32, entries: &[(u32, u32)], helpers: &[u8]) -> Vec<u8> {
        encode_raw(total, entries, helpers.len() as u32, helpers)
    }

    /// The helper payload of an encoded proof covering `k` pages.
    fn helpers_of(bytes: &[u8], k: usize) -> &[u8] {
        &bytes[8 + 8 * k + 4..]
    }

    #[track_caller]
    fn assert_decode_err(bytes: &[u8], expected: &str) {
        match MerkleInclusionProof::from_bytes(bytes) {
            Err(MerkleProofError::Deserialize(msg)) => assert!(
                msg.contains(expected),
                "expected error containing {expected:?}, got {msg:?}"
            ),
            other => panic!("expected a decode error containing {expected:?}, got {other:?}"),
        }
    }

    /// True if a verifier that decodes `bytes` and checks `entries` would
    /// accept the whole batch.
    fn accepted(
        bytes: &[u8],
        hash: &CommitHash,
        metadata: &CommitMetadata,
        entries: &[(PageIdx, &Page)],
    ) -> bool {
        MerkleInclusionProof::from_bytes(bytes).is_ok_and(|p| p.verify(hash, metadata, entries))
    }

    // Regression for the multiproof forgery: rs_merkle collapses repeated
    // positions, so a third entry riding on position 1 never reached the root
    // and an uncommitted page verified under a genuine commit hash.
    #[test]
    fn proof_with_duplicate_position_cannot_smuggle_uncommitted_page() {
        let (hash, _tree, metadata, pages) = fixture(2);
        let evil = Page::test_filled(0xEE);
        // Pages 2 and 4 are committed at positions 0 and 1. Page 5 is not committed.
        let bytes = encode(2, &[(0, 2), (1, 4), (1, 5)], &[]);
        let entries = [
            (pages[0].0, &pages[0].1),
            (pages[1].0, &pages[1].1),
            (pageidx!(5), &evil),
        ];
        assert!(
            !accepted(&bytes, &hash, &metadata, &entries),
            "uncommitted page 5 accepted"
        );
        assert_decode_err(&bytes, "more pages than the tree has leaves");

        // The same trick in a larger tree, where k <= total_leaves holds.
        let (hash, tree, metadata, pages) = fixture(4);
        let genuine = tree.proof(&[pages[0].0, pages[1].0]).unwrap().to_bytes();
        let bytes = encode(4, &[(0, 2), (1, 4), (1, 5)], helpers_of(&genuine, 2));
        assert!(
            !accepted(&bytes, &hash, &metadata, &entries),
            "uncommitted page 5 accepted"
        );
        assert_decode_err(&bytes, "leaf positions are not strictly increasing");
    }

    // The proof names page 4 twice and the caller's second copy carries
    // different bytes. The per-entry `find` used to check only the first.
    #[test]
    fn proof_with_duplicate_page_index_cannot_smuggle_second_copy() {
        let (hash, tree, metadata, pages) = fixture(4);
        let evil = Page::test_filled(0xEE);
        let genuine = tree.proof(&[pages[0].0, pages[1].0]).unwrap().to_bytes();
        let helpers = helpers_of(&genuine, 2);
        let entries = [
            (pages[0].0, &pages[0].1),
            (pages[1].0, &pages[1].1),
            (pages[1].0, &evil),
        ];
        let bytes = encode(4, &[(0, 2), (1, 4), (1, 4)], helpers);
        assert!(!accepted(&bytes, &hash, &metadata, &entries));
        assert_decode_err(&bytes, "leaf positions are not strictly increasing");

        // Distinct positions, repeated page index.
        let bytes = encode(4, &[(0, 2), (1, 4), (2, 4)], helpers);
        assert!(!accepted(&bytes, &hash, &metadata, &entries));
        assert_decode_err(&bytes, "page indexes are not strictly increasing");
    }

    #[test]
    fn from_bytes_rejects_malformed_shapes() {
        let (_hash, tree, _metadata, pages) = fixture(4);
        let one = tree.proof(&[pages[0].0]).unwrap().to_bytes();
        let one = helpers_of(&one, 1);
        let two = tree.proof(&[pages[0].0, pages[1].0]).unwrap().to_bytes();
        let two = helpers_of(&two, 2);

        // The well-formed baselines decode.
        MerkleInclusionProof::from_bytes(&encode(4, &[(0, 2)], one)).unwrap();
        MerkleInclusionProof::from_bytes(&encode(4, &[(0, 2), (1, 4)], two)).unwrap();

        let not_increasing = "leaf positions are not strictly increasing";
        let cases: &[(&str, Vec<u8>, &str)] = &[
            ("k = 0", encode(4, &[], &[]), "covers no pages"),
            ("k = 0, empty tree", encode(0, &[], &[]), "covers no pages"),
            (
                "k > total",
                encode(1, &[(0, 2), (1, 4)], &[]),
                "more pages than the tree has leaves",
            ),
            (
                "k > total, empty tree",
                encode(0, &[(0, 2)], &[]),
                "more pages than the tree has leaves",
            ),
            (
                "duplicate position",
                encode(4, &[(0, 2), (0, 4)], two),
                not_increasing,
            ),
            (
                "unsorted positions",
                encode(4, &[(1, 2), (0, 4)], two),
                not_increasing,
            ),
            (
                "position == total",
                encode(4, &[(4, 2)], one),
                "leaf position out of range",
            ),
            (
                "position far out of range",
                encode(4, &[(0, 2), (u32::MAX, 4)], two),
                "leaf position out of range",
            ),
            (
                "duplicate page index",
                encode(4, &[(0, 2), (1, 2)], two),
                "page indexes are not strictly increasing",
            ),
            (
                "unsorted page indexes",
                encode(4, &[(0, 4), (1, 2)], two),
                "page indexes are not strictly increasing",
            ),
            (
                "page index zero",
                encode(4, &[(0, 0)], one),
                "invalid page index",
            ),
        ];
        for (name, bytes, expected) in cases {
            match MerkleInclusionProof::from_bytes(bytes) {
                Err(MerkleProofError::Deserialize(msg)) => {
                    assert!(msg.contains(expected), "{name}: unexpected error {msg:?}")
                }
                other => panic!("{name}: expected a decode error, got {other:?}"),
            }
        }
    }

    #[test]
    fn from_bytes_rejects_counts_larger_than_the_input() {
        // A table of u32::MAX entries is declared but not present. This must
        // fail on the length check, before any allocation sized by the count.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        bytes.extend_from_slice(&[0; 12]);
        assert_decode_err(&bytes, "too short for positions");

        // 2^29 entries: the table length wraps to zero in a 32-bit usize.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        bytes.extend_from_slice(&0x2000_0000u32.to_be_bytes());
        bytes.extend_from_slice(&[0; 4]);
        assert_decode_err(&bytes, "too short for positions");

        // A helper payload of u32::MAX bytes is declared but not present.
        let bytes = encode_raw(4, &[(0, 2)], u32::MAX, &[]);
        assert_decode_err(&bytes, "helper payload length");
    }

    #[test]
    fn from_bytes_rejects_noncanonical_helper_payloads_and_trailing_bytes() {
        let (hash, tree, metadata, pages) = fixture(5);
        let entry = [(pages[0].0, &pages[0].1)];
        let good = tree.proof(&[pages[0].0]).unwrap().to_bytes();
        let helpers = helpers_of(&good, 1);
        assert_eq!(helpers.len(), 3 * 32);
        assert_eq!(good, encode(5, &[(0, 2)], helpers));
        assert!(accepted(&good, &hash, &metadata, &entry));

        // Trailing bytes after a complete proof.
        for extra in [1, 4, 32] {
            let mut bytes = good.clone();
            bytes.extend(std::iter::repeat_n(0, extra));
            assert_decode_err(&bytes, "trailing bytes");
        }

        // Short helper payload: one hash missing, with a consistent length.
        let bytes = encode(5, &[(0, 2)], &helpers[..2 * 32]);
        assert_decode_err(&bytes, "helper payload length");
        // No helpers at all.
        assert_decode_err(&encode(5, &[(0, 2)], &[]), "helper payload length");

        // Long helper payload: a surplus hash, which rs_merkle ignores. This
        // used to decode and verify.
        let mut long = helpers.to_vec();
        long.extend_from_slice(&[0xAB; 32]);
        let bytes = encode(5, &[(0, 2)], &long);
        assert!(!accepted(&bytes, &hash, &metadata, &entry));
        assert_decode_err(&bytes, "helper payload length");

        // Ragged helper payloads that are not a whole number of hashes.
        for len in [1, 31, 33, 3 * 32 - 1, 3 * 32 + 1] {
            let ragged = vec![0xAB; len];
            assert_decode_err(&encode(5, &[(0, 2)], &ragged), "helper payload length");
        }

        // The declared length is right but the payload is cut short or padded.
        let bytes = encode_raw(5, &[(0, 2)], 3 * 32, &helpers[..2 * 32]);
        assert_decode_err(&bytes, "too short for proof bytes");
        let bytes = encode_raw(5, &[(0, 2)], 3 * 32, &long);
        assert_decode_err(&bytes, "trailing bytes");
    }

    #[test]
    fn from_bytes_rejects_every_truncation() {
        let (_hash, tree, _metadata, pages) = fixture(5);
        let all: Vec<PageIdx> = pages.iter().map(|(i, _)| *i).collect();
        for request in [&all[..1], &all[1..3], &all[4..], &all[..]] {
            let bytes = tree.proof(request).unwrap().to_bytes();
            MerkleInclusionProof::from_bytes(&bytes).unwrap();
            for len in 0..bytes.len() {
                assert!(
                    MerkleInclusionProof::from_bytes(&bytes[..len]).is_err(),
                    "prefix of {len} bytes out of {} decoded",
                    bytes.len()
                );
            }
        }
    }

    /// Every non-empty subset of every tree of up to 9 leaves: the proof
    /// round-trips canonically, carries exactly the helpers `proof_shape`
    /// predicts, and verifies for the right pages only.
    #[test]
    fn merkle_proof_roundtrip_all_subsets() {
        let tampered = Page::test_filled(0xEE);
        for n in 1..=9u32 {
            let (hash, tree, metadata, pages) = fixture(n);
            for mask in 1u32..(1 << n) {
                let chosen: Vec<&(PageIdx, Page)> = pages
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .map(|(_, p)| p)
                    .collect();
                let request: Vec<PageIdx> = chosen.iter().map(|(i, _)| *i).collect();
                let entries: Vec<(PageIdx, &Page)> = chosen.iter().map(|(i, p)| (*i, p)).collect();

                let proof = tree.proof(&request).unwrap();
                let bytes = proof.to_bytes();
                let decoded = MerkleInclusionProof::from_bytes(&bytes).unwrap();
                assert_eq!(decoded.to_bytes(), bytes, "n={n} mask={mask:b}");
                assert_eq!(
                    proof_shape(n as usize, &decoded.leaf_positions, &request),
                    Ok(decoded.proof_bytes.len() / 32)
                );
                assert!(
                    decoded.verify(&hash, &metadata, &entries),
                    "n={n} mask={mask:b}"
                );

                // Caller order does not matter.
                let reversed: Vec<(PageIdx, &Page)> = entries.iter().rev().copied().collect();
                assert!(decoded.verify(&hash, &metadata, &reversed));

                // Tampering with any single page fails the whole batch.
                for i in 0..entries.len() {
                    let mut bad = entries.clone();
                    bad[i].1 = &tampered;
                    assert!(
                        !decoded.verify(&hash, &metadata, &bad),
                        "n={n} mask={mask:b} tampered entry {i} accepted"
                    );
                }
            }
        }
    }

    /// `proof_shape` must predict exactly the helpers rs_merkle emits, since
    /// decoding rejects every other payload length.
    #[test]
    fn proof_shape_helper_count_matches_rs_merkle() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        for n in 1..=70usize {
            let leaves: Vec<[u8; 32]> = (0..n).map(|i| [i as u8; 32]).collect();
            let tree = MerkleTree::<Blake3Algorithm>::from_leaves(&leaves);
            for round in 0..40 {
                // Vary the density so both sparse and nearly full sets occur.
                let density = 1 + (round % 8) as u64;
                let mut positions: Vec<usize> = (0..n).filter(|_| next() % 8 < density).collect();
                if positions.is_empty() {
                    positions.push(next() as usize % n);
                }
                let pidxs: Vec<PageIdx> = positions
                    .iter()
                    .map(|p| PageIdx::try_new(*p as u32 + 1).unwrap())
                    .collect();
                assert_eq!(
                    proof_shape(n, &positions, &pidxs),
                    Ok(tree.proof(&positions).proof_hashes().len()),
                    "n={n} positions={positions:?}"
                );
            }
        }
    }

    #[test]
    fn verify_matches_caller_entries_exactly_once() {
        let (hash, tree, metadata, pages) = fixture(5);
        let (a, b, c) = (&pages[0], &pages[2], &pages[3]);
        let proof = tree.proof(&[a.0, b.0]).unwrap();

        assert!(proof.verify(&hash, &metadata, &[(a.0, &a.1), (b.0, &b.1)]));
        assert!(proof.verify(&hash, &metadata, &[(b.0, &b.1), (a.0, &a.1)]));

        // Too few, too many.
        assert!(!proof.verify(&hash, &metadata, &[]));
        assert!(!proof.verify(&hash, &metadata, &[(a.0, &a.1)]));
        assert!(!proof.verify(&hash, &metadata, &[(a.0, &a.1), (b.0, &b.1), (c.0, &c.1)]));
        // Right count, one proven page repeated in place of the other.
        assert!(!proof.verify(&hash, &metadata, &[(a.0, &a.1), (a.0, &a.1)]));
        assert!(!proof.verify(&hash, &metadata, &[(b.0, &b.1), (b.0, &b.1)]));
        // Right count, a committed page the proof does not cover.
        assert!(!proof.verify(&hash, &metadata, &[(a.0, &a.1), (c.0, &c.1)]));
        // Right pages, bytes swapped between them.
        assert!(!proof.verify(&hash, &metadata, &[(a.0, &b.1), (b.0, &a.1)]));
    }

    #[test]
    fn proof_rejects_empty_request_and_collapses_repeats() {
        let (hash, tree, metadata, pages) = fixture(3);
        assert!(matches!(
            tree.proof(&[]),
            Err(MerkleProofError::EmptyRequest)
        ));
        assert!(matches!(
            tree.proof(&[pageidx!(1)]),
            Err(MerkleProofError::PageNotFound(_))
        ));

        let (idx, page) = &pages[1];
        let proof = tree.proof(&[*idx, *idx]).unwrap();
        assert_eq!(proof.to_bytes(), tree.proof(&[*idx]).unwrap().to_bytes());
        assert!(proof.verify(&hash, &metadata, &[(*idx, page)]));
        assert!(!proof.verify(&hash, &metadata, &[(*idx, page), (*idx, page)]));

        let empty =
            CommitHashBuilder::new(LogId::random(), lsn!(1), PageCount::ZERO, PageCount::ZERO)
                .try_build_with_tree()
                .unwrap()
                .1;
        assert!(matches!(empty.proof(&[]), Err(MerkleProofError::EmptyTree)));
    }

    #[test]
    fn try_build_checks_declared_counts() {
        let log = LogId::random();
        let page = Page::test_filled(1);

        // Fewer pages written than declared.
        let mut builder =
            CommitHashBuilder::new(log.clone(), lsn!(1), PageCount::new(2), PageCount::new(2));
        builder.write_page(pageidx!(1), &page);
        assert_eq!(
            builder.try_build().unwrap_err(),
            CommitHashBuildErr::CommitPagesMismatch { declared: PageCount::new(2), written: 1 }
        );

        // More pages written than declared.
        let mut builder =
            CommitHashBuilder::new(log.clone(), lsn!(1), PageCount::new(2), PageCount::ZERO);
        builder.write_page(pageidx!(1), &page);
        assert_eq!(
            builder.try_build_with_leaf_hashes().unwrap_err(),
            CommitHashBuildErr::CommitPagesMismatch { declared: PageCount::ZERO, written: 1 }
        );

        // A page beyond the declared volume size.
        let mut builder =
            CommitHashBuilder::new(log.clone(), lsn!(1), PageCount::new(2), PageCount::new(2));
        builder.write_page(pageidx!(1), &page);
        builder.write_page(pageidx!(3), &page);
        assert_eq!(
            builder.try_build_with_tree().err(),
            Some(CommitHashBuildErr::PageOutOfRange {
                pageidx: pageidx!(3),
                vol_pages: PageCount::new(2)
            })
        );

        // Consistent builders give the same hash through every entry point.
        let build = || {
            let mut builder =
                CommitHashBuilder::new(log.clone(), lsn!(1), PageCount::new(2), PageCount::new(2));
            builder.write_page(pageidx!(1), &page);
            builder.write_page(pageidx!(2), &page);
            builder
        };
        let hash = build().build();
        assert_eq!(build().try_build(), Ok(hash.clone()));
        assert_eq!(build().try_build_with_leaf_hashes().unwrap().0, hash);
        assert_eq!(build().try_build_with_tree().unwrap().0, hash);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "CommitHashBuilder finalized with inconsistent pages")]
    fn build_asserts_declared_commit_pages_in_debug() {
        let mut builder = CommitHashBuilder::new(
            LogId::random(),
            lsn!(1),
            PageCount::new(1),
            PageCount::new(2),
        );
        builder.write_page(pageidx!(1), &Page::test_filled(1));
        builder.build();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "CommitHashBuilder finalized with inconsistent pages")]
    fn build_asserts_declared_vol_pages_in_debug() {
        let mut builder = CommitHashBuilder::new(
            LogId::random(),
            lsn!(1),
            PageCount::new(1),
            PageCount::new(1),
        );
        builder.write_page(pageidx!(9), &Page::test_filled(1));
        builder.build_with_tree();
    }
}
