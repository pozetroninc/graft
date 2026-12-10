# Merkle Verification System

## Overview

Graft checks that a page read from storage matches the commit that references
it. The commit carries the leaf hashes and the `CommitHash` against which
the client checks them. The checks establish three properties:

1. **Per-page verification** -- each page read is checked against its BLAKE3
   leaf hash, catching corruption or substitution at the individual page level.
2. **Commit binding** -- all leaf hashes roll up into a Merkle root that is
   bound to commit metadata (LogId, LSN, page counts), producing a single
   `CommitHash`. The client checks that binding when it fetches the commit.
3. **Client history** -- a fetch preserves previously stored commits and
   records when this log began requiring Merkle verification.

## Threat Model

### Defended Against

- **Storage corruption** -- bit rot, disk errors, or bugs in the storage
  backend are caught by leaf hash mismatches on read.
- **Mismatched data** -- changing page bytes or their index relative to a
  stored Merkle commit causes verification to fail.
- **History replacement and integrity stripping** -- a fetch must match any
  commit already stored at the same log and LSN. Once the client records a
  boundary, later commits with a segment must supply leaf hashes.

- **Page reordering** -- each leaf hash includes the `PageIdx` in its
  preimage, so swapping two pages produces different hashes.

### Not Defended Against

- **Writer authentication** -- commits are unsigned and the client has no
  independently pinned head. A remote can supply a self-consistent new
  commit and matching pages, including on a log with an established boundary.
  Strict mode requires verification metadata even on the first fetch.

- **Server-side access control** -- the system verifies integrity, not
  authorization. It does not prevent unauthorized reads or writes at the
  remote API level.
- **Denial of service** -- a remote can refuse to serve data or serve
  incomplete data. This causes fetch errors, not silent corruption.
- **Side channels** -- page sizes, access patterns, and timing are not
  protected.

## Architecture

### Leaf Hashes

Every page is hashed with BLAKE3 to produce a 32-byte leaf hash. The hash
input includes the page index to bind position:

```rust
pub fn compute_leaf_hash(pageidx: PageIdx, page: &Page) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&pageidx.to_u32().to_be_bytes());
    hasher.update(page.as_ref());
    *hasher.finalize().as_bytes()
}
```

Leaf hashes are stored in the `Commit` struct as a `LeafHashIndex` -- a flat,
sorted byte buffer where each entry is 36 bytes (4 bytes `PageIdx` + 32 bytes
hash). Binary search provides O(log n) lookup by page index.

### Merkle Tree

Leaf hashes are assembled into a Merkle tree using BLAKE3 as the hash
function (via `rs-merkle`). The tree structure enables two things:

1. Computing a single `CommitHash` that covers all pages.
2. Generating inclusion proofs for subsets of pages (used for future
   partial-verification use cases).

For empty commits (no pages), a sentinel root `BLAKE3("EMPTY_MERKLE")` is
used instead of an actual tree root.

### Two-Phase Hash Binding

The `CommitHash` is produced by hashing commit metadata together with the
Merkle root:

```
CommitHash = BLAKE3(metadata || merkle_root)

metadata = MAGIC || LogId || LSN || vol_pages || commit_pages
```

The first byte of the resulting hash is replaced with the `CommitHashPrefix`
(`'C'` = `0x43`) to make commit hashes visually distinguishable and
self-describing in their base58 encoding.

This two-phase structure (leaf hashes -> Merkle root -> `CommitHash`) means:

- **Leaf hashes** can verify individual pages on the read path without
  touching other pages or reconstructing the tree.
- **CommitHash** binds the indexed leaves and commit metadata at fetch time.

The `CommitHashBuilder` enforces that pages are written in sorted order by
`PageIdx`, ensuring deterministic tree construction:

```rust
pub fn write_page(&mut self, pageidx: PageIdx, page: &Page) {
    if let Some(last_pageidx) = self.last_pageidx.replace(pageidx) {
        assert!(pageidx > last_pageidx,
            "Pages must be written in order by pageidx.");
    }
    self.leaves.push(compute_leaf_hash(pageidx, page));
    self.leaf_page_indices.push(pageidx);
}
```

### Merkle Inclusion Proofs

The system supports generating and verifying Merkle inclusion proofs for
arbitrary subsets of pages via `CommitMerkleTree::proof()` and
`MerkleInclusionProof::verify()`. Proofs are serializable to bytes for
transport. Verification reconstructs the Merkle root from the proof and the
provided page data, then checks that `BLAKE3(metadata || reconstructed_root)`
matches the expected `CommitHash`.

## Verification Points

Verification happens at three distinct points in the data lifecycle:

### 1. Fetch-Time Verification

When a segment frame is fetched from the remote (`FetchSegment` action),
each page is verified against its leaf hash before being written to local
storage:

```rust
// In FetchSegment::run()
for (pageidx, page) in pageidxs.zip(pages) {
    if !self.leaf_hashes.is_empty() {
        let expected = self.leaf_hashes.get(pageidx).ok_or_else(|| {
            LogicalErr::MissingLeafHash { sid, pageidx }
        })?;
        let actual = compute_leaf_hash(pageidx, &page);
        if actual != expected {
            return Err(LogicalErr::PageIntegrity {
                sid, pageidx, expected, actual,
            }.into());
        }
    }
    batch.write_page(sid, pageidx, page);
}
```

This is the primary defense against remote tampering. Pages that fail
verification are never written to local storage.

### 2. Cache-Hit Verification

When a page is read from local storage (cache hit in `Runtime::read_page`),
it is verified against its leaf hash:

```rust
// In Runtime::read_page()
if !commit.leaf_hashes.is_empty() {
    let expected = commit.leaf_hashes.get(pageidx).ok_or_else(|| {
        LogicalErr::MissingLeafHash { sid, pageidx }
    })?;
    let actual = compute_leaf_hash(pageidx, &page);
    if actual != expected {
        return Err(LogicalErr::PageIntegrity {
            sid, pageidx, expected, actual,
        }.into());
    }
}
```

This catches local storage corruption (bit rot, disk errors) and provides
defense-in-depth in case a page was somehow written to storage without
fetch-time verification.

If `require_leaf_hashes` is enabled and the commit has no leaf hashes, the
read is rejected with `LogicalErr::MissingLeafHashes`.

### 3. Post-Hydrate Verification

After hydration the runtime verifies each nonempty leaf index against the
commit hash and checks the cached pages visible in the snapshot against their
leaves. Overwritten and truncated pages can be absent from the cache.

## Trust Boundary

### Trust-on-First-Use (TOFU)

The client records the earliest observed LSN with a nonempty leaf index or
`leaf_hashes_required = true`. The boundary is keyed by remote log, shared by
all volumes using that log, and written in the same local transaction as the
commits accepted by a fetch or successful push.

### Enforcement in FetchLog

The boundary applies to the commit that establishes it. At or above that LSN,
a commit with a segment needs a leaf index matching its pages and hash. A
commit that changes only the volume page count omits the segment and must
match the zero-page `CommitHash` computed with the empty-tree sentinel.
Strict mode applies these rules to every fetched LSN.

The in-band flag signals the writer's intent. It is outside the `CommitHash`
preimage, so removing it leaves the hash unchanged. Once the client has
observed the flag or leaf hashes, its local boundary survives later omissions.
A checkpoint re-fetch must match the entire previously stored commit.

## Backward Compatibility

By default, legacy commits below the boundary can be read without leaf hashes.
Existing local stores retain their commits. When the client first records
integrity state for a log, it considers both older volume boundaries and
already stored commits. New pushes set the in-band flag, including for
page-count-only commits.

Mixed-version writers on one log are unsupported. If a pre-Merkle writer
pushes a commit with pages after the log has a boundary, a Merkle-aware client
that has observed the boundary refuses that commit.

## Performance

### Compute Overhead

- **BLAKE3 hashing** -- each page (4 KiB by default) is hashed once during
  push and once on each read. BLAKE3 is designed for speed: on modern x86
  hardware it processes data at memory bandwidth (~5-7 GB/s single-threaded).
  The per-page overhead is on the order of microseconds.
- **Merkle tree construction** -- built once per commit during push. Cost is
  O(n) in the number of pages, dominated by leaf hashing.
- **Post-hydrate verification** -- checks the visible cached pages and their commit indexes. This is a one-time cost after hydration, not on the hot path.

### Storage Overhead

- **`LeafHashIndex`** -- 36 bytes per page (4 bytes `PageIdx` + 32 bytes
  hash), stored in the `Commit` protobuf message. For a 1 GiB volume with
  4 KiB pages (262,144 pages), this adds ~9 MiB to the commit metadata.
- **`CommitHash`** -- 32 bytes per commit, negligible.
- **Merkle tree** -- not persisted. Rebuilt on demand from leaf hashes when
  needed for proof generation.

### Read-Path Cost

On the read hot path (`read_page`), verification requires:

1. One binary search in the `LeafHashIndex` (O(log n) comparisons on 36-byte
   entries).
2. One BLAKE3 hash of `4 + PAGE_SIZE` bytes.
3. One 32-byte comparison.

This is lightweight relative to the cost of a page cache miss (which
involves a remote fetch, decompression, and I/O).

## Configuration

### `require_leaf_hashes`

A boolean flag set in `GraftConfig`:

```rust
pub struct GraftConfig {
    // ...
    /// Require Merkle verification from the first remote LSN.
    #[serde(default)]
    pub require_leaf_hashes: bool,
}
```

When `true`:

- The `leaf_hash_min_lsn` passed to `FetchLog` is forced to `LSN::FIRST`,
  requiring Merkle verification even for the first commit on a log.
- Reads and hydration require leaf hashes on remote commits with segments.
  Unpushed local writes remain readable.

When `false` (default):

- The TOFU mechanism is used. Legacy commits without leaf hashes are accepted
  until the boundary is established.

This flag is appropriate for:

- **New deployments** where no legacy commits exist.
- **High-security environments** where the TOFU gap is unacceptable.

## Limitations

### Lazy Loading and CommitHash Verification

Fetch verifies the index and its binding to the supplied commit hash before
individual pages are available. A lazy read checks the requested page.
Hydration extends this check to all pages visible in the snapshot.

### TOFU Gap for Fresh Clients

A client connecting to a log for the first time has no prior state. If the
remote is compromised at that exact moment, it could serve commits without
leaf hashes (and without the `leaf_hashes_required` flag), and the client
would accept them. Subsequent pushes from the client will establish the
boundary, protecting future fetches, but the initial pull is vulnerable.

Mitigation: enable `require_leaf_hashes` in the client config for
environments where this gap is unacceptable.

### LeafHashIndex Size

The `LeafHashIndex` scales linearly with the number of pages in a commit.
For very large commits (hundreds of thousands of pages), the index adds
meaningful overhead to commit metadata size. This is a deliberate trade-off:
the per-page granularity enables verification on lazy reads without
requiring the full Merkle tree.

### No Cross-Commit Verification

Each `CommitHash` covers a single commit's pages. There is no chained hash
linking commits together (e.g., each commit hashing the previous commit's
hash). Commit ordering and log integrity are handled by the remote's LSN
sequencing, not by the Merkle system.

Signed commits and independently pinned log heads are future work.
