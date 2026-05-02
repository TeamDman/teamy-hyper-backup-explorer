# Chunk Resolution Findings 2026-05-02

This note captures the current state of the Hyper Backup extraction investigation after adding descriptor-provenance output to the debug probe.

## Scope

The immediate question was whether the remaining preview failures came from:

- choosing the wrong descriptor-resolution path,
- decoding the right chunk bytes without a required transform, or
- accepting weak descriptor heuristics as if they were trustworthy payload references.

The probing work in this round focused on real files from the live backup at `J:\nas-ds418j_1.hbk` and used `examples/debug_sany4234.rs` to inspect first-level and second-level descriptor bytes alongside the resolved bucket payload head.

## Probe Capability Added

The debug example now prints:

- the `chunk_ref`,
- the raw first-level descriptor bytes,
- the raw second-level descriptor bytes when an auxiliary indirection is followed,
- the parser branch that resolved the chunk, and
- the resolved bucket segment, bucket id, chunk sizes, flags, and payload head.

This is backed by `explain_chunk_ref_resolution()` in `src/hyper/index.rs`.

## Verified Findings

### 1. Working JPEGs resolve through `second.segmented_aux_direct`

Known-good file:

- `/photo/pool-beaverCres-20191227/SANY4234.JPG`

Observed behavior:

- first-level descriptor is an indirect auxiliary pointer,
- second-level descriptor resolves through `second.segmented_aux_direct`,
- the resolved chunk has `flags=0x00`, and
- the first payload bytes start with a JPEG SOI and Exif header.

Representative result:

```text
resolved_by=second.segmented_aux_direct bucket=1/1283 bucket_off=0x1ABC242 chunk_size=9738 original_size=9738 flags=0x00
head=FF-D8-FF-E1-3E-45-45-78-69-66-00-00-49-49-2A-00
```

Implication:

- the healthy path is not speculative; we now have a concrete branch and descriptor shape for at least one working JPEG family.

### 2. Samsung preview failures currently resolve through `second.layout_e`

Known-bad file:

- `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg`

Observed behavior:

- first-level descriptor is again an indirect auxiliary pointer,
- second-level descriptor resolves through `second.layout_e`,
- the resolved chunks have `flags=0x01`,
- `chunk_size == original_size`, and
- the first chunk payload is opaque binary data with no JPEG signature present.

Representative result:

```text
resolved_by=second.layout_e bucket=0/49 bucket_off=0x1761CE chunk_size=8859 original_size=8859 flags=0x01
head=6B-2F-77-BE-FB-DD-F6-33-CF-B5-B9-DE-E0-8E-01-77
```

Additional checks:

- scanning the resolved first chunk found no `FF-D8-FF`, `Exif`, or `JFIF` marker,
- testing a packed `(segment,bucket)` reinterpretation of the adjacent `0x19 0x31` bytes did not yield a plausible JPEG-starting payload,
- common decompression probes (`zlib`, `gzip`, `bz2`, `lzma`) did not decode the chunk into recognizable image data.

Implication:

- `second.layout_e` is still not trustworthy enough to treat as direct payload resolution for these files.
- either the layout is being decoded incorrectly, or `flags=0x01` implies a transform that is not a trivial standard decompressor.

### 3. Some preview failures do not use `layout_e` at all and instead fall through to `second.scan`

Known-bad file:

- `/photo/pool-beaverCres-20191227/master-stitched-justpool-cleanup-step3-tarpless.jpg`

Observed behavior:

- the second-level descriptor did not resolve through the stronger known layouts,
- the current code fell through to the generic byte scan,
- `second.scan` produced bucket-0 offset-0 style candidates with tiny chunk payloads and large original sizes.

Representative result:

```text
resolved_by=second.scan bucket=0/184 bucket_off=0x0 chunk_size=256 original_size=8192 flags=0x4D
head=EF-7C-A2-3D-56-A7-5C-FE-55-98-4F-B8-97-62-95-EB
```

Follow-on refs from the same file showed similar patterns:

- `chunk_size=256`,
- `original_size=8192`, and
- varying nonzero flags such as `0xAF`, `0x8F`, `0xEE`, `0xFC`.

Implication:

- the generic byte-scan fallback is too permissive to be considered a safe direct-payload resolver.
- for this file family, it is almost certainly manufacturing plausible-looking bucket hits from unrelated descriptor bytes.

## What Was Ruled Out

- The problem is not simply `resolve_chunk_ref()` vs `resolve_aux_chunk_ref()` choosing different data for the same early refs in the tested files; the debug output showed identical resolutions for the compared cases.
- The problem is not limited to `chunk_size != original_size`; Samsung failures already mis-resolve while `chunk_size == original_size`.
- The currently tested broken Samsung chunk does not look like a simple shifted JPEG stream.

## Current Interpretation

The failures now split into at least two categories:

1. `second.layout_e` resolves equal-sized opaque chunks with `flags=0x01`.
2. `second.scan` resolves obviously weak candidates that look like transformed or completely unrelated data.

That means the remaining bug is broader than a single `flags` check in extraction.

The strongest immediate conclusion is:

- `second.segmented_aux_direct` is a known-good direct-payload path,
- `second.scan` is not currently safe to trust as a direct-payload path, and
- `second.layout_e` needs stronger structural validation before it should be treated as equivalent to the known-good direct layout.

## Recommended Next Steps

1. Tighten or temporarily disable `second.scan` as a payload-resolution fallback unless the candidate passes stronger structural checks.
2. Rework `parse_aux_second_level_layout_e()` so it only accepts descriptor shapes backed by stronger observed invariants.
3. Continue sampling failing files by provenance branch, not just by flag value, because `layout_e` and `scan` are already diverging failure modes.
4. Only return to chunk-transform implementation after the parser stops accepting obviously weak direct-payload candidates.

## Commands Used For The Key Checks

```powershell
cargo run --example debug_sany4234 -- "/photo/pool-beaverCres-20191227/SANY4234.JPG"
cargo run --example debug_sany4234 -- "/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg"
cargo run --example debug_sany4234 -- "/photo/pool-beaverCres-20191227/master-stitched-justpool-cleanup-step3-tarpless.jpg"
```

These results are the basis for the conclusions above.