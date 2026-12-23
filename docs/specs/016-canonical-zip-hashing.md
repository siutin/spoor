# Spec 016: canonical content hashing for zip-container formats

## Problem (observed in production)

Google Drive regenerates zip-container documents on every export: the same
untouched `design-draft(2).docx` (identical mtime, never edited) had
different bytes AND different sizes (221911 vs 222065) in two same-day
exports. docx/xlsx/pptx/odt are zip archives; recompression and metadata
rewriting change the byte stream while the logical content is identical.
Byte-level hashing therefore fabricates MODIFY events in every scan window,
polluting attribution, move detection and similarity noise floor.

## Design: canonical stream reconstruction

For any file whose bytes are a valid zip archive (PK\x03\x04 magic, central
directory parses), content identity is defined over a **canonical stream**
instead of the raw bytes:

```
for each member, sorted by (name, index-of-occurrence):
    write u64le(len(name)) ++ name bytes
    write u64le(len(decompressed content)) ++ decompressed content bytes
```

- The canonical stream is fed through the **existing** FastCDC chunking and
  hashing pipeline unchanged — chunking, similarity scoring, moved_modified
  detection all keep working on canonical bytes exactly as they do on raw
  bytes today. This is the core decision: no parallel member-map machinery.
- Depth 1 only: members that are themselves zips contribute their
  decompressed bytes as opaque content; no recursion.
- Encryption, unsupported compression method, corrupt member, or a zip bomb
  guard trip (decompressed total > 1 GiB or ratio > 100:1 over compressed
  input) ⇒ fall back to raw-byte hashing for that file. Never fail a scan
  over one file.
- Applies to ALL zip-magic files regardless of extension — canonical identity
  is a valid equivalence relation everywhere, and uniform application avoids
  extension guessing. (docx/xlsx/pptx/odt/jar/zip all benefit.)

## Hash namespacing and ledger compatibility

- Canonical hashes are algo-tagged `cz1:<hex>`; raw hashes remain
  `b3:<hex>` (retro-fit the tag onto existing untagged hashes at read time —
  treat untagged as b3). Equality across tags is always false. The tag is
  part of the hash string everywhere it is persisted (entries, events,
  checkpoints, manifests).
- Consequence: upgrading changes office-file hashes, so pre/post-upgrade
  windows cannot compare those files — they show one MODIFY wave (or worse,
  move-detection degradation) at the boundary. This is accepted and
  documented; the remedy for ledgers built from replayable sources (zips) is
  a rebuild, which the owner can do for example-vault — out of scope for this
  spec, but the migration note must appear in the user guide.
Note: the implementation has no mtime/size fast path — scan rehashes
everything (locked decision #4). The upgrade wave is still once per file:
after the first post-upgrade scan the cz1 hash is what the ledger records,
so subsequent scans compare equal. Harmless but slower on huge trees.

## Size/cost guardrails

- Canonicalization is attempted only for files ≤ 512 MiB compressed
  (configurable `canonical_max_size` in config.toml); larger zip-magic files
  hash as raw bytes. Rationale: CPU cost of decompressing huge archives every
  ingest, and large backups (backup zip ~100MB+) rarely need move similarity.
- Decompression is streamed; canonical stream never materializes in memory —
  it feeds the chunker incrementally.

## Invariants

- Ledger schema unchanged (hash column is already TEXT).
- Non-zip files completely unaffected — byte-identical behavior to today.
- Foreign-archive ingestion uses canonical hashing too, so zip-vs-tree and
  zip-vs-zip compares are consistent with scans.
- Manifest format gains only the algo tag inside hash strings; no structural
  change.

## Acceptance tests

1. Build a docx-like zip in memory; write it twice with different compression
   levels and different zip metadata ⇒ identical canonical hash, identical
   chunking; a scan across the rewrite shows UNCHANGED.
2. Same but with one member's content edited ⇒ canonical hashes differ;
   similarity remains high (move+edit still detectable).
3. Production regression: extract the two same-day exports of
   design-draft(2).docx (bytes differ) ⇒ identical canonical hash.
4. Zip bomb / ratio guard: crafted tiny zip expanding past the cap ⇒ raw
   fallback, scan succeeds.
5. Encrypted or corrupt zip ⇒ raw fallback.
6. Nested zip: outer canonicalizes depth-1, inner bytes opaque.
7. Large-file boundary: zip-magic file above canonical_max_size ⇒ raw b3.
8. Upgrade wave: ledger scanned pre-upgrade shows exactly one MODIFY per
   office file on first post-upgrade scan, none on the second.
9. Tag isolation: cz1 hash never equals b3 hash of same bytes in pairing.
