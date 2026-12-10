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
enforce the verification policy once observed. The system adds 36 bytes of storage overhead per page
in the commit metadata, introduces no additional network round-trips, and
imposes sub-microsecond verification latency per page read on modern hardware.
We analyze the security properties of each layer and demonstrate that the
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
remote object storage. This design enables instant read replicas---a client can
begin querying a multi-gigabyte database after downloading only a few kilobytes
of metadata, with individual 4 KB pages fetched as SQL queries touch them.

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
insufficient. Full-file checksums require all data to be present. WAL checksums
verify ordering but not content authenticity. Page-level CRCs detect accidental
corruption but not intentional tampering, as an attacker who can modify page
data can also recompute the CRC.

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
resistance, second-preimage resistance, and pseudorandomness as specified [2].

### 2.3 Security Goals

Given the threat model above, we require the following properties:

**Property 1 (Page integrity).** For any page `p` at index `i` in a commit
with a fixed leaf index, the client detects with overwhelming probability if
the page data differs from the page represented by that index.

Formally: given a commit `C` with `LeafHashIndex` `L`, for any page index `i`
such that `L[i]` exists, and any page `p' != p` where `p` is the authentic
page, `Pr[H(i || p') = L[i]] <= 2^{-256}` where `H` is BLAKE3.

**Property 2 (Commit binding).** The `CommitHash` uniquely identifies the
complete set of pages in a commit. Any modification to any page, the page
index a leaf hash is attached to, the page count, the log identity, or the
LSN produces a different `CommitHash` with overwhelming probability.

Formally: for any two distinct inputs `(LogId, LSN, PageCount, Pages)` and
`(LogId', LSN', PageCount', Pages')`, the probability that the resulting
`CommitHash` values collide is at most `2^{-248}` (accounting for the
fixed prefix byte).

**Property 3 (Anti-stripping).** Once a client has observed leaf hashes on a
log, fetched commits with a segment at or above that LSN require leaf hashes.
A page-count-only commit must match the zero-page Merkle hash.

**Property 4 (Domain separation).** Leaf hashes for different page indices
are computed over distinct domains, preventing an attacker from substituting
one page's data at a different index without detection.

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
presents inconsistent views to different clients, those clients' views are
permanently forked and will eventually be detected. While Graft's remote log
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

BLAKE3 [2] is a cryptographic hash function based on the Bao tree hashing
mode, offering parallelizable computation and a security level of 256 bits
against collision, preimage, and length-extension attacks. We selected BLAKE3
for its combination of cryptographic strength and exceptional throughput
(exceeding 1 GB/s on a single core for large inputs via SIMD), which is
critical for minimizing the overhead of per-page verification on the hot
read path.

### 3.7 SQLite Integrity Mechanisms

SQLite itself provides several integrity mechanisms: page-level checksums in
WAL mode (via `PRAGMA wal_autocheckpoint`), the `PRAGMA integrity_check`
command for full-database verification, and write-ahead log checksums for
crash recovery. These mechanisms are designed for single-node crash consistency
and do not address the distributed trust model inherent in lazy replication.
Graft's verification system operates at the replication layer, complementing
rather than replacing SQLite's internal integrity checks.

---

## 4. Construction

Our verification system consists of three layers, each addressing a subset of
the threat model. The layers are designed to compose: Layer 1 provides
immediate per-page verification on every read, Layer 2 verifies the binding of the leaf
index to commit metadata, and Layer 3 enforces the observed log boundary.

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
preventing index-swapping attacks.

The choice of big-endian encoding for the `PageIdx` prefix is deliberate.
Big-endian encoding produces a fixed-width 4-byte representation regardless
of the index value, eliminating any ambiguity in the hash input boundary
between the index and the page data. Since `PageIdx` is always exactly 4 bytes
and page data is always exactly 4096 bytes, the total input to the hash
function is always exactly 4100 bytes, providing unambiguous parsing of the
hash preimage.

#### 4.1.2 LeafHashIndex

Leaf hashes are stored in a compact sorted index structure within the `Commit`
record:

```
Algorithm 2: LeafHashIndex Structure
Format: Flat byte buffer, each entry is 36 bytes:
        [4 bytes: PageIdx (big-endian)] [32 bytes: BLAKE3 leaf hash]
Invariant: Entries are strictly sorted by PageIdx.
Lookup: O(log n) via binary search.
```

The `LeafHashIndex` is serialized as a contiguous byte buffer where each entry
is exactly 36 bytes (4 bytes for the `PageIdx` in big-endian format, followed
by 32 bytes for the BLAKE3 leaf hash). Entries are maintained in strictly
ascending order by `PageIdx`, enabling efficient `O(log n)` lookup via binary
search.

The sorted invariant is validated at deserialization time: when a
`LeafHashIndex` is decoded from the wire format, the deserializer verifies that
all entries are strictly ordered. An unsorted index is rejected as invalid,
because binary search over an unsorted array could silently fail to find an
entry that is present, effectively bypassing per-page integrity checks for
those pages.

#### 4.1.3 Read-Path Verification

On every page read, the runtime verifies the page against its leaf hash:

```
Algorithm 3: ReadPageVerified
Input:  snapshot, pageidx
Output: page or error

1.  commit <- SearchPage(snapshot, pageidx)
2.  If commit is None: return Page.EMPTY
3.  page <- ReadPageFromStorage(commit.segment_id, pageidx)
4.  If page is None:
5.      FetchSegmentFromRemote(commit, pageidx)  // includes verification
6.      page <- ReadPageFromStorage(commit.segment_id, pageidx)
7.  If require_leaf_hashes AND commit.leaf_hashes.is_empty():
8.      return Error(MissingLeafHashes)
9.  If NOT commit.leaf_hashes.is_empty():
10.     expected <- commit.leaf_hashes.get(pageidx)
11.     If expected is None: return Error(MissingLeafHash)
12.     actual <- ComputeLeafHash(pageidx, page)
13.     If actual != expected: return Error(PageIntegrity)
14. Return page
```

Verification is performed both when pages are read from local storage
(Algorithm 3, lines 9--13) and when pages are fetched from the remote
(during `FetchSegmentFromRemote` at line 5). This dual verification ensures
that corruption is detected regardless of whether it occurs in transit from
the remote, at rest in local storage, or during any intermediate processing.

When a page is fetched from remote storage, the `FetchSegment` action
decompresses the segment frame and verifies each page against the leaf hashes
*before* writing the page to local storage:

```
Algorithm 4: FetchSegmentVerified
Input:  segment_range, leaf_hashes
Output: success or error

1. bytes <- Remote.GetSegmentRange(segment_range)
2. For each (pageidx, page) in decompress(bytes):
3.     If NOT leaf_hashes.is_empty():
4.         expected <- leaf_hashes.get(pageidx)
5.         If expected is None: return Error(MissingLeafHash)
6.         actual <- ComputeLeafHash(pageidx, page)
7.         If actual != expected: return Error(PageIntegrity)
8.     WritePageToLocalStorage(segment_id, pageidx, page)
```

This verify-before-store pattern ensures that corrupted or tampered pages
never enter the local storage layer. A page that fails verification at fetch
time is rejected immediately, and the fetch operation fails with a
`PageIntegrity` error.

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
2.  nodes <- []
3.  For each (pageidx, page) in pages (sorted by pageidx):
4.      leaf <- ComputeLeafHash(pageidx, page)
5.      nodes.append(BLAKE3("graft.merkle.node.v1"
                            || pageidx.to_u32().to_be_bytes() || leaf))
6.  If nodes is empty:
7.      merkle_root <- BLAKE3("EMPTY_MERKLE")
8.  Else:
9.      tree <- MerkleTree.from_leaves(nodes)
10.     merkle_root <- tree.root()
11. final_hasher <- BLAKE3.new()
12. final_hasher.update(metadata)
13. final_hasher.update(merkle_root)
14. hash <- final_hasher.finalize()
15. hash[0] <- 'C'  // CommitHashPrefix
16. Return CommitHash(hash)
```

The `LeafHashIndex` stores the leaf hash from line 4, not the node from
line 5, and the read path compares page bytes with that leaf hash
(Algorithm 3).

Several design choices merit discussion:

**Metadata binding (line 1).** The metadata bytes include a 4-byte magic
number (`0x68A41930`), the 16-byte `LogId`, an 8-byte canonical big-endian
encoding of the `LSN`, a 4-byte volume page count, and a 4-byte commit page
count. This binding ensures that the same set of pages committed to different
logs, at different LSNs, or with different page counts produces a different
`CommitHash`. The magic number provides domain separation from other uses of
BLAKE3 within the system.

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
base58. The prefix consumes 8 bits of the hash output, reducing the effective
collision resistance from `2^{-256}` to `2^{-248}`, which remains
overwhelmingly sufficient for all practical purposes.

**Page ordering invariant (line 3).** Pages must be written to the
`CommitHashBuilder` in strictly ascending order by `PageIdx`. This is enforced
at runtime via a panic on out-of-order insertions. The ordering invariant
ensures that the Merkle tree construction is deterministic: given the same set
of pages, the tree is always built in the same order, producing the same root.

#### 4.2.2 CommitHash Encoding

The `CommitHash` is a 32-byte value that is externally represented in base58
encoding, producing a 44-character string. The fixed output length is
guaranteed by the `CommitHashPrefix` byte occupying the most significant
position: since the prefix `'C'` (0x43) is nonzero, the base58 encoding
always uses the full 44 characters.

Example `CommitHash` value from the test suite:

- Empty commit: `5XLfiYoRNuPT236PErRR4MDrx3SRnoCjtzg2tDwAoBf8`

The empty commit uses the sentinel root and is unaffected by the index-bound
nodes. Vectors for commits with pages are in `test_commit_hash_builder_table`
in `crates/graft/src/core/commit_hash.rs`.

#### 4.2.3 Merkle Inclusion Proofs

The construction supports generating and verifying Merkle inclusion proofs for
arbitrary subsets of pages within a commit. This enables a verifier who holds
the `CommitHash` to confirm that specific pages belong to the commit without
possessing all pages.

```
Algorithm 6: GenerateInclusionProof
Input:  tree (CommitMerkleTree), page_indices [PageIdx]
Output: proof (MerkleInclusionProof)

1. For each pidx in page_indices:
2.     pos <- BinarySearch(tree.leaf_page_indices, pidx)
3.     If pos is None: return Error(PageNotFound)
4. Sort and deduplicate positions
5. proof_bytes <- tree.internal_tree.proof(positions).to_bytes()
6. Return MerkleInclusionProof {
       proof_bytes, leaf_positions, leaf_page_indices, total_leaves
   }
```

```
Algorithm 7: VerifyInclusionProof
Input:  proof, commit_hash, metadata, page_entries [(PageIdx, Page)]
Output: boolean

1.  If |page_entries| != |proof.leaf_page_indices|: return false
2.  For each expected_pidx in proof.leaf_page_indices:
3.      Find (pidx, page) in page_entries where pidx == expected_pidx
4.      If not found: return false
5.      leaf <- ComputeLeafHash(expected_pidx, page)
6.      nodes.append(BLAKE3("graft.merkle.node.v1"
                            || expected_pidx.to_be_bytes() || leaf))
7.  merkle_proof <- Deserialize(proof.proof_bytes)
8.  computed_root <- merkle_proof.root(proof.leaf_positions,
                                       nodes, proof.total_leaves)
9.  final_hasher <- BLAKE3.new()
10. final_hasher.update(metadata)
11. final_hasher.update(computed_root)
12. hash <- final_hasher.finalize()
13. hash[0] <- 'C'
14. Return CommitHash(hash) == commit_hash
```

The inclusion proof verification (Algorithm 7) reconstructs the exact
computation performed during `CommitHash` construction (Algorithm 5), but
uses the Merkle proof to derive the root from a subset of leaves rather than
computing it from all leaves. If the reconstructed `CommitHash` matches the
known value, the verifier has cryptographic assurance that the provided pages
are members of the committed set.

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
  [N bytes] proof_bytes (Merkle proof hashes)
```

The serialization includes both the leaf positions (indices into the Merkle
tree's leaf array) and the corresponding `PageIdx` values, enabling the
verifier to reconstruct leaf hashes and their index-bound nodes from page
data without knowing the tree's internal leaf ordering.

#### 4.2.5 Snapshot Verification After Hydration

Fetch checks that the keys of a nonempty leaf index equal the segment page
indices, wraps each stored leaf hash with its page index into a node, and
recomputes the commit hash from those nodes and the supplied metadata. A leaf
index whose hashes were moved to different page indexes fails here with a
commit-hash mismatch, before anything is stored. A commit whose leaf-indexed
page set contains an index above its own page count is also rejected.
After hydration, the runtime checks this binding and verifies every visible
cached page of a Merkle commit against its leaf. Pages hidden by later
writes or truncation can be absent. Both checks use the supplied commit as
their reference.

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
and commits in one local transaction. All volumes following the log share
this state. A re-fetch, including one requested by a checkpoint list, must
match any commit already stored for that log and LSN.

**In-band flag.** A commit with `leaf_hashes_required = true` establishes the
boundary at its own LSN. At or above the boundary, a commit with a segment
requires a matching leaf index. A commit without a segment must match the
hash for zero pages (Section 4.2.1). The flag is outside the hash preimage.
A remote can remove it without changing the hash, but cannot erase the
boundary a client has already stored.

**Strict configuration.** With `require_leaf_hashes`, the same checks apply
from the first remote LSN, even on a fresh client.

#### 4.3.3 Push Boundary

A Merkle-aware writer sets the in-band flag on every push. The client records
the observed boundary atomically with the local copy of the successful push,
including a push that changes only the volume page count.

Mixed-version writers on one log are unsupported. A pre-Merkle writer can
publish a commit with pages and no leaves after the boundary, but Merkle-aware
clients that have observed the boundary will refuse that commit.

The index-bound nodes (Section 4.2.1) changed the Merkle `CommitHash` in
place, with no new prefix or version field. The Merkle format had not been
merged or released, so no compatibility path is provided: Merkle commits
written by earlier development builds fail fetch with a commit-hash mismatch.
Copies already held in a local store are not re-checked on read; they fail at
audit or when a checkpoint is fetched again, so local stores written by those
builds should be discarded. Legacy commits with the flat hash and an empty leaf index, and the zero-page
hash, are unaffected.

---

## 5. Security Analysis

### 5.1 Single-Page Corruption Detection

**Theorem 1.** *Under the collision resistance of BLAKE3, an adversary cannot
substitute a page `p'` for the page `p` at index `i` without detection,
given the fixed leaf entry for that page in the referencing commit.*

*Proof.* The leaf hash for page `p` at index `i` is computed as
`H(i || p)` where `H` is BLAKE3 and `||` denotes concatenation. The
`LeafHashIndex` stores this hash as `L[i] = H(i || p)`.

On read, the runtime recomputes `H(i || p')` and compares it to `L[i]`.
For the substitution to go undetected, we require `H(i || p') = H(i || p)`
with `p' != p`. Since `i` is fixed and `p' != p`, the inputs `i || p'` and
`i || p` are distinct. Finding such a collision requires breaking the
collision resistance of BLAKE3, which provides `2^{128}` bits of security
against birthday attacks on 256-bit output (and `2^{256}` against targeted
second-preimage attacks).

The verification is performed at two points: when pages are fetched from the
remote (Algorithm 4, before storage) and when pages are read from local
storage (Algorithm 3, before returning to the caller). This ensures detection
regardless of whether corruption occurs in transit or at rest. `\square`

### 5.2 Full-Commit Verification

**Theorem 2.** *If a client holds the authentic `CommitHash` for a commit, and
has all pages for that commit, then recomputing the hash from those pages
detects any modification to any page, the page ordering, the page count, the
log identity, or the LSN.*

*Proof.* The `CommitHash` is computed as:

```
CommitHash = H(metadata || MerkleRoot(N(i_1, H(i_1 || p_1)), ..., N(i_n, H(i_n || p_n))))

N(i, l) = H("graft.merkle.node.v1" || i || l)
```

where `metadata` encodes the `LogId`, `LSN`, volume `PageCount`, and commit
`PageCount`.

We consider each type of modification:

**(a) Page modification.** If page `p_j` is replaced with `p'_j != p_j`,
the leaf hash `H(i_j || p'_j) != H(i_j || p_j)` with overwhelming
probability (collision resistance). This changes the Merkle root, which
changes the `CommitHash`.

**(b) Page reordering.** The `CommitHashBuilder` enforces strictly ascending
`PageIdx` order. Attempting to reorder pages would change the leaf sequence
in the Merkle tree, changing the root. Even if two pages have identical
content, their leaf hashes differ due to the `PageIdx` prefix (domain
separation).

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
requires a second-preimage attack on BLAKE3, which succeeds with probability
at most `2^{-248}` (accounting for the fixed prefix byte). `\square`

The theorem assumes an independently trusted hash. A previously stored
commit provides a local baseline for that LSN. Hash verification alone
cannot identify the author of a previously unseen commit.

### 5.3 Anti-Stripping Defense

A remote cannot remove leaves from a page-bearing commit and pass fetch
once the client requires hashes at that LSN. The requirement comes from
strict configuration, an already stored boundary, or evidence in the current
fetch. On first observation a remote can omit both the leaves and the flag
if strict mode is disabled. Even in strict mode it can supply a different
self-consistent, previously unseen commit.

### 5.4 Domain Separation

**Theorem 4.** *For a fixed leaf index, an attacker cannot substitute the page at index `i` with the
page from index `j != i` without detection, even if the pages have different
contents.*

*Proof.* The leaf hash at index `i` is `H(i || p_i)` and the leaf hash at
index `j` is `H(j || p_j)`. To perform an index-swap attack, the attacker
would need the page `p_j` to satisfy `H(i || p_j) = H(i || p_i)`, which
is a second-preimage attack, or `H(i || p_j) = H(j || p_j)`, which requires
finding a value that hashes identically under two different prefixes. Both
require breaking the preimage resistance of BLAKE3.

The domain separation prefix is a fixed-width 4-byte big-endian encoding of
the `PageIdx`. The fixed width is critical: if the prefix were variable-width,
an attacker might find inputs where the boundary between prefix and page data
is ambiguous. With a fixed 4-byte prefix and a fixed 4096-byte page, the
total hash input is always exactly 4100 bytes, and the prefix-data boundary
is unambiguous. `\square`

### 5.5 Trust Boundary Monotonicity

The stored boundary is the earliest observed LSN for a log. Accepting a later
commit cannot move it to a later LSN. Validation uses the local state under
the storage write lock and commits the batch only after all checks succeed.

---

## 6. Performance Analysis

### 6.1 Hash Computation Overhead

BLAKE3 is designed for high throughput, leveraging SIMD instructions and a
tree-structured internal hash mode. On modern x86-64 hardware with AVX-512
support, BLAKE3 achieves throughput exceeding 1 GB/s on a single core for
large inputs [2].

For Graft's use case, the relevant benchmark is hashing a 4100-byte input
(4-byte `PageIdx` prefix + 4096-byte page):

| Operation | Input Size | Expected Latency |
|-----------|-----------|-------------------|
| Leaf hash computation | 4100 bytes | ~1 us |
| Index-bound node (per page) | 56 bytes | well under 1 us |
| Merkle root (100 pages) | 100 x 32 bytes | ~3 us |
| Merkle root (10,000 pages) | 10,000 x 32 bytes | ~50 us |

The node hash (20-byte domain string, 4-byte `PageIdx`, 32-byte leaf hash)
adds one BLAKE3 call per page at push and again when fetch rebuilds the root.
It is not on the read path. The Merkle root rows exclude it.

The per-page leaf hash computation of approximately 1 us is the dominant
verification cost on the read path, as it is performed on every page read.
This is negligible compared to typical SSD read latencies (50--100 us) or
network fetch latencies (1--100 ms).

### 6.2 Storage Overhead

The `LeafHashIndex` adds 36 bytes per page to each `Commit` record:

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

The overhead is a constant 0.88% of the page data size, independent of the
number of pages. This is because each 4096-byte page incurs exactly 36 bytes
of verification metadata, yielding a ratio of `36 / 4096 = 0.879%`.

The `CommitHash` itself is 32 bytes per commit (not per page), which is
negligible.

### 6.3 Read-Path Overhead

Each page read incurs the following verification overhead:

1. **Binary search** in the `LeafHashIndex`: `O(log n)` comparisons over
   4-byte keys, where `n` is the number of pages in the commit. For a commit
   with 10,000 pages, this is approximately 14 comparisons over a contiguous
   byte buffer, which is highly cache-friendly.

2. **One BLAKE3 hash** computation over 4100 bytes: approximately 1 us.

3. **One 32-byte comparison**: negligible.

The total read-path overhead is dominated by the BLAKE3 computation and is
approximately 1 us per page read. This is well within the noise floor of
typical database operations, where page reads involve at minimum a B-tree
traversal and often a disk or network I/O operation.

### 6.4 Network Overhead

A critical design property is that per-page verification requires **no
additional network round-trips**. The `LeafHashIndex` is embedded in the
`Commit` record, which is fetched as part of the metadata synchronization
that occurs before any page reads. When a page is subsequently fetched on
demand, its leaf hash is already available locally in the commit metadata.

This is in contrast to designs that store verification data separately from
commit metadata, which would require an additional fetch for the verification
data before any page can be verified.

### 6.5 Merkle Proof Size

For Merkle inclusion proofs, the proof size is `O(log n)` hashes, where `n`
is the total number of leaves (pages) in the commit:

| Total Pages | Proof Hashes (1 page) | Proof Size |
|-------------|----------------------|------------|
| 10 | 4 | ~140 bytes |
| 1,000 | 10 | ~340 bytes |
| 100,000 | 17 | ~564 bytes |
| 1,000,000 | 20 | ~660 bytes |

Each proof hash is 32 bytes, plus a fixed overhead of 12 bytes for the header
(total_leaves, num_positions) and 8 bytes per proven page (position +
page_index). The proof size grows logarithmically with the total number of
pages, making it practical even for very large commits.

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

Signed commits and independently pinned log heads are future work.
Other options include integration with an external transparency
log or gossip protocol that would allow fresh clients to verify that they
are seeing the same log state as other clients, similar to Certificate
Transparency's approach.

### 7.3 Fixed Page Size

The current construction assumes a fixed 4096-byte page size, which is
standard for SQLite and most modern file systems. If Graft were extended
to support variable page sizes, the domain separation scheme would need
to be updated to include the page size in the hash input, preventing an
attacker from exploiting ambiguity at the `PageIdx`--page-data boundary.

### 7.4 Commit Chain Verification

The current construction verifies individual commits independently. It does
not chain commit hashes (e.g., including the previous commit's hash in the
next commit's metadata), so there is no mechanism to detect commit deletion
or reordering within the log. The log's monotonic LSN ordering provides some
protection, but a hash-chained commit structure would provide stronger
guarantees. This is a natural extension of the current architecture.

### 7.5 Multi-Party Verification

The current system is designed for single-client verification: the client
verifies data it receives from the remote. In a multi-client setting, there
is no mechanism for clients to verify that they are seeing the same log state.
A malicious remote could present different views to different clients (an
equivocation attack). Extending the system with gossiped signed tree heads,
similar to Certificate Transparency, would address this gap.

---

## 8. Conclusion

We have presented a three-layer Merkle verification system for Graft that
provides per-page integrity verification for lazy-replicated SQLite databases.
The construction addresses the fundamental challenge of verifying individual
pages fetched from untrusted remote storage when the client does not possess
the complete dataset.

Layer 1 (per-page leaf hashes) provides immediate, constant-time verification
on every page read, detecting both storage-level corruption and transport-level
tampering with approximately 1 us of overhead per page. Layer 2 (Merkle tree
binding) connects the leaf index to a single `CommitHash` and supports
inclusion proofs. Layer 3 enforces a durable per-log boundary for the
client. Subsequent fetches preserve commits already stored at each LSN.

The system adds 36 bytes of storage overhead per page (0.88% of page data),
requires no additional network round-trips, and allows legacy commits below
the boundary in the default configuration. The construction has been implemented
and deployed in the Graft storage engine, providing integrity guarantees for
lazy-replicated SQLite databases at the edge.

---

## References

[1] Graft: Transactional storage engine for efficient data synchronization
at the edge. https://github.com/orbitinghail/graft

[2] J. O'Connor, J.-P. Aumasson, S. Neves, and Z. Wilcox-O'Hearn.
"BLAKE3: One function, fast everywhere." 2020.
https://github.com/BLAKE3-team/BLAKE3-specs/blob/master/blake3.pdf

[3] R. C. Merkle. "A Certified Digital Signature." In *Advances in
Cryptology --- CRYPTO '89*, Lecture Notes in Computer Science, vol. 435,
pp. 218--238. Springer, 1989.

[4] R. Tamassia. "Authenticated Data Structures." In *Algorithms --- ESA
2003*, Lecture Notes in Computer Science, vol. 2832, pp. 2--5. Springer, 2003.

[5] C. Papamanthou, R. Tamassia, and N. Triandopoulos. "Authenticated Hash
Tables." In *Proceedings of the 15th ACM Conference on Computer and
Communications Security (CCS '08)*, pp. 437--448. ACM, 2008.

[6] B. Laurie, A. Langley, and E. Kasper. "Certificate Transparency."
RFC 6962, Internet Engineering Task Force, June 2013.

[7] J. Li, M. Krohn, D. Mazieres, and D. Shasha. "Secure Untrusted Data
Repository (SUNDR)." In *Proceedings of the 6th Symposium on Operating
Systems Design and Implementation (OSDI '04)*, pp. 121--136. USENIX, 2004.

[8] M. S. Melara, A. Blankstein, J. Bonneau, E. W. Felten, and M. J.
Freedman. "CONIKS: Bringing Key Transparency to End Users." In *Proceedings
of the 24th USENIX Security Symposium*, pp. 383--398. USENIX, 2015.

[9] Google. "Key Transparency." https://github.com/google/keytransparency

[10] rs-merkle: A Rust library for computing Merkle trees and proofs.
https://github.com/antouhou/rs-merkle

---

*Appendix A: Notation Summary*

| Symbol | Description |
|--------|-------------|
| `H(x)` | BLAKE3 hash of input `x` |
| `\|\|` | Byte concatenation |
| `PageIdx` | 32-bit unsigned page index |
| `Page` | 4096-byte page data |
| `LSN` | Log Sequence Number (monotonically increasing) |
| `LogId` | 128-bit log identifier |
| `VolumeId` | 128-bit volume identifier |
| `CommitHash` | 32-byte commit identifier (1-byte prefix + 31-byte hash) |
| `LeafHashIndex` | Sorted array of `(PageIdx, H(PageIdx \|\| Page))` entries |
| `N(i, l)` | Index-bound Merkle node `H("graft.merkle.node.v1" \|\| i \|\| l)` |
| `n` | Number of pages in a commit |
| `2^{k}` | Two raised to the power `k` |
