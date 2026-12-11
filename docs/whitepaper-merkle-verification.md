# Verifiable Page Integrity for Lazy-Replicated SQLite Databases

**Neil Davenport**

*Orbitinghail*

---

## Abstract

Lazy partial replication enables edge applications to synchronize only the
database pages they access, dramatically reducing bandwidth and startup latency.
However, this replication model introduces an integrity gap: when individual
pages are fetched on demand from untrusted remote storage, clients need a way to check
each page against its commit before the rest of the database is available.
We present a three-layer Merkle verification system for Graft, an open-source
transactional storage engine for SQLite databases. Our construction provides
per-page integrity verification on the read path using BLAKE3 leaf hashes,
full-commit binding via a Merkle tree whose root is incorporated into the
CommitHash, and a trust-on-first-use boundary with anti-stripping defenses that
enforce the verification policy once observed. The system adds 36 bytes of
leaf-index payload per changed page to the commit metadata, introduces no
additional network round-trips, and costs one BLAKE3 hash of a 4,100-byte
input per verified page read. We analyze the security properties of each
layer and argue, under stated assumptions about BLAKE3, that the
construction detects storage corruption and page data inconsistent with its
commit. Commits are unsigned and log heads are unpinned. A remote can supply
a self-consistent new commit and pages without establishing who wrote them.

---

## 1. Introduction

### 1.1 Motivation

Edge and mobile applications increasingly require local database replicas to
provide offline-first experiences and low-latency reads. Traditional replication
strategies---full replication, log shipping, or statement-based
replication---require clients to receive and process the entire dataset or a
complete change stream before the replica is usable. This is impractical for
resource-constrained environments where bandwidth is expensive and storage is
limited.

Graft [1] addresses this problem through *lazy partial replication*: a
client-side storage engine for SQLite that replicates only the database pages
actually accessed by the application. Metadata (commit records, page indices,
segment maps) is replicated eagerly, but page data is fetched on demand from
remote object storage. This design lets a read replica start before the page
data arrives---a client can begin querying a database after downloading only
its commit metadata, with pages fetched as SQL queries touch them, in
compressed frames of up to 64 pages. The metadata is not constant in size.
With the leaf hashes described here it grows by 36 bytes per changed page,
about 9 MiB for each GiB of pages carried by the fetched commits.

### 1.2 The Integrity Gap

Lazy partial replication introduces a fundamental integrity challenge that does
not arise in full-replication systems. In a traditional replicated database,
the client receives a complete, self-consistent snapshot and can verify its
integrity using a single checksum over the entire dataset. In a lazy system,
the client may hold only a sparse subset of pages at any given time, and each
page may have been fetched independently over a different network path or at a
different point in time.

This creates multiple attack surfaces:

1. **Storage-level corruption.** Silent bit-rot in object storage or on local
   disk can corrupt individual pages without any higher-level detection.

2. **Transport-level tampering.** A compromised CDN, proxy, or gateway can
   substitute page data in transit.

3. **Application-level forgery.** A compromised remote storage service can
   serve internally consistent but forged data---pages that are individually
   well-formed but do not correspond to any legitimate committed state.

4. **Integrity stripping.** An attacker who controls the commit metadata
   channel can strip verification data from commits, forcing clients to accept
   unverified pages.

Traditional approaches to database integrity---full-file checksums, write-ahead
log checksums, or page-level CRCs embedded in the storage format---are
insufficient. Full-file checksums require all data to be present. SQLite's
WAL checksums are cumulative over the WAL header and frame contents, so they
detect a torn or damaged log, but they are unkeyed and cover only the local
WAL. Page-level CRCs detect accidental corruption but not intentional
tampering, as an attacker who can modify page data can also recompute the
CRC.

### 1.3 Contributions

We present a Merkle-based verification system that checks individual pages
and preserves the commit history a client has already observed. Our contributions are:

- A **per-page leaf hash scheme** using BLAKE3 [2] with domain-separated
  inputs, enabling constant-time verification of individual pages on the read
  path without requiring any other pages to be present.

- A **Merkle tree construction** that binds each page hash to its page index
  and all of them into a single CommitHash, enabling verification of the leaf
  index, including which page each leaf hash belongs to, at fetch time
  and supporting Merkle inclusion proofs for arbitrary page subsets.

- A **trust-on-first-use (TOFU) boundary** shared by all local volumes
  using a log, with an in-band signal and a strict configuration option.

- An analysis of the security properties and performance characteristics of
  the construction in the context of a production storage engine.

### 1.4 Organization

Section 2 formalizes the problem. Section 3 surveys related work. Section 4
presents the construction in detail. Section 5 analyzes the security
properties. Section 6 evaluates performance. Section 7 discusses limitations
and future work. Section 8 concludes.

---

## 2. Problem Statement

### 2.1 System Model

We consider a storage system with the following components:

- **Volume.** A logical database identified by a `VolumeId`. Each volume is
  backed by a *local log* and a *remote log*.

- **Log.** An append-only sequence of commits, identified by a `LogId`. Each
  commit is assigned a monotonically increasing *Log Sequence Number* (LSN).

- **Commit.** A record at a specific LSN containing:
  - The `LogId` and `LSN` identifying this commit.
  - A `PageCount` representing the total number of pages in the volume at this
    point.
  - An optional `CommitHash` binding the commit to its page data.
  - A `SegmentIdx` mapping `PageIdx` values to their locations in remote
    object storage.
  - A `LeafHashIndex` containing per-page integrity hashes.
  - A `leaf_hashes_required` flag for in-band anti-stripping.

- **Segment.** A blob in object storage containing one or more compressed page
  frames. Segments are immutable once written.

- **Page.** A fixed-size (4096-byte) unit of data, the fundamental unit of
  both storage and replication.

### 2.2 Threat Model

We consider an adversary `A` who may control one or more of the following:

- **T1 (Storage corruption).** `A` can modify individual bytes in stored
  segments or local page cache, modeling disk faults, firmware bugs, or
  bit-rot.

- **T2 (Transport tampering).** `A` can intercept and modify page data in
  transit between object storage and the client, modeling a compromised CDN,
  proxy, or man-in-the-middle.

- **T3 (Remote compromise).** `A` controls the remote storage service and can
  serve arbitrary commit metadata and page data, subject to consistency
  constraints imposed by any external anchors (e.g., a previously observed
  CommitHash).

- **T4 (Integrity stripping).** `A` can modify commit metadata to remove
  verification data (leaf hashes, CommitHash), attempting to force the client
  into an unverified mode.

We assume the client runtime is trusted and that BLAKE3 provides collision
resistance and second-preimage resistance at its stated security target of
128 bits [2]. Where we give probabilities, we additionally model BLAKE3 as a
random function with a 256-bit output. Those figures are idealized estimates
for generic attacks, not reductions, and we give no query-budget analysis
for the construction as a whole.

### 2.3 Security Goals

Given the threat model above, we require the following properties:

**Property 1 (Page integrity).** For any page `p` at index `i` in a commit
with a fixed leaf index, the client detects with overwhelming probability if
the page data differs from the page represented by that index.

More precisely: given a commit `C` with `LeafHashIndex` `L`, for any page
index `i` such that `L[i]` exists, accepting a page `p' != p`, where `p` is
the authentic page, requires `H(i || p') = L[i]`, a second preimage of a
fixed target under BLAKE3 (`H`). In the random-function model a single
candidate `p'` succeeds with probability `2^{-256}`, and `q` candidates with
probability at most `q * 2^{-256}`. We claim no more than BLAKE3's 128-bit
target.

**Property 2 (Commit binding).** The `CommitHash` uniquely identifies the
complete set of pages in a commit. Any modification to any page, the page
index a leaf hash is attached to, the page count, the log identity, or the
LSN produces a different `CommitHash` with overwhelming probability.

More precisely, three different claims apply to the 248 variable bits of a
`CommitHash` (the prefix byte is fixed). In the random-function model, one
fixed pair of distinct inputs `(LogId, LSN, PageCount, Pages)` and
`(LogId', LSN', PageCount', Pages')` collides with probability `2^{-248}`.
A party free to choose both inputs can find some colliding pair with about
`2^{124}` hash evaluations (the birthday bound). A party that must match one
fixed `CommitHash` needs a second preimage, where `q` attempts succeed with
probability at most `q * 2^{-248}`. In every case we claim no more than
BLAKE3's 128-bit target, so the `CommitHash` offers about 124 bits of
generic collision resistance.

**Property 3 (Anti-stripping).** Once a client has observed leaf hashes on a
log, fetched commits with a nonempty page set at or above that LSN require
leaf hashes.
A page-count-only commit must match the zero-page Merkle hash.

**Property 4 (Domain separation).** Leaf hashes for different page indices
are computed over distinct inputs, preventing an attacker from serving one
page's data at an index whose committed content differs without detection.

**Property 5 (Backward compatibility).** In the default configuration,
clients accept legacy commits below the observed boundary.

---

## 3. Related Work

### 3.1 Merkle Trees

Merkle trees [3] are the foundational authenticated data structure. A binary
tree of hash values allows `O(log n)` verification that a leaf is a member of
a committed set, given the root hash. Our construction uses Merkle trees in the
standard binary form, with BLAKE3 as the internal hash function.

### 3.2 Authenticated Data Structures

Authenticated data structures (ADS) generalize Merkle trees to support
efficient verification of queries over structured data [4]. Examples include
authenticated skip lists [5], authenticated red-black trees, and various
B-tree-based constructions. Our system is simpler than a general ADS because
the page set within a single commit is static (commits are immutable once
created), eliminating the need for authenticated update operations.

### 3.3 Certificate Transparency

Certificate Transparency (CT) [6] uses Merkle trees to provide a publicly
auditable log of TLS certificates. CT's append-only log structure and
consistency proofs between log states are conceptually similar to our
commit log model. However, CT operates at the level of entire certificates
and focuses on public verifiability, whereas our system operates at the
page level and focuses on client-side verification against a known root.

### 3.4 SUNDR and Fork Consistency

SUNDR [7] addresses the problem of detecting server misbehavior in a
network file system. SUNDR achieves fork consistency: if a malicious server
presents inconsistent views to different clients, it must keep those clients
forked from then on. The clients detect the failure only if they later see
each other's file modifications or otherwise compare their views; forked
clients that never communicate do not detect it. While Graft's remote log
model faces similar challenges, our current construction focuses on
single-client verification against known commit hashes rather than
multi-client consistency detection.

### 3.5 CONIKS and Key Transparency

CONIKS [8] and the broader key transparency effort [9] use Merkle prefix trees
to provide verifiable key directories. These systems use external trust anchors
to establish the provenance of the data they verify. However, key
transparency systems must handle a dynamic, multi-writer setting with privacy
constraints, whereas our system operates on a simpler model of immutable
commits from a single writer per log.

### 3.6 BLAKE3

BLAKE3 [2] is a tree-structured cryptographic hash function with a 256-bit
default output. Its specification targets 128-bit security for all of its
security goals, including collision and (second-)preimage resistance, and
its design prevents length-extension attacks. We selected BLAKE3 for its
combination of cryptographic strength and throughput: its authors report
peak single-threaded throughput on Intel Cascade Lake-SP of four times that
of BLAKE2b and twelve times that of SHA-256 [2]. Speed matters here because
a hash is computed for every verified page read.

### 3.7 SQLite Integrity Mechanisms

SQLite itself provides several integrity mechanisms. Each WAL frame carries
a cumulative checksum over the WAL header and the contents of all frames up
to and including that frame, which recovery uses to find the valid prefix of
the log. (`PRAGMA wal_autocheckpoint` is unrelated to checksums: it sets how
often the WAL is checkpointed.) `PRAGMA integrity_check` performs a
low-level formatting and consistency check of the database. The main
database file has no per-page checksums by default; the optional checksum
VFS extension adds them and reports a mismatch as `SQLITE_IOERR_DATA`, the
code Graft's VFS also uses for verification failures. These mechanisms are
designed for single-node crash consistency and accidental corruption, and
do not address the distributed trust model inherent in lazy replication.
Graft's verification system operates at the replication layer, complementing
rather than replacing SQLite's internal integrity checks.

---

## 4. Construction

Our verification system consists of three layers, each addressing a subset of
the threat model. The layers are designed to compose: Layer 1 provides
immediate per-page verification on every read of a page that has a leaf
hash, Layer 2 verifies the binding of the leaf index to commit metadata, and
Layer 3 enforces the observed log boundary.

### 4.1 Layer 1: Per-Page Leaf Hashes

#### 4.1.1 Leaf Hash Computation

For each page in a commit, we compute a leaf hash that binds the page content
to its index within the volume:

```
Algorithm 1: ComputeLeafHash
Input:  pageidx (PageIdx), page (4096 bytes)
Output: leaf_hash (32 bytes)

1. Let hasher <- BLAKE3.new()
2. hasher.update(pageidx.to_u32().to_be_bytes())    // 4 bytes, big-endian
3. hasher.update(page)                               // 4096 bytes
4. Return hasher.finalize()                          // 32 bytes
```

The `PageIdx` is encoded as a 4-byte big-endian unsigned integer and prepended
to the page data before hashing. This provides domain separation (Section 5.4):
the same page content at two different indices produces different leaf hashes,
so a stored leaf hash cannot be reused for another index.

The index is a fixed-width field. It is the fixed width, in either byte
order, that makes the boundary between the index and the page data
unambiguous; big-endian is used for consistency with the other encodings.
Because the index comes first and is always exactly 4 bytes, the preimage
would parse uniquely even if the page field varied in length. With 4096-byte
pages the input to the hash function is always exactly 4100 bytes, and that
fixed length is what distinguishes a leaf preimage from the other hash
inputs of the construction (Section 4.2.1).

#### 4.1.2 LeafHashIndex

Leaf hashes are stored in a compact sorted index structure within the `Commit`
record:

```
Algorithm 2: LeafHashIndex Structure
Format: Flat byte buffer, each entry is 36 bytes:
        [4 bytes: PageIdx (big-endian)] [32 bytes: BLAKE3 leaf hash]
Invariant: Entries are strictly sorted by PageIdx, and no PageIdx is 0.
Lookup: O(log n) via binary search.
```

The `LeafHashIndex` is serialized as a contiguous byte buffer where each entry
is exactly 36 bytes (4 bytes for the `PageIdx` in big-endian format, followed
by 32 bytes for the BLAKE3 leaf hash). Entries are maintained in strictly
ascending order by `PageIdx`, enabling efficient `O(log n)` lookup via binary
search.

The sorted invariant is validated at deserialization time: when a
`LeafHashIndex` is decoded from the wire format, the deserializer verifies
that the length is a multiple of 36 and that the indices are strictly
increasing from 1. An unsorted index is rejected as invalid. Binary search
over an unsorted array could fail to find an entry that is present; a miss
in a nonempty index is an error (`MissingLeafHash`), so the result would be
a spurious failure, not a skipped check. The ordering is also what lets
fetch compare the index with the commit's page set entry by entry.

The inline index is the wire form. A local store that has verified a
commit's binding keeps each leaf hash, with the segment ID, in the row of
its page-version index for that page and LSN, so a read finds the hash with
the same seek that finds the page version (Section 6.3). Stores written
before that change keep the inline index and use the binary search.

#### 4.1.3 Read-Path Verification

On a page read, the runtime verifies the page against its leaf hash where
the commit has one:

```
Algorithm 3: ReadPageVerified
Input:  snapshot, pageidx
Output: page or error

1.  If pageidx > snapshot.page_count: return Page.EMPTY
2.  (ref, row) <- newest page-version row for pageidx in snapshot
3.  If no such row: return Page.EMPTY
4.  If row holds (sid, hash):            // verified Merkle commit
5.      page <- ReadPageFromStorage(row.sid, pageidx)
6.      If page is not None:
7.          If ComputeLeafHash(pageidx, page) != row.hash:
8.              return Error(PageIntegrity)
9.          Return page
10. header <- LoadCommitHeader(ref)
11. If header has no nonempty page set:
12.     return Error(InvalidMerkleCommit)
13. If header is not marked verified:    // local, legacy, old store
14.     VerifyLeafIndex(header, RequiredFrom(snapshot, header.log))
15.     page <- ReadPageFromStorage(header.sid, pageidx)
16.     If page is not None:
17.         CheckPage(header, pageidx, page)
18.         Return page
19. Else if row.sid != header.sid: return Error(MissingLeafHash)
20. frame <- the frame of header that contains pageidx
21. If frame is None: return Error(PageNotFound)
22. FetchSegmentVerified(frame, header)  // Algorithm 4
23. page <- ReadPageFromStorage(header.sid, pageidx)
24. If page is None: return Error(PageNotFound)
25. CheckPage(header, pageidx, page)
26. Return page
```

`RequiredFrom` is the single policy used by fetch, reads, hydration, audit
and fork. For the snapshot's own local log it is empty. For a remote log it
is the first LSN in strict mode and the log's stored boundary otherwise
(Section 4.3.2).

`VerifyLeafIndex(commit, min)` recomputes the `CommitHash` from a nonempty
inline index (Section 4.2.5). With an empty index, a commit that is flagged
or lies at or above `min` must either have no pages and match the zero-page
hash, or it fails with `MissingLeafHashes`. Any other commit with an empty
index is accepted as local or legacy.

`CheckPage` compares `ComputeLeafHash(pageidx, page)` with the expected leaf
and fails with `PageIntegrity` on a difference. For a verified header the
expected leaf is the one in the page-version row. For an inline index it is
the entry for `pageidx`, and a nonempty index without that entry fails with
`MissingLeafHash`. With an empty inline index there is nothing to compare,
and the page is returned unchecked. This is the case for unpushed local
writes and for legacy commits that the policy allows.

Verification is performed both when pages are read from local storage
(Algorithm 3, lines 7 and 17) and when pages are fetched from the remote
(during `FetchSegmentVerified` at line 22, and again at line 25). This
ensures that corruption is detected regardless of whether it occurs in
transit from the remote, at rest in local storage, or during any
intermediate processing.

When a page is fetched from remote storage, the `FetchSegment` action
decompresses the segment frame and verifies each page against the leaf hashes
*before* writing the page to local storage:

```
Algorithm 4: FetchSegmentVerified
Input:  range (sid, byte range, expected page set), hashes
Output: success or error

1.  bytes <- Remote.GetSegmentRange(range.sid, range.bytes)
2.  pages <- decompress(bytes)
3.  batch <- new local write batch
4.  For each pageidx in range.pageset, ascending:
5.      page <- pages.next()
6.      If decoding failed: return Error(InvalidSegment)
7.      If page is None: return Error(PageNotFound)
8.      CheckPage(hashes, pageidx, page)
9.      batch.put(range.sid, pageidx, page)
10. If pages.next() is not None: return Error(InvalidSegment)
11. batch.commit()
```

The page indexes come from the expected page set of the commit, not from the
segment, which stores pages in order without their indexes. A range that
holds fewer pages than expected fails at line 7, and data after the expected
pages fails at line 10. `CheckPage` is the comparison used in Algorithm 3.

This verify-before-store pattern ensures that corrupted or tampered pages
never enter the local storage layer. The writes are staged in one batch
that is committed only after every page of the range has been checked, so a
failure leaves the cache unchanged.

### 4.2 Layer 2: Merkle Tree and CommitHash

#### 4.2.1 Merkle Tree Construction

The `CommitHash` is computed by wrapping the leaf hash of each page in a
commit with its page index, building a Merkle tree over the resulting nodes,
then binding the Merkle root to commit metadata:

```
Algorithm 5: BuildCommitHash
Input:  log (LogId), lsn (LSN), vol_pages (PageCount),
        commit_pages (PageCount), pages [(PageIdx, Page)]
Output: commit_hash (CommitHash)

1.  metadata <- COMMIT_HASH_MAGIC || log || CBE64(lsn)
                || vol_pages.to_be_bytes() || commit_pages.to_be_bytes()
    // CBE64(lsn) = (NOT lsn).to_be_bytes(), 8 bytes; metadata is 36 bytes
2.  nodes <- []
3.  For each (pageidx, page) in pages (sorted by pageidx):
4.      leaf <- ComputeLeafHash(pageidx, page)
5.      nodes.append(BLAKE3("graft.merkle.node.v1"
                            || pageidx.to_u32().to_be_bytes() || leaf))
6.  If nodes is empty:
7.      merkle_root <- BLAKE3("EMPTY_MERKLE")
8.  Else:
9.      layer <- nodes
10.     While |layer| > 1:
            next <- []
            For j in 0, 2, 4, ... while j < |layer|:
                If j + 1 < |layer|:
                    next.append(BLAKE3(layer[j] || layer[j+1]))
                Else:
                    next.append(layer[j])       // promoted unchanged
            layer <- next
        merkle_root <- layer[0]
11. final_hasher <- BLAKE3.new()
12. final_hasher.update(metadata)
13. final_hasher.update(merkle_root)
14. hash <- final_hasher.finalize()
15. hash[0] <- 'C'  // CommitHashPrefix
16. Return CommitHash(hash)
```

In equation form:

```
CommitHash = 'C' || digest[1..32]
digest     = BLAKE3(metadata || merkle_root)
metadata   = 68 A4 19 30 || LogId || BE64(!lsn)
             || BE32(vol_pages) || BE32(commit_pages)
```

Lines 9--10 state the tree rule of `rs_merkle` 1.5.0 [10], which the
implementation calls (`MerkleTree::from_leaves`). The byte `'C'` replaces
`digest[0]`; it is not prepended to a 32-byte digest.

The `LeafHashIndex` stores the leaf hash from line 4, not the node from
line 5, and the read path compares page bytes with that leaf hash
(Algorithm 3).

Several design choices merit discussion:

**Metadata binding (line 1).** The metadata is 36 bytes: a 4-byte magic
number (`68 A4 19 30`), the 16-byte binary `LogId`, the 8-byte `CBE64`
encoding of the `LSN`, a 4-byte big-endian volume page count, and a 4-byte
big-endian commit page count (the number of pages in the commit, which is
the number of tree leaves). `CBE64(lsn)` is `BE64(!lsn)`, the big-endian
bytes of the bitwise complement of the 64-bit LSN, so LSN 1 is encoded as
`ff ff ff ff ff ff ff fe`. Graft uses this encoding so that keys sort in
descending LSN order; an ordinary big-endian LSN gives a different hash.
This binding ensures that the same set of pages committed to different
logs, at different LSNs, or with different page counts produces a different
`CommitHash`.

**Hash roles.** Only the node hash carries a domain string. The roles are
otherwise told apart by the fixed length of their inputs: 4100 bytes for a
leaf, 56 for a node, 64 for an interior pair, 68 for the final hash (36 bytes
of metadata and a 32-byte root), and 12 for the empty-tree sentinel. No
input is valid in two roles.

**Tree shape (lines 9--10).** Nodes are paired from the left, an interior
node is the BLAKE3 hash of the 64-byte concatenation of its two children
with no prefix, and the unpaired last node of an odd layer is promoted to
the next layer unchanged. It is neither duplicated nor rehashed. A commit
with a single page therefore has `merkle_root` equal to its one node. The
leaf count bound in the metadata fixes the shape of the tree.

**Index-bound nodes (line 5).** Each tree leaf is a node computed over a
20-byte domain string, the 4-byte big-endian `PageIdx`, and the 32-byte leaf
hash, a fixed 56-byte input. The page index is already inside the leaf hash,
but that binding can only be checked against page bytes, which a fetch does
not have. Binding it again at the node level lets the commit alone fix which
page index each stored leaf hash belongs to, so the fetch-time check
(Section 4.2.5) can detect a relabelled leaf index before any page data is
available. Without it, the tree would cover only the sequence of leaf hash
values, and a rewritten commit could attach them to different page indexes
while keeping the same `CommitHash`.

**Empty tree sentinel (lines 6--7).** Commits that contain no pages (e.g.,
commits that only update the volume's page count) use the hash of the string
`"EMPTY_MERKLE"` as the Merkle root. This avoids special-casing empty trees
in the final hash computation and ensures that empty commits still have
well-defined, deterministic `CommitHash` values.

**Prefix byte (line 15).** The first byte of the `CommitHash` is overwritten
with the ASCII byte `'C'` (0x43). This serves as a type tag in the Graft
identifier system, enabling `CommitHash` values to be distinguished from other
identifier types (e.g., `LogId`, `VolumeId`, `SegmentId`) when encoded in
base58. The prefix consumes 8 bits of the hash output and leaves 248
variable bits. Generic collision search on a `CommitHash` therefore costs
about `2^{124}` hash evaluations, against `2^{128}` for a full 256-bit
output, and a single guess at a fixed `CommitHash` succeeds with probability
`2^{-248}` in the random-function model. BLAKE3's stated security target is
128 bits, so the prefix costs about 4 bits of generic collision resistance
relative to that target and nothing for second preimages.

**Page ordering invariant (line 3).** Pages must be written to the
`CommitHashBuilder` in strictly ascending order by `PageIdx`. This is enforced
at runtime via a panic on out-of-order insertions, so an out-of-order tree
is never built. The ordering invariant ensures that the Merkle tree
construction is deterministic: given the same set of pages, the tree is
always built in the same order, producing the same root.

**Declared counts.** The builder is given `vol_pages` and `commit_pages`
before any page. Its `build` methods check only with a debug assertion that
exactly `commit_pages` pages were written and that none lies beyond
`vol_pages`. The checked `try_build`, `try_build_with_leaf_hashes` and
`try_build_with_tree` variants return an error instead. The push path
derives `commit_pages` from the pages it writes.

#### 4.2.2 CommitHash Encoding

The `CommitHash` is a 32-byte value that is externally represented in base58
encoding, producing a 44-character string. The fixed output length follows
from the value of the `CommitHashPrefix` byte in the most significant
position: every 32-byte value that starts with `'C'` (0x43) is at least
`58^43` and below `58^44`, so its base58 encoding has exactly 44 characters.
A nonzero leading byte is not enough in general: a value whose leading byte
is between 0x01 and 0x0D encodes to 43 characters.

Example `CommitHash` value from the test suite:

- Empty commit (log `74ggbzxuMf-2uAmM7FwXntwW`, LSN 1, both page counts 0):
  `5XLfiYoRNuPT236PErRR4MDrx3SRnoCjtzg2tDwAoBf8`

The empty commit uses the sentinel root and is unaffected by the index-bound
nodes. Vectors for commits with pages are in `test_commit_hash_builder_table`
in `crates/graft/src/core/commit_hash.rs`.

#### 4.2.3 Merkle Inclusion Proofs

The construction supports generating and verifying Merkle inclusion proofs for
arbitrary subsets of pages within a commit. This enables a verifier who holds
the `CommitHash` to confirm that specific pages belong to the commit without
possessing all pages. Proofs are a library API. No fetch, read or push path
generates or consumes them (Section 7.1).

```
Algorithm 6: GenerateInclusionProof
Input:  tree (CommitMerkleTree), page_indices [PageIdx]
Output: proof (MerkleInclusionProof)

1. If tree has no leaves: return Error(EmptyTree)
2. If page_indices is empty: return Error(EmptyRequest)
3. If tree.total_leaves does not fit in a u32: return Error(TooLarge)
4. For each pidx in page_indices:
5.     pos <- BinarySearch(tree.leaf_page_indices, pidx)
6.     If pos is None: return Error(PageNotFound)
7. Sort by position and drop repeated positions
8. proof_bytes <- tree.internal_tree.proof(positions).to_bytes()
9. If |proof_bytes| does not fit in a u32: return Error(TooLarge)
10. Return MerkleInclusionProof {
        proof_bytes, leaf_positions, leaf_page_indices, total_leaves
    }
```

```
Algorithm 7: VerifyInclusionProof
Input:  proof, commit_hash, metadata, page_entries [(PageIdx, Page)]
Output: boolean

1.  If proof.total_leaves != metadata.commit_pages: return false
2.  If |page_entries| != |proof.leaf_page_indices|: return false
3.  h <- ProofShape(proof.total_leaves, proof.leaf_positions,
                    proof.leaf_page_indices)
4.  If the shape is invalid: return false
5.  If |proof.proof_bytes| != 32 * h: return false
6.  entries <- page_entries sorted by PageIdx
7.  For j in 0 .. |entries| - 1:
8.      (pidx, page) <- entries[j]
9.      If pidx != proof.leaf_page_indices[j]: return false
10.     leaf <- ComputeLeafHash(pidx, page)
11.     nodes.append(BLAKE3("graft.merkle.node.v1"
                            || pidx.to_be_bytes() || leaf))
12. merkle_proof <- Deserialize(proof.proof_bytes)
13. computed_root <- merkle_proof.root(proof.leaf_positions,
                                       nodes, proof.total_leaves)
14. If either step failed: return false
15. hash <- BLAKE3(metadata || computed_root)
16. hash[0] <- 'C'
17. Return CommitHash(hash) == commit_hash
```

`ProofShape` accepts a proof of `k` positions in a tree of `total_leaves`
leaves only if `0 < k <= total_leaves`, the positions are strictly
increasing and all below `total_leaves`, and the page indexes are strictly
increasing. It returns the number of helper hashes `h` those positions
imply: walking up the tree, a known node needs one helper unless its sibling
is also known or does not exist (the promoted last node of an odd layer).
These rules make every proven position and page index unique, so step 9
matches each caller entry to exactly one proven leaf, and step 5 leaves no
room for missing or surplus helpers. The same shape check runs when a proof
is decoded (Section 4.2.4).

The inclusion proof verification (Algorithm 7) reconstructs the exact
computation performed during `CommitHash` construction (Algorithm 5), but
uses the Merkle proof to derive the root from a subset of leaves rather than
computing it from all leaves. If the reconstructed `CommitHash` matches the
known value, the verifier has assurance, under the assumptions of Section 5,
that every supplied page is a member of the committed set at its stated
index.

#### 4.2.4 Proof Serialization

Merkle inclusion proofs are serialized to a compact binary format:

```
Proof Wire Format:
  [4 bytes] total_leaves (u32, big-endian)
  [4 bytes] num_positions (u32, big-endian)
  For each position:
    [4 bytes] leaf_position (u32, big-endian)
    [4 bytes] page_index (u32, big-endian)
  [4 bytes] proof_bytes_length (u32, big-endian)
  [N bytes] proof_bytes (Merkle proof hashes, 32 bytes each)
```

A proof of `k` pages with `h` helper hashes is exactly `12 + 8k + 32h`
bytes. The helper hashes are in the order `rs_merkle` 1.5.0 emits them:
layer by layer from the leaves up, left to right within a layer.

Decoding accepts only this canonical form. It rejects `num_positions` of
zero or above `total_leaves`, positions or page indexes that are not
strictly increasing, a position at or beyond `total_leaves`, a page index of
zero, a `proof_bytes_length` other than `32h` for the `h` implied by the
positions, a truncated input, and any bytes after the helper payload.

The serialization includes both the leaf positions (indices into the Merkle
tree's leaf array) and the corresponding `PageIdx` values, enabling the
verifier to reconstruct leaf hashes and their index-bound nodes from page
data without knowing the tree's internal leaf ordering.

#### 4.2.5 Snapshot Verification After Hydration

A commit read from the remote is treated as untrusted input. A commit
object larger than 256 MiB is refused, on read and on write. The commit must
name the requested log and LSN. Before anything else uses it, its structure
is validated: the page set must be strictly increasing from 1, and the frame
index must consist of non-empty frames that partition the page set, with
sizes that sum without overflow. Decoding and validation run under
`catch_unwind`, because the page-set library can panic on a malformed
encoding, and a panic is reported as an invalid commit (Section 7.6).

Fetch checks that the keys of a nonempty leaf index equal the segment page
indices, wraps each stored leaf hash with its page index into a node, and
recomputes the commit hash from those nodes and the supplied metadata. A leaf
index whose hashes were moved to different page indexes fails here with a
commit-hash mismatch, before anything is stored. A commit whose leaf-indexed
page set contains an index above its own page count is also rejected.

Hydration does not recompute a binding that fetch or push has already
verified. It reuses the verified header, checks every visible cached page
against its leaf, and downloads and checks missing frames (Algorithm 4). A
header that is not marked verified is first checked under the policy of
Algorithm 3. A full audit runs only when no visible page is missing from
the cache. It reconstructs every commit of the snapshot and checks its
binding under the same policy, so a page-bearing commit without a leaf index
fails when the policy requires one, and it verifies every visible cached
page of a commit that has leaves. Pages hidden by later writes or truncation
can be absent. All of these checks use the supplied commit as their
reference.

A fork copies commits to a new log with new LSNs, which changes the
metadata under the hash. Each source commit is first checked under its own
identity and the policy of its source log. A commit that claims a binding,
by carrying leaf hashes or the in-band flag, must have a valid one and
receives a new `CommitHash` for its new identity; its leaf hashes are
unchanged. A page-count-only Merkle commit is rebound to the zero-page hash
of the new identity and flagged. Checkpoint references to other LSNs are
dropped, and only the commit's own checkpoint status carries over. When a
fork is pushed, each source page is verified against the carried leaf hash
before it is hashed again for the remote commit.

### 4.3 Layer 3: Trust-on-First-Use Boundary

#### 4.3.1 The Stripping Problem

Layers 1 and 2 provide strong integrity guarantees, but only when verification
data is present. An attacker who controls the commit metadata channel could
strip the `LeafHashIndex` and `CommitHash` from commits, causing the client
to silently fall back to unverified mode. This is analogous to the SSL
stripping attack in web security: the protection mechanism is defeated not by
breaking the cryptography but by preventing it from being applied.

#### 4.3.2 Trust Boundary Establishment

**Persisted log boundary.** The client records the earliest LSN at which it
sees a nonempty leaf index or the in-band flag. Fetch stores the boundary
and commits in one local transaction. A fetch that is rejected stores no
commits but still records the earliest LSN in it whose binding verified.
All volumes following the log share this state. A re-fetch, including one
requested by a checkpoint list, must match any commit already stored for
that log and LSN.

**In-band flag.** A commit with `leaf_hashes_required = true` establishes the
boundary at its own LSN. At or above the boundary, a commit with a nonempty
page set requires a matching leaf index. A commit without pages, including
an old record with an empty segment, must match the hash for zero pages
(Section 4.2.1). The flag is outside the hash preimage.
A remote can remove it without changing the hash, but cannot erase the
boundary a client has already stored.

**Strict configuration.** With `require_leaf_hashes`, the same checks apply
from the first remote LSN, even on a fresh client. One policy function
applies the requirement to fetch, to reads of rows not yet marked verified,
to hydration, to audit and to fork. On the local log it requires a valid
binding from any commit that claims one.

#### 4.3.3 Push Boundary

A Merkle-aware writer sets the in-band flag on every push. The client records
the observed boundary atomically with the local copy of the successful push,
including a push that changes only the volume page count.

Push and pull are serialized per volume. If a push is interrupted after the
writer has recorded its pending commit, recovery fetches the log and
accepts the commit at the pending LSN only if it carries the pending hash
and a valid Merkle binding. Equality of the hash field alone is not enough.

Mixed-version writers on one log are unsupported. A pre-Merkle writer can
publish a commit with pages and no leaves after the boundary, but Merkle-aware
clients that have observed the boundary will refuse that commit.

The index-bound nodes (Section 4.2.1) changed the Merkle `CommitHash` in
place, with no new prefix or version field. The Merkle format had not been
merged or released, so no compatibility path is provided: Merkle commits
written by earlier development builds fail fetch with a commit-hash mismatch.
Copies already held in a local store are not re-checked on read; they fail at
audit, at fork, or when a checkpoint is fetched again, so local stores
written by those builds should be discarded. Legacy commits with the flat
hash and an empty leaf index are unaffected. The zero-page hash is the same as in those
earlier development builds, because it has no nodes. It is not the hash that
a pre-Merkle writer gave an empty commit.

---

## 5. Security Analysis

### 5.1 Single-Page Corruption Detection

**Theorem 1.** *Under the second-preimage resistance of BLAKE3, an adversary
cannot substitute a page `p' != p` for the page `p` at index `i` without
detection, given the fixed leaf entry for that page in the referencing
commit.*

*Proof.* The leaf hash for page `p` at index `i` is computed as
`H(i || p)` where `H` is BLAKE3 and `||` denotes concatenation. The
`LeafHashIndex` stores this hash as `L[i] = H(i || p)`.

On read, the runtime recomputes `H(i || p')` and compares it to `L[i]`.
For the substitution to go undetected, we require `H(i || p') = H(i || p)`
with `p' != p`. Since `i` is fixed and `p' != p`, the inputs `i || p'` and
`i || p` are distinct. The leaf entry is fixed before the adversary chooses
`p'`, so this is a second preimage of a fixed target, not a free collision.
In the random-function model one candidate `p'` succeeds with probability
`2^{-256}`, and `q` candidates with probability at most `q * 2^{-256}`. We
do not rely on that figure: BLAKE3's stated target for second-preimage
resistance is 128 bits [2], and that is the level we claim.

Collision resistance concerns a different adversary, the writer. A writer
who chooses both `p` and `p'` before committing could search for a colliding
pair, at a generic cost of about `2^{128}` hash evaluations for a 256-bit
leaf. These are operation counts for generic attacks under the assumptions
of Section 2.2.

For a commit with a Merkle binding, the verification is performed at two
points: when pages are fetched from the remote (Algorithm 4, before storage)
and when pages are read from local storage (Algorithm 3, before returning to
the caller). This ensures detection regardless of whether corruption occurs
in transit or at rest. Unpushed local writes and legacy commits that the
policy allows have no leaf entry, and the theorem does not apply to them.
`\square`

### 5.2 Full-Commit Verification

**Theorem 2.** *If a client holds the authentic `CommitHash` for a commit, and
has all pages for that commit, then recomputing the hash from those pages
detects any modification to any page, the page ordering, the page count, the
log identity, or the LSN.*

*Proof.* The `CommitHash` is computed as:

```
CommitHash = 'C' || D[1..32]
D = H(metadata || MerkleRoot(N(i_1, H(i_1 || p_1)), ..., N(i_n, H(i_n || p_n))))

N(i, l)  = H("graft.merkle.node.v1" || BE32(i) || l)
metadata = MAGIC || LogId || BE64(!LSN) || BE32(vol_pages) || BE32(n)
```

where `H(i || p)` abbreviates `H(BE32(i) || p)`, `MerkleRoot` pairs nodes
from the left, hashes each pair as `H(left || right)` and promotes an
unpaired last node unchanged (Section 4.2.1), `vol_pages` is the volume
`PageCount`, and `n` is the commit `PageCount`.

We consider each type of modification:

**(a) Page modification.** If page `p_j` is replaced with `p'_j != p_j`,
the leaf hash `H(i_j || p'_j) != H(i_j || p_j)` with overwhelming
probability (collision resistance). This changes the Merkle root, which
changes the `CommitHash`.

**(b) Page reordering.** Leaves are in strictly ascending `PageIdx` order.
The writer cannot produce any other order: the `CommitHashBuilder` rejects
an out-of-order insertion before a tree is built. A verifier that recomputes
the hash with page `p_j` in the place of `p_k` obtains the leaf
`H(i_k || p_j)`, which differs from `H(i_k || p_k)` with overwhelming
probability unless `p_j = p_k`. If the two pages are byte-identical, the
exchange changes nothing and there is nothing to detect.

**(b') Page index relabelling.** A verifier at fetch time holds the leaf
index but no pages, so it hashes stored leaf values rather than pages.
Attaching a stored leaf hash `l` to a different index `i' != i` changes the
node from `N(i, l)` to `N(i', l)`, which changes the root and the
`CommitHash`. This holds without any page data, which is why the index is
bound at the node level as well as inside the leaf hash.

**(c) Page count modification.** The volume `PageCount` and commit `PageCount`
are encoded in the metadata, which is an input to the final hash. Changing
either value changes the metadata, which changes the `CommitHash`.

**(d) Log identity or LSN modification.** Similarly, the `LogId` and `LSN`
are encoded in the metadata. Changing either changes the `CommitHash`.

In each case, producing the original `CommitHash` from modified inputs
requires a second preimage: of one of the inner 256-bit hashes (leaf, node
or interior), or of the final hash on its 248 variable bits. In the
random-function model a single attempt on the final hash succeeds with
probability `2^{-248}`, and `q` attempts with probability at most
`q * 2^{-248}`. We claim no more than BLAKE3's 128-bit target.

A party that chooses both sets of inputs, such as a writer preparing two
commits for the same log and LSN, faces only a collision problem. The
generic cost is about `2^{124}` hash evaluations for the 248-bit
`CommitHash`, or `2^{128}` for an inner hash.

These figures are idealized estimates for generic attacks. We give no
reduction from the whole tree to BLAKE3 and no query-budget analysis. The
argument covers well-formed commits, in which the leaf count in the
metadata fixes the tree shape; malformed encodings are rejected by the
structural checks of Section 4.2.5. `\square`

The theorem assumes an independently trusted hash. A previously stored
commit provides a local baseline for that LSN. Hash verification alone
cannot identify the author of a previously unseen commit.

### 5.3 Anti-Stripping Defense

A remote cannot remove leaves from a page-bearing commit and pass fetch
once the client requires hashes at that LSN. The requirement comes from
strict configuration, an already stored boundary, or evidence in the current
fetch. The evidence of a rejected fetch is kept: the earliest LSN in it
whose binding verified becomes the boundary. On first observation a remote
can omit both the leaves and the flag
if strict mode is disabled. Even in strict mode it can supply a different
self-consistent, previously unseen commit.

### 5.4 Domain Separation

**Theorem 4.** *For a fixed leaf index, an attacker cannot serve the page
from index `j != i` in place of the page at index `i` without detection,
whenever the two pages differ.*

*Proof.* The leaf hash at index `i` is `H(i || p_i)` and the leaf hash at
index `j` is `H(j || p_j)`. A reader of index `i` that is given `p_j`
computes `H(i || p_j)` and compares it with `L[i] = H(i || p_i)`. If
`p_j != p_i`, acceptance requires a second preimage of `L[i]` (Theorem 1).
If `p_j = p_i`, the bytes served are the committed bytes of page `i`, and
identical bytes from another location are indistinguishable from the
original. Moving the stored leaf `L[j]` to index `i` does not help either:
the reader would compare `H(i || p_j)` with `H(j || p_j)`, which differ
unless the attacker finds a collision across the two prefixes, and the
relabelled index fails the fetch-time check of Theorem 2 (b').

The prefix is a fixed-width 4-byte encoding of the `PageIdx`. Fixed width,
in either byte order, gives the index an unambiguous boundary. Because the
index comes first, the preimage would remain uniquely parseable even with a
variable-length page field. What the fixed 4096-byte page provides is
separation between hash roles by input length (Section 4.2.1); a
variable-size format would call for explicit domain separation between
roles (Section 7.3). `\square`

### 5.5 Trust Boundary Monotonicity

The stored boundary is the earliest observed LSN for a log. Accepting a later
commit cannot move it to a later LSN. Validation uses the local state under
the storage write lock and commits the batch only after all checks succeed.
When a check fails, the commits are discarded, but a boundary observed
through a binding that did verify is still recorded.

---

## 6. Performance Analysis

### 6.1 Hash Computation Overhead

BLAKE3 is designed for high throughput, leveraging SIMD instructions and a
tree-structured internal hash mode. Its authors report peak single-threaded
throughput on Intel Cascade Lake-SP of four times that of BLAKE2b and twelve
times that of SHA-256 [2].

For Graft's use case, the relevant inputs are short and fixed in size:

| Operation | Input Size | When |
|-----------|-----------|------|
| Leaf hash | 4100 bytes | Per page at push; per verified cached read |
| Index-bound node | 56 bytes | Per page at push, fetch, audit and fork |
| Interior node | 64 bytes | At most `n - 1` per root over `n` pages |
| Final hash | 68 bytes | Once per root |

We have not measured these operations in isolation. We expect the leaf hash
to cost on the order of a microsecond on current hardware, which is an
estimate and not a benchmark result. The only timing harness in the
repository, the ignored `cached_read_timing` test, times whole warm reads
through the volume reader. It cannot establish the incremental latency of
verification or the cost of building a root.

The node hash (20-byte domain string, 4-byte `PageIdx`, 32-byte leaf hash)
adds one BLAKE3 call per page at push and again when fetch rebuilds the root.
It is not on the read path.

The per-page leaf hash is the dominant verification cost on the read path.
It is computed once on a cache hit. On a cache miss the requested page is
hashed twice, when the frame is received and again before the page is
returned, and every other page of the downloaded frame is hashed once.
Pushing a fork hashes each source page twice, to verify it and to commit it.

### 6.2 Storage Overhead

The `LeafHashIndex` adds 36 bytes of payload per changed page to each
`Commit` record:

| Component | Size | Notes |
|-----------|------|-------|
| PageIdx (big-endian) | 4 bytes | Per entry |
| BLAKE3 leaf hash | 32 bytes | Per entry |
| **Total per page** | **36 bytes** | |

For a commit touching `n` pages, the `LeafHashIndex` adds `36n` bytes to the
commit metadata. In context:

| Scenario | Pages | LeafHashIndex Size | Page Data Size | Overhead |
|----------|-------|--------------------|----------------|----------|
| Small commit | 10 | 360 bytes | 40 KB | 0.88% |
| Medium commit | 1,000 | 35.2 KB | 3.9 MB | 0.88% |
| Large commit | 100,000 | 3.4 MB | 390 MB | 0.88% |

The overhead is a constant 0.88% of the uncompressed page data size,
independent of the number of pages. This is because each 4096-byte page
incurs exactly 36 bytes of leaf-index payload, yielding a ratio of
`36 / 4096 = 0.879%`. The figures exclude the field framing of the Bilrost
message that carries the index. Locally, a store that has verified a commit
keeps the hash and the segment ID in each page-version row, which costs
more than 36 bytes per page.

The index is part of the eagerly replicated metadata. One commit that
touches all 262,144 pages of a 1 GiB volume carries about 9 MiB of leaf
index, and a client must download it before reading any page of that
commit. A commit object is limited to 256 MiB, about 7 million changed
pages; a larger commit is refused by the writer and by readers.

The `CommitHash` itself is 32 bytes per commit (not per page), which is
negligible.

### 6.3 Read-Path Overhead

A read of a cached page from a verified Merkle commit incurs the following
verification overhead:

1. **No separate lookup** for the leaf hash. The indexed seek that finds the
   page version visible to the snapshot returns a fixed-size row holding the
   segment ID and the hash, so the cost does not depend on the number of
   pages in the commit. Stores written before this layout keep an inline
   `LeafHashIndex` and use a binary search over it: `O(log n)` comparisons
   over 4-byte keys, about 14 for a commit with 10,000 pages.

2. **One BLAKE3 hash** computation over 4100 bytes.

3. **One 32-byte comparison**: negligible.

The read-path overhead is dominated by the BLAKE3 computation. We expect it
to be small next to the B-tree traversal and the disk or network I/O that a
page read otherwise involves, but we have not measured it separately
(Section 6.1).

### 6.4 Network Overhead

A critical design property is that per-page verification requires **no
additional network round-trips**. The `LeafHashIndex` is embedded in the
`Commit` record, which is fetched as part of the metadata synchronization
that occurs before any page reads. When a page is subsequently fetched on
demand, its leaf hash is already available locally in the commit metadata.

This is in contrast to designs that store verification data separately from
commit metadata, which would require an additional fetch for the verification
data before any page can be verified.

The cost is paid in the metadata synchronization instead. Every fetched
commit carries its whole leaf index (Section 6.2), and a fetch buffers all
commits of the unseen log suffix in memory before it validates and stores
them. A lazy page fetch downloads a whole frame of up to 64 pages, not a
single page.

### 6.5 Merkle Proof Size

A proof of `k` pages with `h` helper hashes is exactly `12 + 8k + 32h`
bytes on the wire: 12 bytes for the three length fields (total_leaves,
num_positions, proof_bytes_length), 8 bytes per proven page (position +
page_index), and 32 bytes per helper. For a single page, `h` is at most
`ceil(log2 n)`, where `n` is the total number of leaves (pages) in the
commit:

| Total Pages | Max Proof Hashes (1 page) | Max Proof Size |
|-------------|---------------------------|----------------|
| 10 | 4 | 148 bytes |
| 1,000 | 10 | 340 bytes |
| 100,000 | 17 | 564 bytes |
| 1,000,000 | 20 | 660 bytes |

These are maxima. Because an unpaired node is promoted without a sibling,
some leaves need fewer helpers: the last of ten leaves needs two, for an
84-byte proof. `O(log n)` describes a single-page proof. A proof of all `n`
pages needs no helpers and is `12 + 8n` bytes.

Proof size is not the only cost. `rs_merkle` derives the helper positions
with repeated linear scans, so generating or verifying a proof of `k` pages
takes `O(k^2)` index comparisons. Graft's own checks are linear in `k` for
sorted input. Large batches should be split.

---

## 7. Limitations and Future Work

### 7.1 Trust in the Commit Hash

The client can verify the leaf index against the supplied commit hash before
fetching page data. A remote can generate matching metadata, hashes and
pages for a previously unseen commit. Binding page indexes into the Merkle
nodes does not change this: it stops a commit from being relabelled under its
existing `CommitHash`, but a remote that rewrites a commit and recomputes a
fresh, self-consistent `CommitHash` is not detected unless the client already
stores a different commit at that LSN. Full hydration uses the same reference
and therefore gives no additional assurance about its origin.

The Merkle inclusion proof mechanism (Section 4.2.3) provides a partial
mitigation: a client that has obtained the `CommitHash` through a trusted
channel can verify individual pages against the `CommitHash` using
inclusion proofs, without possessing all pages. However, the current
implementation does not automatically generate and verify inclusion proofs
during lazy page fetches. Integrating inclusion proof verification into the
lazy fetch path is a direction for future work.

### 7.2 TOFU Gap for Fresh Clients

The TOFU boundary provides strong protection for clients that have previously
interacted with a log, but it offers no protection for a fresh client
encountering a log for the first time. If a client's first interaction with a
log is through a fully compromised remote, the attacker can serve commits
without leaf hashes, and the client will accept them because no trust boundary
has been established.

The `require_leaf_hashes` configuration flag mitigates this for deployments
where all legitimate commits are guaranteed to have leaf hashes. For
mixed-deployment scenarios where some legacy commits lack leaf hashes, the
TOFU gap remains.

Strict mode closes only the stripping gap. A fresh client with no stored
commits and no boundary cannot detect a history that was rewritten in full
and is self-consistent, in either mode (Section 7.1).

Signed commits and independently pinned log heads are future work.
Other options include integration with an external transparency
log or gossip protocol that would allow fresh clients to verify that they
are seeing the same log state as other clients, similar to Certificate
Transparency's approach.

### 7.3 Fixed Page Size

The current construction assumes a fixed 4096-byte page size, the default
page size of SQLite. The boundary between `PageIdx` and page data would stay
unambiguous with pages of other sizes, because the index is a fixed-width
prefix. What would be lost is the separation between hash roles, which
rests on their distinct fixed input lengths (Section 4.2.1): a leaf
preimage of another length could coincide in length with a node, interior
or final preimage. A variable-size format would warrant explicit domain
separation for every role.

### 7.4 Commit Chain Verification

The current construction verifies individual commits independently. It does
not chain commit hashes (e.g., including the previous commit's hash in the
next commit's metadata), so there is no mechanism to detect commit deletion
or reordering within the log. The log's monotonic LSN ordering provides some
protection, but a hash-chained commit structure would provide stronger
guarantees. This is a natural extension of the current architecture.

Neither would detect withholding. A fetch stops at the first missing LSN,
so a remote that hides the newest commits presents what looks like the
ordinary end of the log, and the fetch succeeds with a stale view.

### 7.5 Multi-Party Verification

The current system is designed for single-client verification: the client
verifies data it receives from the remote. In a multi-client setting, there
is no mechanism for clients to verify that they are seeing the same log state.
A malicious remote could present different views to different clients (an
equivocation attack). Extending the system with gossiped signed tree heads,
similar to Certificate Transparency, would address this gap.

### 7.6 Implementation Limitations

The following limitations of the current implementation are known and open.

- **Fetch memory.** A fetch buffers the whole unseen suffix of the log
  before storing any of it. Each commit is limited to 256 MiB, but the
  number of buffered commits is not bounded.

- **Malformed page sets.** The page-set library can panic on a malformed
  encoding. Containment relies on catching the unwinding panic. In a build
  where panics abort, a malformed commit would terminate the process.

- **Filesystem remote.** The filesystem backend writes a commit object in
  place, so a concurrent reader can observe a partially written commit.

- **Push across a soft truncate.** A push combines the unpushed local
  commits and keeps only pages within the final page count. Pages beyond
  it, hidden by a soft truncate, are dropped from the pushed commit, and
  growing the volume afterwards no longer exposes them.

- **Pending push durability.** The record of a pending push is not fsynced
  before the commit is written to the remote. A crash in between can lose
  the record while the remote commit exists.

- **Proof cost.** Proof generation and verification are quadratic in the
  number of proven pages (Section 6.5), and proofs are not used by any
  fetch or read path (Section 7.1).

---

## 8. Conclusion

We have presented a three-layer Merkle verification system for Graft that
provides per-page integrity verification for lazy-replicated SQLite databases.
The construction addresses the fundamental challenge of verifying individual
pages fetched from untrusted remote storage when the client does not possess
the complete dataset.

Layer 1 (per-page leaf hashes) provides immediate, constant-time verification
on every read of a page that has a leaf hash, detecting both storage-level
corruption and transport-level tampering at the cost of one BLAKE3 hash of
the page. Layer 2 (Merkle tree
binding) connects the leaf index to a single `CommitHash` and supports
inclusion proofs. Layer 3 enforces a durable per-log boundary for the
client. Subsequent fetches preserve commits already stored at each LSN.

The system adds 36 bytes of leaf-index payload per changed page (0.88% of
uncompressed page data), requires no additional network round-trips, and
allows legacy commits below the boundary in the default configuration. The
construction has been implemented in the Graft storage engine. The format
has not yet been merged or released, and the limitations of Section 7
apply.

---

## References

[1] Graft: Transactional storage engine for efficient data synchronization
at the edge. https://github.com/orbitinghail/graft

[2] J. O'Connor, J.-P. Aumasson, S. Neves, and Z. Wilcox-O'Hearn.
"BLAKE3: One function, fast everywhere." 2020.
https://github.com/BLAKE3-team/BLAKE3-specs/blob/master/blake3.pdf

[3] R. C. Merkle. "A Certified Digital Signature." In *Advances in
Cryptology --- CRYPTO '89*, Lecture Notes in Computer Science, vol. 435,
pp. 218--238. Springer, 1990.

[4] R. Tamassia. "Authenticated Data Structures." In *Algorithms --- ESA
2003*, Lecture Notes in Computer Science, vol. 2832, pp. 2--5. Springer, 2003.

[5] M. T. Goodrich, R. Tamassia, and A. Schwerin. "Implementation of an
Authenticated Dictionary with Skip Lists and Commutative Hashing." In
*Proceedings of the DARPA Information Survivability Conference and
Exposition II (DISCEX '01)*, vol. 2, pp. 68--82. IEEE, 2001.

[6] B. Laurie, A. Langley, and E. Kasper. "Certificate Transparency."
RFC 6962, Internet Engineering Task Force, June 2013.

[7] J. Li, M. Krohn, D. Mazieres, and D. Shasha. "Secure Untrusted Data
Repository (SUNDR)." In *Proceedings of the 6th Symposium on Operating
Systems Design and Implementation (OSDI '04)*, pp. 121--136. USENIX, 2004.

[8] M. S. Melara, A. Blankstein, J. Bonneau, E. W. Felten, and M. J.
Freedman. "CONIKS: Bringing Key Transparency to End Users." In *Proceedings
of the 24th USENIX Security Symposium*, pp. 383--398. USENIX, 2015.

[9] Google. "Key Transparency." https://github.com/google/keytransparency

[10] rs-merkle: A Rust library for computing Merkle trees and proofs,
version 1.5.0. https://github.com/antouhou/rs-merkle

---

*Appendix A: Notation Summary*

| Symbol | Description |
|--------|-------------|
| `H(x)` | BLAKE3 hash of input `x`, 32-byte output |
| `BE32(x)`, `BE64(x)` | Big-endian encoding of `x` in 4 or 8 bytes |
| `CBE64(x)` | `BE64(!x)`, the big-endian bytes of the bitwise complement |
| `\|\|` | Byte concatenation |
| `PageIdx` | 32-bit unsigned page index |
| `Page` | 4096-byte page data |
| `LSN` | Log Sequence Number (monotonically increasing) |
| `LogId` | 128-bit log identifier |
| `VolumeId` | 128-bit volume identifier |
| `CommitHash` | 32-byte commit identifier (1-byte prefix + 31-byte hash) |
| `LeafHashIndex` | Sorted array of `(PageIdx, H(BE32(PageIdx) \|\| Page))` entries |
| `N(i, l)` | Index-bound Merkle node `H("graft.merkle.node.v1" \|\| i \|\| l)` |
| `n` | Number of pages in a commit |
| `2^{k}` | Two raised to the power `k` |
