# 003 — Snapshot Bundle & `manifest.json` Format

## Bundle layout

A stamped snapshot is a `.tar.zst` (default) or `.zip` archive:

```
manifest.json          <- always at archive root, always first member in tar
<tree contents...>     <- relative paths exactly as under root
```

The manifest is the contract. The contents are optional (`cairn stamp --manifest-only` produces a bare `manifest.json` file, no archive) — sufficient for compare, insufficient for restore.

## `manifest.json`

```json
{
  "format": "cairn-manifest",
  "version": 1,
  "tool": { "name": "cairn", "version": "0.1.0" },
  "created_at": "2026-12-19T08:00:00Z",
  "hash_algo": "blake3",
  "cdc": { "algo": "fastcdc", "tiers": [
    { "max_file_size": 1048575,  "min": 512,   "avg": 2048,  "max": 8192 },
    { "max_file_size": null,     "min": 16384, "avg": 65536, "max": 262144 }
  ] },
  "root": { "label": "photos-archive", "note": null },
  "entries": [
    {
      "path": "2023/taiwan/IMG_2041.jpg",
      "type": "file",
      "hash": "a1b2...",
      "size": 4821103,
      "mode": 420,
      "mtime": 1690000000.123456789,
      "xattrs": { "user.checksum": "..." },
      "chunks": [ { "hash": "c3d4...", "len": 65536 } ]
    },
    {
      "path": "2023/taiwan",
      "type": "dir",
      "mode": 493,
      "mtime": 1690000000.0
    },
    {
      "path": "latest.jpg",
      "type": "symlink",
      "link_target": "2023/taiwan/IMG_2041.jpg",
      "mtime": 1690000000.0
    },
    {
      "path": "copy-of-img.jpg",
      "type": "hardlink",
      "hash": "a1b2...",
      "size": 4821103,
      "mode": 420,
      "mtime": 1690000000.123456789
    }
  ]
}
```

Field rules:

- `entries` is sorted by `path` bytewise — manifests are deterministic and diffable as text.
- `mode` is decimal unix permission bits (420 = 0644). `uid`/`gid` **are included** (owner decision: single-operator workflows dominate; consumers on foreign machines may ignore them). Reconcile applies ownership only when running as root / matching user, otherwise skips with a note.
- `chunks` included for **all files** by default — tiered CDC keeps the cost small (a 50 KiB file yields ~25 chunks ≈ 1 KB of JSON; tiny files are single-chunk and free). `--no-chunks` strips them for minimal manifests. Required on at least one side for move+edit similarity; compare degrades gracefully to exact-only matching when absent. Chunking is a pure function of (content, tier table) — tiers are selected by file size, so identical content always chunks identically on both sides without per-entry parameter records.
- `hardlink` entries carry hash/size but no inode — inode identity does not survive archive extraction; on ingest, hardlink rows are re-linked by matching `(hash,size)` groups *within the same manifest*.
- `symlink.link_target` is verbatim; dangling links are legal.
- Unknown top-level keys must be ignored (forward compatibility); unknown `format`/`version` is a hard error.

## Foreign / untagged archive ingestion

When a source archive has no `manifest.json` at its root:

1. Contents are extracted (or streamed) into a content cache under `~/.cache/cairn/ingest/<archive-hash>/`.
2. Every entry is hashed and chunked exactly as a live scan would.
3. A synthetic manifest is built in memory, marked `"synthetic": true` with `"source_archive": "<original filename>"`.
4. Compare proceeds identically. `verify` is meaningless for synthetic manifests (nothing to verify against) and reports as such.

Same path for disk images (Phase 2 stretch): mounted read-only by the user, passed as a directory source — cairn never mounts anything itself.

## Determinism requirement

`stamp` of the same tree state must produce a byte-identical `manifest.json` (sorted entries, fixed key order, no timestamps inside entries — `created_at` excepted, which is the only non-deterministic field). Archive members are written sorted with normalized tar metadata (mtime 0, uid/gid 0) so identical trees yield identical archives **except** `created_at` in the embedded manifest.
