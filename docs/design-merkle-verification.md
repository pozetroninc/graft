# Merkle Verification System

## Overview

Graft checks that a page read from storage matches the commit that references
it. The commit carries the leaf hashes and the `CommitHash` against which
the client checks them. The checks establish three properties:

1. **Per-page verification** -- a page read from a commit with a Merkle
   binding is checked against its BLAKE3 leaf hash, catching corruption or
   substitution at the individual page level. Three kinds of read have no
   hash to check: unpushed local writes, legacy commits read in the default
   mode, and pages that no commit in the snapshot covers (returned empty).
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
  boundary, later commits with a nonempty page set must supply leaf hashes.

- **Page reordering and relabelling** -- each leaf hash includes the
  `PageIdx` in its preimage, so bytes served for one index do not verify at
  an index whose committed content differs.
  Each Merkle node also includes the `PageIdx`, so attaching the stored leaf
  hashes to different page indexes changes the root and fails at fetch.

### Not Defended Against

- **Writer authentication** -- commits are unsigned and the client has no
  independently pinned head. A remote can supply a self-consistent new
  commit and matching pages, including on a log with an established boundary.
  The index-bound nodes do not change this: a remote that rewrites a commit
  and recomputes a fresh, self-consistent `CommitHash` is not detected, unless
  the client already stores a different commit at that log and LSN. Strict
  mode requires verification metadata even on the first fetch, but a fresh
  client with no stored commits and no boundary cannot detect a history that
  was rewritten in full and is self-consistent, in either mode.

- **Server-side access control** -- the system verifies integrity, not
  authorization. It does not prevent unauthorized reads or writes at the
  remote API level.
- **Denial of service and withholding** -- a remote can refuse to serve data
  or serve incomplete data. Most of this causes fetch errors, not silent
  corruption. Withholding the newest commits is different: a missing next
  commit looks like the end of the log, so the fetch succeeds with a stale
  view.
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

The preimage is always 4,100 bytes: the 4-byte big-endian page index followed
by the 4,096-byte page. There is no domain string on the leaf.

On the remote, a `Commit` stores leaf hashes as a `LeafHashIndex` -- a flat,
sorted byte buffer where each entry is 36 bytes (4 bytes big-endian `PageIdx`
+ 32 bytes hash). Binary search provides O(log n) lookup by page index. The
decoder rejects a buffer whose length is not a multiple of 36 or whose
indexes are not strictly increasing from 1.

### Merkle Tree

Leaf hashes are not used as tree leaves directly. Each one is first wrapped
with its page index into an index-bound node:

```
node = BLAKE3("graft.merkle.node.v1" || BE32(pageidx) || leaf_hash)
```

The nodes, in page order, are assembled into a Merkle tree using BLAKE3 as
the hash function (via `rs_merkle` 1.5.0). The leaf hash itself is unchanged,
and the `LeafHashIndex` still stores leaf hashes, not nodes.

The tree shape is the one `rs_merkle` 1.5.0 produces, and an independent
implementation must reproduce it exactly:

- Layer 0 is the list of nodes in ascending page order.
- Each following layer pairs the nodes of the layer below from the left.
  A pair becomes `BLAKE3(left || right)`, a 64-byte input with no prefix.
- When a layer has an odd number of nodes, the last one is promoted to the
  next layer unchanged. It is neither duplicated nor rehashed.
- The root is the single node of the last layer. A commit with one page
  therefore has `merkle_root = node`.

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

For empty commits (no pages), a sentinel root `BLAKE3("EMPTY_MERKLE")`, the
hash of those 12 ASCII bytes, is used instead of an actual tree root.

### Two-Phase Hash Binding

The `CommitHash` is produced by hashing commit metadata together with the
Merkle root:

```
digest      = BLAKE3(metadata || merkle_root)       68-byte input
CommitHash  = 'C' || digest[1..32]                  0x43 replaces digest[0]

metadata    = MAGIC || LogId || CBE64(LSN)
              || BE32(vol_pages) || BE32(commit_pages)        36 bytes
MAGIC       = 68 A4 19 30
LogId       = the 16-byte binary log ID
CBE64(lsn)  = BE64(!lsn)     big-endian bytes of the bitwise complement
vol_pages   = page count of the volume as of this commit
commit_pages= number of pages in this commit (the number of tree leaves)
merkle_root = root over node(pageidx, leaf_hash) in page order
```

`CBE64` is the ones-complement encoding in `crates/graft/src/core/cbe.rs`:
LSN 1 is encoded as `ff ff ff ff ff ff ff fe`. Encoding the LSN as an
ordinary big-endian integer gives a different hash.

The first byte of the digest is replaced with the `CommitHashPrefix`
(`'C'` = `0x43`) to make commit hashes visually distinguishable and
self-describing in their base58 encoding. With that leading byte a
`CommitHash` always encodes to 44 base58 characters. The replacement leaves
248 bits of digest, so a generic collision on the `CommitHash` costs about
2^124 hash evaluations. BLAKE3's stated security target is 128 bits for
collision and (second-)preimage resistance, and no claim here exceeds it.

This two-phase structure (leaf hashes -> index-bound nodes -> Merkle root ->
`CommitHash`) means:

- **Leaf hashes** can verify individual pages on the read path without
  touching other pages or reconstructing the tree.
- **CommitHash** binds each leaf hash to its page index, and the whole set to
  the commit metadata, at fetch time.

The `CommitHashBuilder` panics if pages are not written in strictly
increasing order by `PageIdx`, so an out-of-order tree is never built:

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

The builder also takes `vol_pages` and `commit_pages` up front. The `build*`
methods check with a debug assertion only that exactly `commit_pages` pages
were written and none lies beyond `vol_pages`. The `try_build`,
`try_build_with_leaf_hashes` and `try_build_with_tree` variants return a
`CommitHashBuildErr` instead. The push path derives `commit_pages` from the
pages it writes.

### Merkle Inclusion Proofs

The system supports generating and verifying Merkle inclusion proofs for
arbitrary subsets of pages via `CommitMerkleTree::proof()` and
`MerkleInclusionProof::verify()`. Proofs are serializable to bytes for
transport. Verification recomputes each leaf hash from the provided page
data, wraps it with its page index into a node, reconstructs the Merkle root
from the proof and those nodes, then checks that the `CommitHash` derived
from `metadata` and the reconstructed root matches the expected one.

This is a public API only. No fetch, read or push path generates or
consumes proofs.

Decoding and verification are strict. For a proof of `k` pages in a tree of
`total_leaves` leaves:

- `0 < k <= total_leaves`. An empty request is rejected at generation
  (`EmptyRequest`) and at decoding.
- Leaf positions are strictly increasing and below `total_leaves`. Page
  indexes are strictly increasing.
- The helper payload holds exactly the `h` sibling hashes those positions
  imply, and nothing follows it. Trailing bytes are rejected.
- `verify` also requires `total_leaves` to equal the `commit_pages` in the
  supplied metadata, and exactly one caller entry per proven page.

The wire size is `12 + 8k + 32h` bytes. A single-page proof needs at most
`ceil(log2(total_leaves))` helpers. A proof of every page needs none.

Graft's own checks are linear in `k` for sorted input. `rs_merkle` derives
helper positions with repeated linear scans, so generating or verifying a
proof for a large batch remains quadratic in `k`.

## Verification Points

Verification happens at three distinct points in the data lifecycle. One
policy helper, `required_from`, decides at each of them which commits must
carry a Merkle binding: every LSN of a remote log in strict mode, LSNs at or
above the stored boundary of a remote log otherwise, and on the local log
any commit that claims a binding (it has leaf hashes or is flagged).

### 1. Fetch-Time Verification

A commit object larger than 256 MiB is refused on read and on write
(`CommitTooLarge`). A commit read from the remote must name the requested log
and LSN. It is structurally validated before use (`validate_untrusted`): the
page set is strictly increasing from 1, and the frames are non-empty,
partition the page set, and have sizes that sum without overflow. Decoding
and validation run under `catch_unwind`, and a panic is reported as
`InvalidCommit`.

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

A fetch is accepted or rejected as a whole. A rejected fetch still records
the earliest LSN in it whose binding verified, so a later fetch cannot
accept a commit without one at or above that LSN.

When the client downloads a frame, it takes the page indexes from the
expected page set, not from the segment, and looks up each expected leaf
using the log, LSN and page index. It checks every page and stages the
writes in one batch, so nothing reaches the cache unless the whole range
verifies. A range with fewer pages than expected fails with `PageNotFound`,
and data after the expected pages fails with `InvalidSegment`. Old stores
with inline indexes continue to use those indexes.

### 2. Cache-Hit Verification

A read beyond the snapshot's page count returns an empty page, as does a
read of a page that no commit in the snapshot covers.

On a cache hit for a verified Merkle page, the page-version lookup supplies
both the segment ID and the expected hash. The reader hashes the cached bytes
together with the page index and compares the result with the expected hash.
For an empty page-version row (an old store, a legacy commit or a local
write), the reader loads the corresponding commit header. A header that is
not marked verified is checked under the policy above before its page is
returned: an inline index must match the commit hash, and a remote commit
that the policy requires to have leaf hashes but has none is rejected with
`LogicalErr::MissingLeafHashes`. If the inline index is not empty the page
is checked against it, and a page it does not cover is rejected with
`MissingLeafHash`. With an empty index (local writes, and legacy commits the
policy allows) the page is returned unchecked. This dual-read path requires
no migration at startup.

On a cache miss the reader downloads the frame as described above, then
checks the requested page a second time before returning it.

Through the SQLite VFS, verification failures (`PageIntegrity`,
`MissingLeafHashes`, `MissingLeafHash`, `InvalidMerkleCommit`,
`StoredCommitMismatch`, `InvalidCheckpoint`, `CommitHashMismatch`) are
reported as `SQLITE_IOERR_DATA`, not `SQLITE_INTERNAL`.

### 3. Hydration and audit

Hydration walks the commit headers to determine which pages are visible.
It verifies cached bytes for those pages and downloads missing frames, checking
all downloaded pages before caching them. A verified header lets hydration reuse
the binding established at fetch or push. For headers not marked verified,
hydration checks the commit under the same policy as reads, so strict readers
enforce their policy when opening a permissively populated store.

`graft_audit` verifies only when no visible page is missing from the cache.
It then reconstructs every commit in the snapshot and checks it under the
same policy: a commit with leaf hashes must match its root and metadata, and
a page-bearing commit without a leaf index fails if the policy requires one
(it is no longer skipped). For commits with leaf hashes it checks every
visible cached page. Overwritten and truncated page bytes can be absent from
the cache.

### Forks

Forking a snapshot copies its commits into a new local log with new LSNs.
Each source commit is first checked under its own identity and the policy of
its source log, so a strict runtime does not fork legacy history that it
would refuse to read. `Commit::rebind` then requires a valid binding from
any commit that claims one (leaf hashes present, or flagged as requiring
them) and gives it a new `CommitHash` for its identity in the fork, because
the hash covers the log ID and LSN. A page-count-only Merkle commit is
rebound to the empty-tree hash of the new identity and flagged, so audit can
recheck it. A commit without a binding only changes its log and LSN.
Checkpoint references use source LSNs and are dropped; only the commit's own
checkpoint status carries over. Leaf hashes do not depend on the log or LSN
and are copied as they are, so no page is rehashed at fork time. Hydration
and audit then treat the fork as a local log, where every claimed binding is
checked.

Pushing a fork reads each source page, verifies it against the leaf hash the
fork carried over, and only then hashes it again for the remote commit.
Changed cache bytes therefore fail the push instead of receiving a fresh
commitment.

## Trust Boundary

### Trust-on-First-Use (TOFU)

The client records the earliest observed LSN with a nonempty leaf index or
`leaf_hashes_required = true`. The boundary is keyed by remote log, shared by
all volumes using that log, and written in the same local transaction as the
commits accepted by a fetch or successful push. A rejected fetch records the
earliest verified boundary it observed on its own.

Push and pull are serialised per volume. When a push is interrupted, recovery
fetches the log and accepts the commit at the pending LSN only if it has the
pending hash and a valid Merkle binding. A commit that carries the hash
without a binding is treated as divergence.

### Enforcement in FetchLog

The boundary applies to the commit that establishes it. At or above that LSN,
a commit with a nonempty page set needs a leaf index matching its pages and
hash. A commit that changes only the volume page count has no pages and must
match the zero-page `CommitHash` computed with the empty-tree sentinel.
Earlier writers emitted an empty segment for such a commit, and those
records are accepted under the same rule.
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
they fail at audit, at fork, or when a checkpoint is fetched again, so local
stores written by those builds should be discarded. Legacy commits with the
flat hash and an empty leaf index are unaffected. The zero-page hash is the
same as in those earlier Merkle builds, because it uses the empty-tree
sentinel and has no nodes. It is not the hash a pre-Merkle writer gave an
empty commit.

## Performance

### Compute Overhead

- **BLAKE3 hashing** -- each 4 KiB page is hashed once during push and once
  on each verified cached read. A cache miss hashes the requested page twice,
  on receipt and again before return, and pushing a fork hashes each source
  page twice, to verify it and to commit it. BLAKE3 is designed for speed,
  and the per-page cost is expected to be on the order of a microsecond. It
  has not been measured in isolation.
- **Merkle tree construction** -- built once per commit during push. Cost is
  O(n) in the number of pages, dominated by leaf hashing. Wrapping each leaf
  in an index-bound node adds one BLAKE3 hash of a 56-byte input (20-byte
  domain string, 4-byte page index, 32-byte leaf hash) per page, at push and
  again when fetch rebuilds the root.
- **Hydration** -- reads commit headers and checks visible cached pages and
  downloaded frames. Full commit reconstruction is reserved for audit, fork
  and callers that request the complete commit.
- **Fetch** -- buffers every commit of the unseen log suffix in memory
  before validating and storing them in one batch.

### Storage Overhead

- **`LeafHashIndex`** -- 36 bytes of payload per changed page (4 bytes
  `PageIdx` + 32 bytes hash), stored in the `Commit` Bilrost message, which
  adds its own field framing. One commit that touches all 262,144 pages of a
  1 GiB volume carries ~9 MiB of leaf index. A commit object is capped at
  256 MiB, about 7 million changed pages.
- **Local page versions** -- for a verified commit the local store keeps the
  hash and segment ID in each page-version row instead of an inline index.
- **`CommitHash`** -- 32 bytes per commit, negligible.
- **Merkle tree** -- not persisted. `CommitMerkleTree` is built from page
  bytes by `CommitHashBuilder::build_with_tree`. There is no constructor
  from a stored `LeafHashIndex`.

### Read-Path Cost

On the read hot path (`read_page`), a cache hit on a verified Merkle page
requires:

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
The figures are whole warm reads. They do not isolate the cost of
verification.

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
    /// if true, all commits must include leaf hashes — the TOFU grace
    /// period is eliminated
    #[serde(default)]
    pub require_leaf_hashes: bool,
}
```

When `true`:

- The `leaf_hash_min_lsn` passed to `FetchLog` is forced to `LSN::FIRST`,
  requiring Merkle verification even for the first commit on a log.
- Fetch, reads of rows not yet marked verified, hydration, audit and fork
  require a Merkle binding on every commit of a remote log. Unpushed local
  writes remain readable.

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
environments where this gap is unacceptable. Strict mode closes the
stripping gap only. A fresh client with no boundary and no stored commits
still cannot detect a self-consistent rewritten history.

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

### Other Known Limitations

- **Fetch memory** -- a fetch buffers the whole unseen suffix of the log
  before storing any of it. Each commit is at most 256 MiB, but the number
  of commits is not bounded.
- **Malformed page sets** -- the page set library can panic on a malformed
  encoding. Containment relies on `catch_unwind`, which works only when
  panics unwind. A build with `panic = "abort"` would terminate instead.
- **Filesystem remote** -- the filesystem backend writes a commit object in
  place, so a reader can observe a partially written commit.
- **Push across a soft truncate** -- a push combines the unpushed local
  commits and keeps only pages within the final page count. Pages beyond it,
  hidden by a soft truncate, are dropped from the pushed commit. Growing the
  volume afterwards does not expose them again, as it would have before the
  push.
- **Pending push durability** -- the pending-commit record is not fsynced
  before the commit is written to the remote. A crash in between can lose
  the record while the remote commit exists.
- **Proof cost** -- `rs_merkle` proof generation and reconstruction are
  quadratic in the number of proven pages.
