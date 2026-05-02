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

## Addendum: `0x99` File Chunk Records And `layout_d` Failures

After the initial findings above, two concrete UI preview failures were traced further using the live backup and the same debug probe.

### 4. Some files use file chunk record kind `0x00000099`, not `0x00000089`

Known-bad file:

- `/mariabackups/historian/Phillips/Items/00/anslasvegaspics_004(rev 0).jpg`

Observed behavior before the parser change:

- `read_file_chunk_record()` stopped immediately with:

```text
Unsupported file chunk record kind 0x00000099
```

Observed behavior after accepting `0x99` as a sibling file-chunk record variant:

- the file-chunk record parsed successfully,
- chunk refs resolved through `second.layout_d`, and
- the resolved first chunk still produced opaque binary data rather than a JPEG header.

Representative result:

```text
resolved_by=second.layout_d bucket=0/24 bucket_off=0x2FEE4D3 chunk_size=8182 original_size=8182 flags=0x6A
head=BC-9A-E0-04-A9-F0-52-78-54-E3-73-0E-7D-A3-AA-56
```

Implication:

- `0x99` is not itself the root cause of the unreadable preview bytes.
- it is a real file-chunk record variant that needs to be accepted, but the payload still lands in the same unresolved transformed-chunk family as other failing files.

### 5. `layout_d` also resolves equal-sized opaque chunks with nonzero flags

Known-bad file:

- `/mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg`

Observed behavior:

- the file-chunk record was already parseable,
- the early chunk refs resolved through `second.layout_d`,
- the resolved chunks had `chunk_size == original_size`, but
- the chunk flags were nonzero (`0x2A` in the sampled file), and
- the first payload bytes were opaque binary data with no JPEG signature.

Representative result from the earlier incorrect segment-0 resolution:

```text
resolved_by=second.layout_d bucket=0/20 bucket_off=0x1D2FD42 chunk_size=7534 original_size=7534 flags=0x2A
head=66-A0-31-C6-8C-31-BD-18-DB-E6-92-F6-13-A3-B3-BD
```

Corrected result after preserving the leading segment id in `layout_d`:

```text
resolved_by=second.layout_d bucket=1/20 bucket_off=0x1DB7FEF chunk_size=7180 original_size=7180 flags=0x2A
head=A5-AE-AB-9D-9A-9E-A2-AB-B0-AA-9D-98-9A-A5-B1-B3
```

Observed behavior for the `0x99` example after the parser change:

- it also resolved through `second.layout_d`,
- it also had `chunk_size == original_size`, and
- it also carried a nonzero flag (`0x6A`) with opaque payload bytes.

Implication:

- the existing extraction guard of `chunk_size == original_size` was too weak.
- nonzero flags can still indicate a transformed payload family even when the stored and original sizes are equal.
- `layout_d` is now another observed branch that must not be treated as direct raw payload unless its flag family is understood.

### 6. `layout_d` uses 32-byte bucket index entries, not the legacy 28-byte shape

The corrected live `layout_d` path was probed directly against the bucket index files.

Validated observations on the burst JPG (`flags=0x2A`):

- the second-level `layout_d` descriptor points at `bucket_index_offset` values that advance by `0x20`,
- reading 32 bytes at those offsets yields stable records,
- the next `+0x20` record head exactly matches the next chunk's `(chunk_size, bucket_offset, original_size)`, and
- forcing a 28-byte interpretation truncates real per-record data.

Representative first record:

```text
index_record32=00-00-1C-0C-01-DB-7F-EF-00-00-1C-0C-C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6-51-24-B9-1D
next_record_head=00-00-1C-E2-01-DB-9B-FB-00-00-1C-E2
```

This splits naturally as:

- bytes `0..12`: `chunk_size`, `bucket_offset`, `original_size`,
- bytes `12..28`: 16-byte checksum field,
- bytes `28..32`: trailing `u32` field.

Implication:

- `layout_d` is not a minor variant of the legacy pool-index entry shape.
- the resolver must preserve a distinct 32-byte entry layout for this branch.

### 7. The 16-byte `layout_d` checksum field is the MD5 of the stored transformed bytes

For both the `0x2A` and `0x6A` live files, the 16-byte field in the 32-byte `layout_d` record exactly matched the MD5 of the stored bucket payload bytes.

Representative result from the corrected `0x2A` file:

```text
raw_md5=C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6
stored_md5=C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6
raw_md5_matches_stored=true
```

Representative result from the `0x6A` file:

```text
raw_md5=7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF
stored_md5=7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF
raw_md5_matches_stored=true
```

Implication:

- candidate manifests are still the plaintext-facing metadata source,
- `layout_d` bucket records carry integrity metadata for the stored transformed bytes,
- the extractor should not expect the bucket-record checksum to match candidate-manifest MD5 values on this family.

### 8. The trailing `u32` in `layout_d` is real, but not one of the obvious common checksums

The trailing `u32` field is present on consecutive 32-byte `layout_d` records for both sampled files.

The following hypotheses were directly falsified on the corrected `0x2A` bytes:

- candidate plaintext CRC32,
- stored-byte CRC32,
- stored-byte CRC32C,
- stored-byte Adler-32.

Representative result:

```text
raw_crc32=0xE5C17711 raw_crc32c=0xD5268E33 raw_adler32=0x39779278 extra_u32=0x5124B91D
```

Implication:

- the trailer is not padding,
- but it also does not currently look like ordinary integrity metadata for the stored chunk bytes,
- so it remains a plausible transform-family field.

### 9. The same `layout_d` 32-byte semantics hold for both `0x2A` and `0x6A`

The sibling `0x6A` file `/mariabackups/historian/Phillips/Items/00/anslasvegaspics_004(rev 0).jpg` resolves through the same corrected `layout_d` path and shows the same bucket-record structure:

- segment `1`, not `0`,
- 32-byte index records,
- stored-byte MD5 in bytes `12..28`,
- a nontrivial trailing `u32` field.

Representative result:

```text
resolved_by=second.layout_d bucket=1/24 bucket_off=0x3049829 chunk_size=8786 original_size=8786 flags=0x6A
index_record32=00-00-22-52-03-04-98-29-00-00-22-52-7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF-1C-8C-F1-E6
```

Implication:

- the observed 32-byte record semantics are a property of the `layout_d` transformed family, not a one-off quirk of the burst JPG.
- `0x2A` and `0x6A` are best treated as sibling transform families over the same corrected on-disk structure until proven otherwise.

### 10. Short-term extractor change

To stop the UI from reporting misleading JPEG-decoder errors for these files, extraction now rejects nonzero chunk flags before attempting to treat the bytes as raw file content.

That means affected previews now fail with explicit transformed-chunk errors such as:

```text
Unsupported transformed chunk in /mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg: chunk_size=7534 original_size=7534 flags=0x2A
```

and:

```text
Unsupported transformed chunk in /mariabackups/historian/Phillips/Items/00/anslasvegaspics_004(rev 0).jpg: chunk_size=8182 original_size=8182 flags=0x6A
```

This is not the final extraction fix. It only moves the failure to the correct boundary and prevents the preview layer from pretending the extracted bytes are ordinary JPEG data.

### 11. Encrypted-backup key lookup is not available on this sample

On the live backup under `J:\nas-ds418j_1.hbk`:

- `_Syno_TaskConfig` reports `enable_data_encrypt=false`,
- `data_compress_type=0`, and
- `Pool\vkey.db` exists but is effectively empty.

Implication:

- the old public `AES-CBC decrypt -> LZ4 decompress` reference path is not directly usable on this sample,
- so the remaining `layout_d` work cannot currently assume that `vkey.db`-driven decryption is available.

## Updated Interpretation

The current failing families now split into at least four buckets:

1. `second.segmented_aux_direct` with `flags=0x00` and recognizable payload bytes.
2. `second.layout_e` with equal-sized opaque chunks and `flags=0x01`.
3. `second.layout_d` with equal-sized opaque chunks and nonzero flags such as `0x2A` and `0x6A`.
4. `second.scan` weak fallback candidates that look implausible as real payloads.

The strongest updated conclusion is:

- `chunk_size == original_size` is not sufficient evidence that a chunk is raw payload,
- nonzero flags must currently be treated as a transformed or otherwise unsupported family,
- `0x99` file-chunk records are real and should be parsed, and
- `layout_d` now has a validated 32-byte bucket-record structure with stored-byte MD5 metadata, and
- the remaining extraction work now clearly includes both alternate file-chunk record families and transformed chunk handling.

## Updated Recommended Next Steps

1. Thread the validated `layout_d` 32-byte entry structure through any remaining resolver or diagnostics code so this family is never silently truncated back to 28 bytes.
2. Investigate whether the unknown trailing `u32` in `layout_d` participates in transform decoding rather than integrity checking.
3. Treat `0x2A` and `0x6A` as sibling transformed families over the same corrected `layout_d` structure and compare their raw-byte behavior before adding new decode attempts.
4. Continue treating `second.scan` as untrusted until stronger structural checks exist.