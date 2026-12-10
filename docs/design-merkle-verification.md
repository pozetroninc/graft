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

- **Page reordering and relabelling** -- each leaf hash includes the
  `PageIdx` in its preimage, so swapping two pages produces different hashes.
  Each Merkle node also includes the `PageIdx`, so attaching the stored leaf
  hashes to different page indexes changes the root and fails at fetch.

### Not Defended Against

- **Writer authentication** -- commits are unsigned and the client has no
  independently pinned head. A remote can supply a self-consistent new
  commit and matching pages, including on a log with an established boundary.
  The index-bound nodes do not change this: a remote that rewrites a commit
  and recomputes a fresh, self-consistent `CommitHash` is not detected, unless
  the client already stores a different commit at that log and LSN. Strict
  mode requires verification metadata even on the first fetch.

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

On the remote, a `Commit` stores leaf hashes as a `LeafHashIndex` -- a flat,
sorted byte buffer where each entry is 36 bytes (4 bytes `PageIdx` + 32 bytes
hash). Binary search provides O(log n) lookup by page index.

### Merkle Tree

Leaf hashes are not used as tree leaves directly. Each one is first wrapped
with its page index into an index-bound node:

```
node = BLAKE3("graft.merkle.node.v1" || BE32(pageidx) || leaf_hash)
```

The nodes, in page order, are assembled into a Merkle tree using BLAKE3 as
the hash function (via `rs-merkle`). The leaf hash itself is unchanged, and
the `LeafHashIndex` still stores leaf hashes, not nodes.

The page index is already inside the leaf hash, but that binding can only be
checked against page bytes, which a fetch does not have. Binding it again at
the node level means the commit alone fixes which page index each stored leaf
hash belongs to, so fetch can check it before any page data is available.
Without it, a rewritten commit could move a leaf hash to a page index that no
reader ever compares with page bytes and keep the same `CommitHash`.

The tree structure enables two things:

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

metadata    = MAGIC || LogId || LSN || vol_pages || commit_pages
merkle_root = root over node(pageidx, leaf_hash) in page order
```

The first byte of the resulting hash is replaced with the `CommitHashPrefix`
(`'C'` = `0x43`) to make commit hashes visually distinguishable and
self-describing in their base58 encoding.

This two-phase structure (leaf hashes -> index-bound nodes -> Merkle root ->
`CommitHash`) means:

- **Leaf hashes** can verify individual pages on the read path without
  touching other pages or reconstructing the tree.
- **CommitHash** binds each leaf hash to its page index, and the whole set to
  the commit metadata, at fetch time.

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
transport. Verification recomputes each leaf hash from the provided page
data, wraps it with its page index into a node, reconstructs the Merkle root
from the proof and those nodes, then checks that `BLAKE3(metadata || reconstructed_root)`
matches the expected `CommitHash`.

## Verification Points

Verification happens at three distinct points in the data lifecycle:

### 1. Fetch-Time Verification

When a client fetches commit metadata, it validates the leaf indexes, page
sets and commit bindings before storing the batch. The page indexes in the
segment's page set must equal the keys of the leaf index. The client wraps
each stored leaf hash with its page index, rebuilds the root, and compares
the resulting `CommitHash` with the one in the commit; a leaf index whose
hashes were moved to other page indexes fails here with a commit-hash
mismatch. A commit whose leaf-indexed page set contains an index above its
own page count is also rejected. For a verified Merkle
commit, Fjall stores a marked commit header and writes the segment ID and
32-byte hash into each corresponding `page_versions` row in the same batch.
A page-count-only commit needs just the header. The remote encoding is the
same for all clients.

When the client downloads a frame, it looks up each expected leaf using the
log, LSN and page index. It checks every page before publishing the frame to
the cache. Old stores with inline indexes continue to use those indexes.

### 2. Cache-Hit Verification

On a cache hit for a verified Merkle page, the page-version lookup supplies
both the segment ID and the expected hash. The reader hashes the cached bytes
together with the page index and compares the result with the expected hash.
For an old, empty page-version row, the reader loads the corresponding commit
and checks its inline index. This dual-read path requires no migration at
startup.

If `require_leaf_hashes` is enabled and the commit has no leaf hashes, the
read is rejected with `LogicalErr::MissingLeafHashes`.

### 3. Hydration and audit

Hydration walks the commit headers to determine which pages are visible.
It verifies cached bytes for those pages and downloads missing frames, checking
all downloaded pages before caching them. A verified header lets hydration reuse
the binding established at fetch or push. For old inline Merkle indexes,
hydration still checks the binding. Strict readers also enforce their policy
when opening a permissively populated store.

A full `graft_audit` reconstructs each indexed commit, verifies its root and
metadata, and checks its visible cached pages. Overwritten and truncated page
bytes can be absent from the cache.

### Forks

Forking a snapshot copies its commits into a new local log with new LSNs. The
`CommitHash` covers the log ID and LSN, so each Merkle commit is checked under
its original identity and then given a new `CommitHash` for its identity in
the fork. Leaf hashes do not depend on the log or LSN and are copied as they
are, so no page is rehashed. Hydration and audit then treat the fork like any
other log.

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

Binding the page index into each Merkle node changed the Merkle `CommitHash`
in place, without a new prefix or version field. The Merkle format had not
been merged or released, so there is no compatibility path: Merkle commits
written by earlier builds of this branch fail at fetch with a commit-hash
mismatch. Copies already held in a local store are not re-checked on read;
they fail at audit or when a checkpoint is fetched again, so local stores
written by those builds should be discarded. Legacy commits with the flat hash and an empty leaf index are
unaffected, as is the zero-page hash computed with the empty-tree sentinel.

## Performance

### Compute Overhead

- **BLAKE3 hashing** -- each page (4 KiB by default) is hashed once during
  push and once on each read. BLAKE3 is designed for speed: on modern x86
  hardware it processes data at memory bandwidth (~5-7 GB/s single-threaded).
  The per-page overhead is on the order of microseconds.
- **Merkle tree construction** -- built once per commit during push. Cost is
  O(n) in the number of pages, dominated by leaf hashing. Wrapping each leaf
  in an index-bound node adds one BLAKE3 hash of a 56-byte input (20-byte
  domain string, 4-byte page index, 32-byte leaf hash) per page, at push and
  again when fetch rebuilds the root.
- **Hydration** -- reads commit headers and checks visible cached pages and downloaded frames. Full commit reconstruction is reserved for audit and callers that request the complete commit.

### Storage Overhead

- **`LeafHashIndex`** -- 36 bytes per page (4 bytes `PageIdx` + 32 bytes
  hash), stored in the `Commit` protobuf message. For a 1 GiB volume with
  4 KiB pages (262,144 pages), this adds ~9 MiB to the commit metadata.
- **`CommitHash`** -- 32 bytes per commit, negligible.
- **Merkle tree** -- not persisted. Rebuilt on demand from leaf hashes when
  needed for proof generation.

### Read-Path Cost

On the read hot path (`read_page`), verification requires:

1. One indexed seek for the page version visible to the snapshot.
2. One lookup for the cached page bytes.
3. One BLAKE3 hash of the page index and page bytes, then a 32-byte comparison.

These operations use fixed-size page-version values for newly stored Merkle
commits. Full-commit callers, including audit and checkpoint equality checks,
reassemble the ordered leaf index from the page versions. Each indexed row
carries a segment ID in addition to the hash.

The ignored `cached_read_timing` integration test pushes one commit of each
size, warms a single middle page, and times five batches of 2,000 reads through
the volume reader. The table gives the median in microseconds per read. Both
release binaries ran consecutively on CPU 4 on the same development machine.

| Pages in commit | Before | After |
| ---: | ---: | ---: |
| 10 | 4.94 | 4.88 |
| 2,000 | 10.40 | 4.66 |
| 40,000 | 77.92 | 5.89 |

Unpinned baseline runs varied considerably under load. To repeat the timing
on Linux with the same affinity, run
`taskset -c 4 cargo test --release -p graft --features testutil --test page_integrity cached_read_timing -- --ignored --nocapture`.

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

Fetch verifies the index and its binding to the supplied commit hash,
including which page index each leaf hash belongs to, before individual pages
are available. It cannot check that the leaf hashes match page bytes. A lazy
read checks the requested page. Hydration extends this check to all pages
visible in the snapshot.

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
