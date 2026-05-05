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

### 12. Some `candidate_chunk` rows are short non-record blobs and must be ignored

The file `/photo/2009-cp-queens-2b-reviewed/dscf1758.jpg` initially failed before chunk resolution with:

```text
Candidate chunk manifest 2241371 has 12 bytes, which is not divisible by 40
```

Direct inspection of the live database showed that `cand_id=2241371` is not a chunk-record manifest at all:

```text
(2241371, 12, '46494C45000000000001A71B')
```

That blob begins with `FILE` and is only 12 bytes long.

Validated behavior after changing the loader to ignore short non-record blobs:

- the file now loads with `candidate_manifest=NONE`,
- the debug path resolves it through `first.segmented_aux_direct`, and
- the real copy path succeeds end-to-end.

Representative result:

```text
Copied /photo/2009-cp-queens-2b-reviewed/dscf1758.jpg to C:\temp\teamy-hyper-copy-check\dscf1758.jpg
```

Implication:

- not every `candidate_chunk.cand_chunks` blob is a 40-byte repeated manifest,
- short blobs should be treated as unusable candidate metadata rather than fatal parse errors.

### 13. `layout_e` also carried a real segment id that the parser was dropping

The Samsung file `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_185133.jpg` was re-probed after the `layout_d` fix.

Earlier observed behavior on the stale `layout_e` parser:

```text
resolved_by=second.layout_e bucket=0/11 bucket_off=0x294102A chunk_size=7949 original_size=7949 flags=0x01
head=79-76-34-0A-B4-CD-B1-9B-BD-97-80-43-9D-0C-DC-C5
```

The second-level descriptor bytes for that chunk were:

```text
second_level=00-00-00-00-00-00-00-00-00-00-00-01-DF-C0-98-32-00-00-00-15-0B-00-02-91-60-00-00-00-00
```

The previously ignored bytes `16..19` (`0x00000015`) turned out to be a real bucket segment id, analogous to the earlier `layout_d` bug.

Validated behavior after preserving that segment id in `layout_e`:

```text
resolved_by=second.layout_e bucket=21/11 bucket_off=0x28F835E chunk_size=7471 original_size=7471 flags=0x01
head=2C-09-91-4D-28-3D-05-38-90-7E-DF-9F-E7-D0-37-B5
```

This was confirmed both by a focused nonzero-segment test and by the real `open`/`copy` path, whose error changed from the old segment-0 chunk to the corrected segment-21 chunk:

```text
Unsupported transformed chunk in /photo/2021-pics-from-marias-samsung-S21-phone/20210802_185133.jpg: chunk_size=7471 original_size=7471 flags=0x01; decrypt/decompress support for flagged chunks is not implemented yet
no supported LZ4 framing matched the raw chunk bytes
```

Additional checks on the corrected segment-21 bytes:

- candidate metadata is present and aligned,
- common decompression probes on the first corrected chunk still fail (`zlib`, `gzip`, `bz2`, `lzma`),
- the same common decompressor sweep on the first three corrected chunks concatenated in order also fails,
- adding plain raw-block LZ4 support to the extractor was valid and covered by unit tests, but the live Samsung file still fails on the corrected `segment 21` bytes,
- direct byte-remap probes against the first corrected chunk also miss the candidate MD5 (`xor`, `sub`, `add`, cumulative variants),
- `add`-remap plus the existing LZ4 probe family also produced no candidate-MD5 match,
- the first corrected chunk head contains no common framing signatures at small offsets (`LZ4 frame`, `zstd`, `gzip`, `zlib`, `bz2`, `xz`),
- the first corrected chunk has all 256 byte values present with measured entropy `7.954771` bits/byte,
- the corrected bytes still contain no obvious `FF-D8-FF`, `JFIF`, or `Exif` signatures.

Cross-check on a second Samsung `layout_e` / `flags=0x01` file:

- `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg` also resolves through corrected `second.layout_e`, but to `bucket=25/49 bucket_off=0x175BF0 chunk_size=7646 original_size=7646 flags=0x01`,
- its candidate metadata is also aligned (`cand_id=2237115`, first logical size `7755`),
- its first corrected chunk is materially less random than `20210802_185133.jpg`: `213` unique byte values, entropy `7.027426` bits/byte, and frequent `0xFE`/`0xFD` marker bytes,
- representative head bytes are highly structured rather than opaque noise:

```text
8B-8C-8C-8A-FE-89-01-8A-8A-FE-8B-55-8E-90-91-93
```

- direct non-LZ4 remap probes on that structured first chunk also miss the candidate MD5 (`xor`, `add`, `sub`, cumulative variants),
- several explicit marker-expansion hypotheses also miss (`repeat next`, `repeat previous`, simple monotonic runs, previous-byte-plus-delta variants),
- across the first 13 resolved chunks of this same file, `candidate.logical_size - raw_chunk_len` varies in both directions (for example `+109`, `+2319`, `-489`, `-2022`, `+1249`, `-366`),
- the frequent `0xFD`/`0xFE` bytes therefore do not currently look like a simple fixed expansion counter or straightforward local RLE scheme,
- despite that more structured shape, the live copy path still fails at the same extractor boundary:

```text
Unsupported transformed chunk in /photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg: chunk_size=7646 original_size=7646 flags=0x01; decrypt/decompress support for flagged chunks is not implemented yet
no supported LZ4 framing matched the raw chunk bytes
```

Implication:

- `layout_e` had a real structural bug, and that bug is now fixed,
- the Samsung `flags=0x01` failure is now confirmed to be a transform problem on the corrected bytes rather than a wrong-bucket-resolution problem,
- the remaining `0x01` family does not currently look like a trivial framed compressor or simple per-byte remap layered over LZ4,
- the `0x01` family is not uniformly high-entropy: at least one corrected sample is marker-heavy and structured,
- but the structured sample also rules out the most obvious local marker/RLE interpretations, so the remaining transform likely has chunk-internal state or a less direct coding model than a fixed one-byte escape scheme.

### 14. `layout_e` bucket records are also 32-byte records with raw-byte MD5 plus a trailing `u32`

After the Samsung `layout_e` work was extended one step deeper, the pointed `Pool\0\<segment>\<bucket>.index` offsets were inspected as 32-byte records rather than legacy 28-byte records.

Representative corrected `layout_e` record for `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_185133.jpg`:

```text
00001d2f028f835e00001d2f5f3997db60b1384f2fec38c628093c69d2d52efb
```

Representative corrected `layout_e` record for `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg`:

```text
00001dde00175bf000001dde420bc970a9b1a00199999a6f48d13fa1fb1d04e4
```

Validated observations:

- the first 12 bytes are still `chunk_size`, `bucket_offset`, and `original_size`,
- bytes `12..27` are the MD5 of the stored raw chunk bytes,
- bytes `28..31` are an additional `u32` trailer field,
- consecutive `layout_e` offsets also advance by `0x20`, not `0x1C`.

This behavior now matches the already validated `layout_d` observation that some transformed families use 32-byte bucket-index records rather than the earlier assumed 28-byte legacy entry shape.

### 15. The extra `layout_e` trailer field still has no confirmed transform meaning

The newly preserved `layout_e` trailer was compared and probed in several ways:

- it does not collapse into the candidate CRC32 via simple `xor`, `add`, or `sub`,
- using the trailer as a repeating remap seed before the current LZ4-family probes produced no candidate-MD5 hit,
- using trailer-derived single-byte seeds as initial state for cumulative predictor probes also produced no candidate-MD5 hit.

Additional expanded probe results on the structured Samsung sample `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg`:

- raw Snappy probes produced no candidate-MD5 hit,
- raw Brotli probes produced many decodes, but none matched the candidate MD5 or a JPEG header,
- concatenating the first three raw `flags=0x01` chunks still produced no common framing signatures (`LZ4 frame`, `zstd`, `gzip`, `zlib`, `bz2`, `xz`, `jpeg`) at the stream head.

Implication:

- `layout_e` is now structurally modeled more accurately than before,
- but the remaining `flags=0x01` failure is still a genuine transform-family gap rather than a wrong-segment or wrong-entry-width bug.

### 16. The candidate `next_logical_size` field behaves like forward-linked sequential metadata

The structured Samsung sample `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg` was also checked for relationships between adjacent 40-byte candidate records.

Validated observation on the sampled manifest chain:

- for each inspected record, `next_logical_size` matched the following record's `logical_size`,
- this relationship held across the sampled sequential chunk records rather than only on the first pair,
- extractor logic still does not currently consume this field for transform decoding.

### 17. Initial Ghidra pass on the official `HyperBackupExplorer.exe` confirms plain raw-LZ4 and zlib chunk decompressors

The investigation then pivoted from blind transform probing to direct inspection of the vendor binary in Ghidra.

Concrete anchors recovered from the binary:

- `avai_file_chunk.db` is referenced by `FUN_0058a0d0`,
- `synobkpinfo.db` is referenced by `FUN_005a0db0`,
- `data_compress_type` is referenced by `FUN_005a5eb0`,
- `file_chunk_adapter.cpp` and `chunk_index_adapter.cpp` both appear as source-path strings in dedicated function clusters, and
- `compress.cpp` anchors `FUN_005b57a0` with explicit error strings for both LZ4 and zlib chunk decompression.

Validated decompilation results:

- `FUN_005c65a0` is a generic path-normalization/path-join helper, not a decoder,
- `FUN_00532c80` is directory enumeration and filtering logic, not a chunk transform routine,
- `FUN_005a5eb0` reads the `data_compress_type` key from backup metadata via a key/value lookup helper,
- `FUN_005b57a0` dispatches chunk decompression by a small integer mode:
	- modes below `3` use an internal helper and log `failed to decompress chunk with lz4`,
	- modes `3` and `4` use `uncompress(...)` and log `failed to decompress chunk with zlib`,
- `FUN_005e6380`, the helper called by the LZ4 branch, is a plain raw-LZ4 block decoder:
	- it walks standard LZ4 token/literal/match structure,
	- it does not parse LZ4 frame headers,
	- it does not appear to use any external dictionary state,
	- it returns decompressed length or an error pointer-style sentinel on malformed input.

Negative findings from this pass:

- no path was found from the sampled `file_chunk_adapter.cpp` or `chunk_index_adapter.cpp` entry points directly to `FUN_005b57a0`,
- the only recovered xref into `FUN_005b57a0` is from `004eb741`, but that address is not currently inside a recovered function in the loaded Ghidra analysis state,
- this means the exact extraction call chain feeding bytes into the decompressor is still unresolved.

Additional binary capabilities confirmed but not yet connected to this non-encrypted sample:

- the binary includes AES decryption routines (`FUN_005c06b0` and adjacent crypto helpers),
- filename and private-key decrypt paths are also present,
- however, none of that changes the live backup fact that `_Syno_TaskConfig` reports `enable_data_encrypt=false` on the test archive.

Implication:

- the vendor binary does not appear to hide a special algorithm inside its named LZ4 helper; its LZ4 path is ordinary raw-block LZ4,
- zlib is also a first-class supported chunk transform family in the official binary,
- the remaining unresolved work is now more sharply scoped to the pre-decompression extraction path: determining which mode value is chosen for the failing `flags=0x01`, `0x2A`, and `0x6A` families, and whether those bytes are passed directly to raw LZ4/zlib or through an additional pre-transform step before `FUN_005b57a0` is reached.

Implication:

- `next_logical_size` is not random padding,
- it appears to be real sequencing metadata within the candidate manifest,
- but it still does not explain the unknown `flags=0x01` transform by itself.

### 17. External comparison against the official Synology tool is still blocked

Several attempts were made to acquire or locate Synology's own Windows Hyper Backup Explorer for cross-comparison.

Validated results:

- no local official Hyper Backup Explorer installation or executable was found via command discovery,
- `winget search "Hyper Backup Explorer"` returned no matching package,
- Synology's archive pages do list `HyperBackupExplorer-3.0.1-0156-windows.zip`,
- direct `Invoke-WebRequest` and `curl.exe` download attempts for that Windows zip returned CloudFront `403` HTML instead of the archive payload.

Implication:

- an official-tool behavioral comparison is still unavailable in the current environment,
- this remains one of the cleanest outside checks for the unresolved transform families.

### 18. No plaintext workspace copies were found for the failing Samsung images

The workspace was searched for direct copies of the failing Samsung files that could act as known-good outputs.

Validated result:

- no plaintext copies of `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_185133.jpg`, `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_193255.jpg`, or `SANY4234.JPG` were found in the current workspace roots.

Implication:

- MD5 and structural heuristics remain the main validation signals for the failing transformed chunks,
- there is still no same-machine ground-truth JPEG available for byte-level diffing on those failing Samsung samples.

## Current Progress And Blocker

Current validated progress:

- UI discovery now updates incrementally, flatten stays usable during long discovery, and `F2` random-entry selection is implemented,
- CLI argument handling now defaults to the `ui` path when no args are provided,
- the parser now accepts real `0x99` file-chunk records,
- short non-record `candidate_chunk` blobs are treated as non-fatal metadata misses,
- both `layout_d` and `layout_e` now preserve real nonzero segment ids,
- both `layout_d` and `layout_e` now use their validated 32-byte bucket-record forms where applicable,
- the extractor gained additional raw-block LZ4 handling and related focused tests,
- end-to-end extraction is confirmed working for `/photo/2009-cp-queens-2b-reviewed/dscf1758.jpg` on the corrected path.

Current blocker:

- the remaining live extraction failures are no longer explained by wrong segment routing, wrong bucket-record width, or the previously tested common compressor/remap families,
- the unresolved boundary is now specifically the transform semantics for at least `flags=0x01`, and likely also the related nonzero-flag transformed families `0x2A` and `0x6A`,
- no positive transform discriminator has been found yet from LZ4 variants, common compressor sweeps, direct byte remaps, marker-expansion hypotheses, Snappy, Brotli, or trailer/checksum-seeded predictor probes,
- official Synology-tool comparison is still blocked by download/access issues.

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
- short `candidate_chunk` blobs can be valid database rows without being chunk manifests,
- `layout_e` also carries a real segment id that must be preserved,
- `layout_d` now has a validated 32-byte bucket-record structure with stored-byte MD5 metadata, and
- the remaining extraction work now clearly includes both alternate file-chunk record families and transformed chunk handling.

## Updated Recommended Next Steps

1. Keep treating short `candidate_chunk` blobs as non-fatal metadata misses unless stronger evidence shows a second valid manifest encoding.
2. Treat the corrected `layout_e` segment-21 Samsung bytes as the new source of truth for `flags=0x01` work; older segment-0 probe results are stale.
3. Investigate whether the unknown trailing `u32` in `layout_d` participates in transform decoding rather than integrity checking.
4. Treat `0x2A`, `0x6A`, and corrected `layout_e` `0x01` as three transform families on now-corrected bucket paths, and compare them before adding new decode attempts.
5. Continue treating `second.scan` as untrusted until stronger structural checks exist.

## Ghidra Handoff

If a new conversation starts with a reduced tool set, the first Ghidra-side re-check should be:

1. confirm the active program is `HyperBackupExplorer.exe`,
2. confirm symbol/function tools are loaded, and
3. re-check whether `batch_rename_function_components`, `create_label`, `batch_create_labels`, `can_rename_at_address`, `analyze_function_complete`, `analyze_call_graph`, and `analyze_dataflow` are callable.

At the time of this note, the following rename-oriented tools were confirmed callable:

- `batch_rename_function_components`,
- `create_label`,
- `batch_create_labels`,
- `can_rename_at_address`.

### Conservative Function Renames To Apply First

These names are intentionally narrow and should be preferred over speculative names.

- `FUN_005e6380` -> `decompress_raw_lz4_block`
	- basis: decompilation shows a plain raw LZ4 token/literal/match decoder with no frame parsing and no visible external dictionary use.
- `FUN_005b57a0` -> `decompress_chunk_by_mode`
	- basis: dispatches between the raw-LZ4 helper and `uncompress(...)` zlib paths and logs both `failed to decompress chunk with lz4` and `failed to decompress chunk with zlib`.
- `FUN_005c65a0` -> `join_normalized_backup_path`
	- basis: generic path cleanup/join behavior; trims slashes, handles `.` and `./`, and combines parent path plus child component.
- `FUN_005a5eb0` -> `read_data_compress_type`
	- basis: constructs the literal key `data_compress_type` and performs a key/value lookup helper call.
- `FUN_005a0db0` -> `build_synobkpinfo_db_path`
	- basis: constructs the literal `synobkpinfo.db` path and passes it through the generic path-builder helper.
- `FUN_0058a0d0` -> `build_avai_file_chunk_db_path`
	- basis: constructs the literal `avai_file_chunk.db` path and passes it through the generic path-builder helper.
- `FUN_00532c80` -> `enumerate_filtered_directory_entries`
	- basis: opendir/readdir-style iteration, skip logic for `.` / `..`, and filtering of names beginning with `@` or `.` on one branch.

### Label-Only Candidates For Now

These should be labeled first rather than renamed globally, because their exact ownership or semantics are still incomplete.

- `004eb741` -> label as `call_decompress_chunk_by_mode_site`
	- basis: only currently recovered xref into `FUN_005b57a0`.
- `FUN_0056efb0` -> label as `chunk_index_adapter_open_or_init`
	- basis: version negotiation / initialization behavior is clear, but the public role is still broader than the validated evidence.
- `FUN_0056eca0` -> label as `chunk_index_adapter_probe_version`
	- basis: checks path existence and extracts version/fixed-length metadata.

### Exact Resume Point For The Next RE Session

The best next anchor is still the decompressor caller edge:

- recover the owning function around xref `004eb741`,
- determine what mode value is passed into `FUN_005b57a0`, and
- determine whether the failing `flags=0x01`, `0x2A`, and `0x6A` bytes are fed directly into raw LZ4/zlib or first pass through an unmodeled pre-transform step.

The most important already-verified constraint to carry forward is:

- the official binary's named LZ4 helper is ordinary raw-block LZ4, so the unresolved behavior is now more likely in mode selection, call-chain routing, or a pre-decompression transform than in a custom LZ4 core algorithm.

### 19. The lone decompressor xref now lives inside a recovered chunk-chain worker

The previously unresolved xref at `004eb741` was recoverable after explicitly creating the surrounding function in Ghidra.

Validated result:

- `004eb720` decompiles as a large worker that iterates a linked list of chunk-like nodes,
- the recovered function now renders with the label `process_chunk_chain_with_optional_decompress`,
- within that loop, the decompiler shows the call site `decompress_chunk_by_mode()` guarded by a per-node boolean check rather than a file-global branch, and
- the same loop also appends raw node bytes into an output string, enforces a post-transform size check, and forwards completed output through the surrounding callback pipeline.

The observed node fields are not fully typed yet, but the decompile now supports these conservative relationships:

- `node[5]` behaves like a per-node `needs_decompress` flag,
- `node[6]` behaves like an expected logical length used after the optional decompression step,
- `node[7]` behaves like a per-node output/write boundary flag,
- `node[2]` behaves like an in-stream chunk end offset used while appending raw bytes.

Implication:

- the official tool does not appear to choose LZ4 vs zlib once per whole file in this path,
- transform handling is attached to individual chunk-chain nodes,
- the remaining unknown is now narrower than before: which concrete arguments are passed into `decompress_chunk_by_mode` for the failing flagged-node families, and how those node fields map onto Hyper Backup metadata in our Rust model.

### 20. Two nearby helpers narrowed the boundary further

Additional recovered helpers from the same path:

- `004ea2f0` now carries the label `local_restore_controller_start_loop`
	- basis: it logs from `local_restore_controller.cpp`, calls a loop-start helper, and returns success only for a specific controller state shape.
- `0051fc00` now carries the label `lookup_version_key_by_version`
	- basis: it walks a version-key tree and logs `Version key of version[%d] not found` on failure.

Implication:

- `lookup_version_key_by_version` is adjacent to the chunk-processing loop but does not by itself explain the flagged-chunk transform semantics,
- `local_restore_controller_start_loop` confirms that the recovered worker belongs to the local-restore/read path rather than unrelated metadata parsing,
- the next reverse-engineering step should stay inside the recovered `process_chunk_chain_with_optional_decompress` worker and the functions that populate its node list.

## Updated Ghidra Resume Point

The best next anchor is no longer the unknown owner of `004eb741`; that part is now resolved.

The highest-value next steps are:

1. recover the effective call arguments at the `decompress_chunk_by_mode` site inside `process_chunk_chain_with_optional_decompress`,
2. identify the producer and structure definition for the linked chunk-node list iterated by that worker, and
3. map the recovered per-node fields to the Rust extractor's current notions of `flags`, `chunk_size`, and logical output size.

The most important updated constraint to carry forward is:

- the official tool's optional decompression decision in this path is attached to individual chunk-chain nodes, not just to a top-level file mode switch.

### 21. The two chunk-fetch wrappers share a deeper restore-read core

The next layer under the recovered chunk worker was also mapped.

Validated observations:

- `FUN_005855e0` is a `server_helper.cpp` wrapper that delegates restore reading to a lower helper and reports failure as `failed to restore reading failed`,
- `FUN_00585700`, now labeled `server_helper_restore_read_with_vkey_materialization`, calls the same lower helper,
- when its output list is empty, `FUN_00585700` walks version-key records, queries `vkey.db`, and materializes a linked list of small records containing three copied string/blob fields per version entry,
- both wrappers converge through the thunk `server_helper_restore_read_thunk` at `00515330`,
- `server_helper_restore_read_thunk` is only a one-hop wrapper into `FUN_005224a0`, and
- `FUN_005224a0` is itself a thin adapter into `FUN_00522370` with two `-1` sentinel arguments injected.

Additional validated decompilation on that shared core:

- `FUN_00522370`, now labeled `virtual_file_restore_read_core`, clears the existing output list before each read attempt,
- it short-circuits with a `RecoveryTool: all data are chunking` log when a controller flag at `param_1 + 0x47e` is set, and
- on the ordinary path it delegates actual chunk-chain filling to `FUN_00521fb0`, now labeled `virtual_file_restore_fill_chunk_chain`.

Implication:

- the real shared restore-read core is no longer `FUN_005855e0` or `FUN_00585700`; it is now one step deeper at `FUN_00522370`,
- the `vkey.db` path is present and structurally connected, but on this non-encrypted sample it still looks secondary to the flagged-chunk transform problem,
- the best next binary target is now `FUN_00521fb0`, because that is the first recovered callee below the shared restore-read core and the most likely place where the chunk-chain nodes are allocated and populated.

## Updated Ghidra Resume Point

The highest-value next steps are now:

1. decompile and map `virtual_file_restore_fill_chunk_chain` (`FUN_00521fb0`) as the likely chunk-node producer,
2. determine how the produced node fields map to the per-node checks seen in `process_chunk_chain_with_optional_decompress`, and
3. recover the effective call arguments at the `decompress_chunk_by_mode` site once the node structure is clearer.

The most important updated constraint to carry forward is:

- the optional per-node decompression step sits above a shared restore-read core used by both the plain read wrapper and the `vkey.db`-materializing wrapper.

### 22. `virtual_file_restore_fill_chunk_chain` allocates the exact 0x20-byte nodes consumed by the chunk worker

The next Ghidra pass recovered the common node constructor beneath `virtual_file_restore_read_core`.

Validated observations:

- `virtual_file_restore_fill_chunk_chain` allocates `0x20`-byte list nodes and hooks them into the list consumed by `process_chunk_chain_with_optional_decompress`,
- each node carries a cumulative end offset at `+0x08`, which matches the worker's `node[2]` append boundary,
- each node stores another integer at `+0x10` that now traces back to `bucket_index_adapter_get_version_id`,
- each node stores another integer at `+0x14` that now traces back to `bucket_index_adapter_get_compression_type`,
- each node stores an expected output length at `+0x18`, and
- each node stores a byte flag at `+0x1C` coming directly from the pool-read helper.

Corrected interpretation of the worker fields:

- `node[5]` is best understood as per-node `cType`, not a generic boolean invented by the worker,
- the worker's optional `decompress_chunk_by_mode` call is gated by `node[5] != 0`,
- `node[6]` is best understood as the expected post-read/post-transform output length for that node,
- `node[7]` is not a write-boundary marker; it is a direct-read/sparse-style flag propagated from the pool-read helper, and
- the worker bypasses version-key lookup and optional decompression when `node[7] != 0`.

Implication:

- the vendor path now strongly suggests that our Rust extractor should model node-level `cType` separately from the coarse chunk flags we currently surface,
- the decompressor gate is attached to bucket-index-derived `cType`, not merely to the top-level archive metadata,
- and earlier note wording that treated `node[7]` like a generic output-boundary flag should be considered stale.

### 23. The chunk-node constructor delegates to a pool bucket reader with sparse-check handling

The same pass recovered the immediate pool-read side below the node constructor.

Validated observations:

- `virtual_file_restore_fill_chunk_chain` refills file-chunk records through `file_chunk_adapter_fill_buffer`,
- for each emitted node it calls `pool_restore_read_bucket_chunk`,
- `pool_restore_read_bucket_chunk` first resolves bucket location via `chunk_index_adapter_resolve_bucket_info`,
- it then prepares the bucket-record view through `pool_restore_prepare_bucket_entry`,
- `pool_restore_prepare_bucket_entry` obtains two bucket-index-derived integers through `bucket_index_adapter_get_version_id` and `bucket_index_adapter_get_compression_type`, and
- `pool_restore_read_bucket_chunk` uses `matches_sparse_checksum_pattern` to detect a sparse special case and synthesize zero bytes instead of reading ordinary payload bytes from the bucket file.

Additional validated behavior on this path:

- the sparse case sets the node byte flag that later causes the chunk worker to skip version-key lookup and decompression,
- non-sparse reads seek into the bucket file and read the requested byte span directly,
- the node's expected output length comes from the bucket-entry parser layer rather than from the outer virtual-file worker.

Parser contract now visible from the relabeled decompiles:

- `pool_restore_prepare_bucket_entry` requires `bucket_index_adapter_read_record(..., out_tuple)` to succeed with `out_tuple[0]`, `out_tuple[1]`, and `out_tuple[2]` all not equal to `-1`,
- after that tuple is available, the same helper separately calls `bucket_index_adapter_get_version_id` and `bucket_index_adapter_get_compression_type`,
- this means the worker-visible node state is assembled from two sources:
	- a required three-field tuple returned by the bucket-record parser, and
	- explicit bucket-index metadata accessors for `versionID` and `cType`,
- version-1 bucket records stay on the simple `getWriteLeng` / `getBucketOffset` path inside `FUN_00577120`, and
- later bucket-record versions dispatch into `FUN_005771a2`, which appears to preserve the same required output tuple while layering in citation / checksum / candidate-id handling.

Accessor-level clarification:

- `bucket_index_adapter_get_version_id` falls through to `FUN_0060d6b0 -> FUN_0056a400`, which reads the value from file-index object state after record parsing,
- `bucket_index_adapter_get_compression_type` falls through to `FUN_0060d650`, which can read a live byte pointer from the current parsed record state when available,
- therefore `versionID` and especially `cType` are not justified as aliases for our coarse descriptor `flags`, and
- the current Rust-side assumption that nonzero `resolved.flags` is the main transform signal is now directly contradicted by the recovered vendor control flow.

Implication:

- there are now two distinct node families in the official path even before unknown transforms are considered:
	- direct/sparse nodes that bypass decompression, and
	- nodes whose nonzero `cType` may trigger `decompress_chunk_by_mode`,
- the highest-value unresolved parser surface is now the bucket-entry parser beneath `pool_restore_prepare_bucket_entry`, because that is where `version_id`, `cType`, and expected output length are assigned for each node.

## Updated Ghidra Resume Point

The highest-value next steps are now:

1. decompile the bucket-entry parser below `pool_restore_prepare_bucket_entry` to pin down how `version_id`, `cType`, expected output length, bucket offset, and sparse checksum bytes are laid out,
2. map those recovered node fields onto the Rust extractor's current `ResolvedChunk` and transform handling model, and
3. only after that, trace the exact argument values entering `decompress_chunk_by_mode` for a failing nonzero-`cType` node family.

The most important updated constraint to carry forward is:

- the vendor binary's optional decompression decision in this path is keyed by per-node bucket-index `cType`, while a separate per-node byte flag marks sparse/direct-read nodes that bypass decompression entirely.

### 24. The missing `cType` source now narrows to a file-index metadata sub-structure at `+0x8C`

The next Ghidra pass followed the accessor side below `bucket_index_adapter_get_version_id` and `bucket_index_adapter_get_compression_type`.

Validated observations:

- `bucket_index_adapter_read_record` computes versioned bucket-record widths through `bucket_index_record_size_by_version`:
	- version `1` reads `0x0C` bytes,
	- version `2` reads `0x1C` bytes,
	- versions `3` and `4` read `0x20` bytes,
- `file_index_prepare_read_record` and `file_index_read_prepared_record_bytes` only establish a bounded read window and copy the current record bytes,
- `file_index_prepare_read_window` validates divider magic for variable-length layouts but does not itself explain `cType`,
- `FUN_00608b10` is an accessor-side open/probe helper that loads the file-index header, then returns header-derived values through `FUN_0056a240`, `FUN_0056a340`, and `FUN_0056a400`,
- `FUN_0056a240`, `FUN_0056a340`, and `FUN_0056a400` are header getters, not the write site for the live per-record `cType` state,
- the file-index constructor `FUN_0060c2c0` calls `FUN_00569c60` to zero a metadata block beginning at object offset `+0x8C`, and
- the `bucket_index_adapter_get_compression_type` path reads from that same block when live record metadata is present:
	- it checks a nonzero flag at `+0x8C`, and
	- then dereferences a byte pointer at `+0xB0`.

Additional structural clue from `FUN_0060a450`:

- the same `+0x8C` metadata block is definitely live during file-index open/init,
- a byte at `+0xA4` participates in a separate per-index flag decision there,
- so the unresolved `cType` source is no longer a broad parser mystery; it is specifically hidden inside writes to this `+0x8C` metadata sub-structure.

Implication:

- `cType` is now strongly evidenced as object-state metadata derived after record parsing, not as a reinterpretation of our coarse chunk-descriptor `flags`,
- the remaining reverse-engineering task for this slice is to locate the write site that populates the metadata sub-structure fields around `+0x8C`, `+0xA4`, and `+0xB0`, and
- until that write site is recovered, we should treat Rust-side `compression_type` as a distinct field that is currently unknown on live samples rather than guessing from descriptor flags.

### 25. Static-analysis limit reached for this slice without deeper object-state lifting

The final nearby passes in this session did not expose the concrete writer for the `+0xB0` `cType` pointer.

Validated negative findings:

- the thin accessor functions are too small for useful backward dataflow in the current Ghidra state,
- the nearby header/probe helpers only explain header-derived values and divider checks,
- the write site for the live `cType` pointer is not surfaced by the current decompiler output in the immediate `bucket_index_adapter_read_record` / `file_index_prepare_read_record` neighborhood.

Implication:

- this reverse-engineering slice is now blocked on a deeper object-state lift rather than on another missed wrapper rename,
- the next profitable binary step is likely to recover the larger file-index record-selection path that writes the metadata block, not to keep peeling more thin accessors.

## Updated Ghidra Resume Point

The highest-value next steps are now:

1. identify the exact function that writes the file-index metadata sub-structure rooted at `+0x8C`, especially the live pointer consumed at `+0xB0`,
2. confirm whether that `+0xB0` byte pointer is sourced directly from parsed bucket-record bytes or from an intermediate table/header lookup, and
3. once that field is recovered, map it onto the Rust extractor so real samples can populate `ResolvedChunkRef.compression_type` instead of guessing from coarse flags.

The most important updated constraint to carry forward is:

- the remaining unknown is no longer whether the vendor path has a per-node `cType`; it does. The remaining unknown is only where the file-index machinery writes that `cType` into the live metadata block later exposed at object offset `+0xB0`.

### 26. A newly recovered `FileSubIndexIO` vtable branch is real but does not own `cType`

The next Ghidra pass pivoted through the larger `PTR_FUN_00865db0` vtable to see whether the missing metadata write lived in the sub-index IO layer.

Validated observations:

- `PTR_FUN_00865db0` is a real, larger IO-class vtable distinct from the simpler `PTR_FUN_00866070` full-index IO class,
- several previously unrecovered vtable targets were explicitly created as functions and decompiled,
- the recovered methods strongly cluster around `index_io.cpp` sub-index operations rather than outer file-index metadata parsing,
- the following method roles are now conservative but well-supported:
	- `file_subindex_read_range` at `00567ba0`,
	- `file_subindex_write_range` at `00568750`,
	- `file_subindex_contains_range` at `00564200`,
	- `file_subindex_compute_available_span` at `00564730`,
- adjacent slots also resolve to simple helper roles rather than hidden metadata parsing:
	- `005641e0` is a deleting destructor for the larger sub-index IO object,
	- `00562c00` is a one-byte validity check on the sub-index object,
	- `00562c10` is a compact range-membership predicate using the sub-index mask fields,
	- `00564c00` materializes a list of sub-index paths/entries for an offset span, and
	- `00564aa0` flushes or syncs open sub-index file descriptors.

Additional structural clue:

- these methods expose a separate sub-index-object state block around offsets like `+0x68`, `+0x6c`, `+0x70`, `+0x74`, `+0x88`, `+0x8c`, `+0xd0`, `+0xd4`, `+0xe0`, `+0xe4`, and `+0xe8`,
- but that state belongs to the `FileSubIndexIO` object, not to the outer file-index metadata block previously narrowed to `+0x8C` / `+0xA4` / `+0xB0` on the separate file-index object.

Implication:

- this newly recovered vtable branch is worth keeping because it maps how sub-index-backed IO works in the vendor binary,
- but it does not currently explain the live `compression_type` accessor path,
- so the `cType` blocker remains on the outer file-index object rather than in `FileSubIndexIO` methods.

## Updated Ghidra Resume Point

The highest-value next steps are now:

1. stay off the `FileSubIndexIO` vtable branch unless a later call path proves the outer file-index object forwards metadata population into it,
2. return to the outer file-index object and locate the exact writer for the metadata block rooted at `+0x8C`, and
3. specifically identify who stores the live pointer later dereferenced by `bucket_index_adapter_get_compression_type` at `+0xB0`.

The most important updated constraint to carry forward is:

- the recovered `FileSubIndexIO` methods are real and now mapped, but they appear to be an adjacent IO substrate, not the owner of the outer file-index metadata block that carries live `cType` state.

### 27. `pool_restore_prepare_bucket_entry` leaves no hidden gap between bucket-record read and the accessors

The next pass stepped back up from the lower file-index helpers to the concrete vendor caller that consumes both `versionID` and `cType`.

Validated observations:

- `pool_restore_prepare_bucket_entry` performs the following sequence with no extra bucket-index state mutation in between:
	- initialize bucket read state,
	- call `bucket_index_adapter_read_record`,
	- immediately call `bucket_index_adapter_get_version_id`, and
	- immediately call `bucket_index_adapter_get_compression_type`,
- therefore the live metadata later exposed by `bucket_index_adapter_get_compression_type -> FUN_0060d650` must already be populated as a side effect of `bucket_index_adapter_read_record`,
- the accessor side remains simple:
	- `bucket_index_adapter_get_version_id -> FUN_0060d6b0 -> file_index_get_version_id`,
	- `bucket_index_adapter_get_compression_type -> FUN_0060d650`, which still checks `+0x8C` and dereferences a byte pointer at `+0xB0` when live metadata exists,
- the nearby generic file-index helpers were rechecked and again do not show the concrete write site:
	- `file_index_open_probe_and_read_header` resets and probes header state,
	- `FUN_0060a450` performs open/init/header validation,
	- `file_index_prepare_read_window`, `FUN_00607bd0`, `file_index_read_prepared_record_bytes`, and `FUN_0060bb30` only prepare ranges, validate dividers, and copy bytes.

Additional bucket-record parser clarification:

- `bucket_index_adapter_read_record` still follows the same high-level shape:
	- prepare/read the raw bucket-record bytes,
	- then dispatch to `FUN_00577120`,
- version `1` records still only expose the small legacy output tuple,
- versions `2+` all funnel through `FUN_005771a2`, and
- the current decompiler output for `FUN_005771a2` still does not clearly surface the hidden write into the file-index metadata block.

Implication:

- the missing `cType` write has been narrowed further than before: it is no longer plausibly in `pool_restore_prepare_bucket_entry`, the accessor wrappers, open/header setup, or the generic byte-copy path,
- it must occur during the `bucket_index_adapter_read_record` side effects, but the exact store site remains obscured in the current static decompiler output.

### 31. `versionID` and `compression_type` are not symmetric vendor accessors

The next Ghidra pass rechecked the exact getter chain behind `bucket_index_adapter_get_version_id` instead of assuming it mirrored the live `cType` path.

Validated observations:

- `bucket_index_adapter_get_version_id -> file_index_get_header_version_id -> file_index_get_version_id`,
- `file_index_get_version_id` does not read the `+0x8C` / `+0xB0` live metadata block,
- instead, `file_index_get_version_id` checks that the header is loaded and then returns `ntohl(**(u_long **)(this + 0x2c))`,
- the sibling helpers `file_index_get_version_pair` and `file_index_get_fixed_record_length` are likewise header-derived getters over fields like `+0x14`, `+0x18`, and `+0x1c`,
- by contrast, `bucket_index_adapter_get_compression_type -> file_index_get_current_record_compression_type` still uses the live current-record metadata path:
	- check a nonzero flag at `+0x8C`,
	- then dereference a byte pointer at `+0xB0`.

Implication:

- the earlier assumption that `versionID` and `cType` were parallel live per-record fields was too strong,
- the vendor split is now clearer:
	- `versionID` appears to be header-derived file-index state,
	- `compression_type` remains the genuinely live current-record field hidden behind the unresolved metadata-population path,
- this makes the remaining blocker narrower than before: the unknown write site is specifically about `cType`-carrying live metadata, not a shared `versionID`/`cType` record blob.

### 32. `file_index_prepare_read_window` strengthens the exclusion case on the file-index side

One more pass on the file-index read path was useful because it removed the last plausible file-index-side setup step from the `cType` shortlist.

Validated observations:

- `file_index_prepare_read_record` is only a wrapper over `file_index_prepare_read_window(..., prepare_len = 1, ...)`,
- `file_index_prepare_read_window` resets the prepared-read cursor fields at `+0x48`, `+0x4c`, `+0x50`, and `+0x54`, computes the target record/window length into `+0x40` / `+0x44`, validates bounds, and then stores the prepared offset back into `+0x48` / `+0x4c`,
- no visible part of that function touches the live current-record fields later consumed by `file_index_get_current_record_compression_type` at `+0x8C` and `+0xB0`,
- `file_index_read_prepared_record_bytes` likewise only performs buffered reads using the prepared cursor state and updates unread-size bookkeeping.

Implication:

- the file-index side now looks even more like pure cursor/window management on this path,
- the remaining unresolved `cType` population still points back to the versioned post-read parsing path, especially `FUN_00577120` and its `FUN_005771a2` branch for record versions `2+`.

### 33. Ghidra completeness points at unresolved v2+ record structure, not just generic decompiler noise

Running Ghidra's completeness analysis on `FUN_00577120` and `FUN_005771a2` did not recover the missing `cType` write directly, but it did sharpen why the v2+ branch is still opaque.

Validated observations:

- `FUN_00577120` still carries several phantom stack/register arguments, which matches the already-observed wrapper/thunk-like dispatch behavior,
- more importantly, `FUN_005771a2` is flagged with unresolved struct accesses at raw offsets `+0x39` and `+0x40`,
- those are the same offsets already visible in the decompiled branch:
	- `*(char *)(unaff_ESI + 0x39) == 0`
	- `*(char *)(unaff_ESI + 0x40) != 0`
- the completeness report therefore supports a narrower interpretation of the current blocker:
	- the problem is not only that `FUN_005771a2` is large,
	- it is also that a key record object in the v2+ path still lacks a recovered struct type, so field-level meaning is being hidden behind raw offsets.

Implication:

- the next productive Ghidra step is no longer another broad search,
- it is to recover or impose the relevant v2+ parsed-record structure around the object read through those `+0x39` / `+0x40` offsets, because that is the likeliest way to surface where the live `compression_type` pointer/flag state is sourced or gated.

### 34. The nearby config gate is only `enable_data_encrypt`, not a hidden transform path

One more pass on the chunk worker's nearby helpers removed another tempting false lead.

Validated observations:

- `FUN_005a5970` was relabeled to `is_data_encryption_enabled_in_config`,
- it reads the config string anchored by `enable_data_encrypt`,
- it does not inspect bucket bytes, chunk nodes, or compression metadata,
- in `process_chunk_chain_with_optional_decompress`, this helper only gates the branch that performs version-key lookup / `vkey`-related work.

Implication:

- on this sample, the nearby helper is not a hidden per-chunk transform routine,
- the already noted `enable_data_encrypt=false` state remains consistent with the live code path,
- so the unresolved `0x2A` / `0x6A` behavior still points back to node-level `cType` and pre-existing bucket-parser state rather than an unmodeled encryption toggle.

### 35. Extending the live `0x2A` bucket window does not rescue plain LZ4 decoding

The new debug probe tested one concrete remaining hypothesis on the failing burst JPG:

- perhaps the vendor was effectively decoding the first transformed chunk with a small suffix beyond the nominal bucket span, and our current raw read length was simply too short.

Validated live result on `/mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg`:

- the first chunk still resolves as:
	- `bucket=1/20 bucket_off=0x1DB7FEF chunk_size=7180 original_size=7180 flags=0x2A`,
- reading `chunk_size + 16`, `chunk_size + 32`, and `chunk_size + 64` bytes from the same bucket file and rerunning the existing raw-LZ4 probes against the candidate manifest's first logical size (`7811`) produced no MD5 match,
- the extra `+16` bytes immediately after the nominal span are just the next chunk's head bytes, which also argues against a simple hidden-suffix framing interpretation.

Implication:

- the live `0x2A` failure is not explained by a trivial "append a few more bytes and plain LZ4 succeeds" hypothesis,
- the current Rust extractor is still missing vendor-side semantics, not merely a bucket-span off-by-some-bytes issue,
- this further concentrates the remaining RE target on the hidden `cType` / v2+ record parsing path rather than on the outer bucket file read length.

### 28. Cleaned live probes confirm `layout_e` and `layout_d` structure without the old remap-noise flood

The example probe was rerun after gating the heavy remap scans behind an explicit compare-file path. That made the structure-oriented output usable again.

Validated live `layout_e` / `flags=0x01` result on `/photo/2021-pics-from-marias-samsung-S21-phone/20210802_185133.jpg`:

- the corrected `layout_e` path still resolves through segment `21`, bucket `11`,
- the first three resolved chunks remained:
	- `flags=0x01`,
	- equal-sized opaque stored bytes,
	- `extra_u32=NONE`, which is consistent with `layout_e` not using the `layout_d` trailing field,
- representative first chunk from the cleaned rerun:
	- `resolved_by=second.layout_e bucket=21/11 bucket_off=0x28F835E chunk_size=7471 original_size=7471 flags=0x01`,
- the Rust-side resolver still emitted no live `version_id` or `compression_type`, which matches the current metadata-population blocker.

Validated live `layout_d` / `flags=0x6A` result on `/mariabackups/historian/Phillips/Items/00/anslasvegaspics_004(rev 0).jpg`:

- the cleaned rerun reproduced the already documented corrected `layout_d` structure with no extra ambiguity,
- representative first chunk again resolved as:
	- `resolved_by=second.layout_d bucket=1/24 bucket_off=0x3049829 chunk_size=8786 original_size=8786 flags=0x6A`,
- the example again exposed the expected 32-byte bucket-index record:
	- `index_record32=00-00-22-52-03-04-98-29-00-00-22-52-7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF-1C-8C-F1-E6`,
- and again confirmed the stored-byte integrity relationship:
	- `raw_md5=7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF`,
	- `stored_md5=7E-92-93-74-82-BD-77-A9-35-83-26-72-99-F5-DF-EF`,
	- `raw_md5_matches_stored=true`,
- the same rerun continued to surface the nontrivial trailing field and next-record prefix:
	- `extra_u32=0x1C8CF1E6`,
	- `next_record_head=00-00-20-80-03-04-BA-7B-00-00-20-80`.

Implication:

- the cleaned example output is now practical again for targeted transformed-family probing,
- `layout_e` and `layout_d` remain structurally consistent with the earlier note,
- but even on the cleaned transformed samples the Rust side still does not expose live `compression_type`, reinforcing that the unresolved step is metadata population rather than bucket-path resolution.

### 29. Cleaned `0x2A` probing matches the earlier `layout_d` interpretation exactly

The cleaned example was also rerun against the known `0x2A` sample `/mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg`.

Validated observations:

- the first corrected chunk again resolves through `second.layout_d` with the expected nonzero segment:
	- `resolved_by=second.layout_d bucket=1/20 bucket_off=0x1DB7FEF chunk_size=7180 original_size=7180 flags=0x2A`,
- the cleaned rerun again exposed the expected 32-byte bucket-index record:
	- `index_record32=00-00-1C-0C-01-DB-7F-EF-00-00-1C-0C-C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6-51-24-B9-1D`,
- the stored-byte MD5 relationship still holds on the cleaned output:
	- `raw_md5=C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6`,
	- `stored_md5=C6-81-A4-B4-A0-27-A9-76-8F-18-A3-CA-2D-17-8F-F6`,
	- `raw_md5_matches_stored=true`,
- the trailing `u32` and next-record prefix also remain stable:
	- `extra_u32=0x5124B91D`,
	- `next_record_head=00-00-1C-E2-01-DB-9B-FB-00-00-1C-E2`.

Implication:

- the cleaned `0x2A` rerun agrees with the earlier note and with the existing parser interpretation,
- `0x2A` and `0x6A` still behave like sibling `layout_d` transformed families over the same 32-byte bucket-record structure.

### 30. The real `0x6A` `layout_d` bytes now have direct parser regression coverage

Code-side follow-up added focused tests for the live `0x6A` sample shape in `src/hyper/index.rs`.

Validated additions:

- a new parser test uses the real live second-level bytes:
	- `00 00 00 01 5A 37 B6 1C 00 00 00 18 6A 00 03 01 E0 00 ...`,
- a new resolution test mirrors the earlier `0x2A` nonzero-segment regression but for bucket `24`, `flags=0x6A`, bucket-index offset `0x301E0`, and trailer `0x1C8CF1E6`,
- both focused tests passed locally.

Implication:

- the parser now has live-shape executable coverage for:
	- corrected `layout_e` with nonzero segment `21`,
	- corrected `layout_d` with live `0x2A`, and
	- corrected `layout_d` with live `0x6A`,
- so the remaining `compression_type` blocker is increasingly isolated to the vendor metadata-population path rather than descriptor parsing drift on the Rust side.

### 31. The trailing `layout_d` `u32` is a CRC32 over the first `0x1c` bytes of the 32-byte record

Static RE of the helper family hidden under `FUN_00577120` resolved the remaining ambiguity around the `layout_d` trailer.

Validated vendor-side structure:

- wrapper helpers at `00574c00`, `00574c30`, and `00574c60` read BE `u32` values from fixed offsets `0`, `4`, and `8`,
- `00574c90` copies the 16-byte field starting at offset `0x0c`,
- `FUN_00575080` validates a `0x20` record by calling `FUN_00571ea0` with length `0x1c` and callback `FUN_00572220`,
- `FUN_00572220` computes a checksum over the first `0x1c` bytes, and
- `FUN_005bcfb0` is a table-driven CRC32-style helper.

The practical result is that the trailing `u32` on `layout_d` is not a transform selector and not bucket-payload metadata. It is record-integrity metadata for the preceding 28 bytes of the index entry itself.

Code-side follow-up in `src/hyper/index.rs` now makes that executable:

- `read_bucket_index_entry_with_layout()` validates `LayoutD32` entries by recomputing the trailer CRC32 over `bytes[..28]`,
- malformed `layout_d` records now fail candidate resolution instead of being accepted as structurally valid, and
- focused tests now prove the real live `0x2A` and `0x6A` record trailers match the CRC32 of their first `28` bytes.

Focused validation run:

```text
cargo test layout_d_live
4 passed; 0 failed
```

Implication:

- the `layout_d` record model is now sharper on the Rust side,
- the old hypothesis that the trailer might encode transform-family behavior should be retired, and
- the preview blocker remains the unresolved live `cType` / v2+ parser semantics rather than the `layout_d` trailer field.

### 32. `bucket_index_adapter_read_record` still separates the explicit output tuple from the live `compression_type` state

One more caller-side pass tightened the control-flow boundary around the unresolved `cType` write.

Validated control flow:

- `pool_restore_prepare_bucket_entry` calls `bucket_index_adapter_read_record`,
- `bucket_index_adapter_read_record` computes the versioned record width, prepares the read window, reads the raw record bytes into a stack buffer, and then calls `FUN_00577120`,
- for version `1`, `FUN_00577120` only fills the explicit output tuple with the write length, bucket offset, and original size through the `param_6` out-parameter,
- for versions `2+`, `FUN_00577120` is just a dispatcher into `FUN_005771a2`, and
- after the call returns, `bucket_index_adapter_read_record` still only checks that the first three output tuple entries are not `-1` before reporting success.

Implication:

- the explicit tuple coming back from `bucket_index_adapter_read_record` is not where the vendor stores live per-node `cType`,
- the missing `compression_type` must still be materialized as a side effect on the adapter / file-index object state later read by `file_index_get_current_record_compression_type(param_1 + 0x8c/+0xb0)`, and
- this keeps the highest-value RE target unchanged: recover the v2+ parser-side write or pointer population behind `FUN_005771a2` rather than adding more Rust-side guesses from coarse chunk flags.

### 33. The `+0x8c` / `+0xb0` pair sits inside a larger resettable and copyable structure

A targeted disassembly search for `file_index_get_current_record_compression_type`'s field offsets exposed nearby structure helpers rather than the final write site itself.

Validated observations:

- `llvm-objdump` search for `[reg + 0x8c]` / `[reg + 0xb0]` found many binary-wide hits, but one coherent cluster sits around `0x58ca70` through `0x58d000`,
- `FUN_0058ca70` zero-initializes a contiguous structure whose fields run at least through offset `0x12c`, with visible resets at offsets `0x8c`, `0xb0`, and neighboring fields,
- a neighboring copy-style helper at `0x58d000` performs a flat field-by-field copy across the same structure, including offsets `0x8c` and `0xb0`, and
- that means the live `compression_type` path is not just touching two ad hoc scalars; it is part of a larger record/metadata object with dedicated lifecycle helpers.

Implication:

- the current-record metadata is now more plausibly a concrete struct than an arbitrary pair of object fields,
- the remaining job is to connect `FUN_005771a2` or an adjacent post-read path to one of these structure-management helpers or direct stores into this object, and
- future static searches should prefer clusters that touch both offsets in the same function family over isolated `+0x8c` or `+0xb0` constructor noise elsewhere in the binary.

### 34. The deeper file-index prepare/read helpers still do not surface the live `compression_type` write

One more raw-disassembly pass followed the `bucket_index_adapter_read_record` call chain below the already-checked wrappers.

Validated observations:

- `0x577120` / `FUN_00577120` still only writes the explicit output tuple and string/flag side data; its raw disassembly shows no `+0x8c` or `+0xb0` access,
- the wrapper helpers at `0x60be70` and `0x60bb30` also show no direct writes to the current-record metadata fields,
- the lower helper at `0x609c90` mutates range/read-window state such as `+0x40`, `+0x44`, `+0x48`, and `+0x4c`, but again does not touch `+0x8c` or `+0xb0`, and
- a seemingly strong paired-store hit at `0x4de79b` / `0x4de81f` turned out to belong to a restore-controller structure copy path, not the file-index adapter path.

Implication:

- the remaining live `cType` write is now pushed below or beside the currently visible `bucket_index_adapter_read_record -> file_index_prepare_read_record -> file_index_read_prepared_record_bytes -> parse_record_by_version` chain,
- static RE has ruled out another nearby layer of obvious candidates rather than exposing the actual writer, and
- the next high-value step is a real debugger pass on `file_index_get_current_record_compression_type` / `bucket_index_adapter_get_compression_type` so the object state can be observed at runtime when the failing `0x2A` sample is processed.

### 35. `x32dbg` plus `x64dbg-mcp` is now the confirmed live-debug path; Ghidra stays static-only

The tooling boundary for the next reverse-engineering slice is now settled by direct validation rather than planning assumptions.

Validated observations:

- the local `x64dbgmcp` project built successfully as a 32-bit `MCPx64dbg.dp32` plugin,
- that plugin was copied into the active `x32dbg` snapshot at `G:\Programming\debugger\snapshot_2026-04-20_19-04\release\x32\plugins\MCPx64dbg.dp32`,
- the VS Code MCP configuration now exposes `x64dbg-mcp` by running `G:\Programming\debugger\x64dbgmcp\src\x64dbg.py serve`,
- the `x64dbg-mcp` tools successfully launched and attached `HyperBackupExplorer.exe` inside `x32dbg`, and
- live register and thread queries already work through that MCP bridge.

Implication:

- the runtime-observation path should now be treated as `x32dbg` for execution plus `x64dbg-mcp` for scripted control,
- Ghidra should be treated as a static-analysis environment only for this effort,
- future notes should not frame the Ghidra debugger as part of the active runtime plan, and
- the next concrete task is to use the working `x64dbg-mcp` bridge to set the `0x005778C0`, `0x00576080`, and `0x0060D650` breakpoints and capture the live `cType` state for the failing `0x2A` sample.

### 36. The live `compression_type` getter does dereference a pointer byte, but the first observed extract hits returned `0x00`

The first successful x32dbg runtime pass reached the exact bucket-record and compression-type getter path during a real extract operation for the failing JPG.

Validated runtime sequence:

- the extract path hit `bucket_index_adapter_read_record` at `0x005778C0`, then `bucket_index_adapter_get_compression_type` at `0x00576080`, then `file_index_get_current_record_compression_type` at `0x0060D650`,
- on the first observed getter hit, the outer caller object was `ESI = 0x062CD9A8` while the live getter object was `ECX = 0x04B376A8`,
- single-stepping inside `0x0060D650` confirmed the concrete access pattern:
	- load and test `DWORD [ECX + 0x8C]`,
	- load `DWORD [ECX + 0xB0]`,
	- then execute `movzx eax, byte ptr [eax]`,
- on that first getter hit, `[ECX + 0x8C]` resolved to `0x011B0000`, `[ECX + 0xB0]` resolved to `0x011B0029`, and `BYTE[[ECX + 0xB0]]` was `0x00`,
- on the next observed getter hit for the same extract flow, the live values changed to `[ECX + 0x8C] = 0x001C0000` and `[ECX + 0xB0] = 0x001C0029`, but the dereferenced byte was still `0x00`, and
- the outer object at `ESI + 0x8C/+0xB0` did not hold the live metadata for these hits, which confirms the getter is operating on a nested/current-record sub-structure rather than the top-level adapter object directly.

Implication:

- the vendor getter behavior is now runtime-confirmed rather than only statically inferred,
- at least the first two observed getter invocations in the failing extract path do not produce a nonzero `cType`, and
- the remaining runtime question is no longer whether the getter dereferences a pointer byte; it is where and when a later record, if any, installs a nonzero byte into that nested metadata object.

### 37. The live metadata block is reset by `FUN_0056ad00` before later record-specific state is installed

After confirming the getter behavior, the next runtime pass switched from code breakpoints to hardware write watchpoints on the live getter object's `+0x8C` and `+0xB0` fields.

Validated runtime and static correlation:

- hardware write watchpoints on `0x04B37734` and `0x04B37758` fired inside `0x0056AD4F`, with the live base register `ECX = EBX = 0x04B37728`, which is exactly `0x0C` before the watched `+0x8C` field and `0x30` before the watched `+0xB0` field,
- Ghidra analysis identifies that code as part of `FUN_0056ad00`, a helper already known to clear a contiguous metadata block rooted at `param_1`,
- the decompile for `FUN_0056ad00` shows `param_1[4]` through `param_1[0xe]` zeroed immediately, followed by `param_1[3] = 0`,
- live single-stepping corroborated that layout: the helper zeroed the watched region and explicitly executed `mov dword ptr [ecx+0x0C], 0x00`, which maps to the getter object's `+0x8C` field,
- additional watchpoint activity also surfaced a second reset-side site at `0x00569CDE`, reinforcing that this current-record metadata block has multiple lifecycle/reset helpers, and
- a caller chain observed at one runtime stop was `0x0056AD4F <- 0x0056B08B <- 0x0057682C <- 0x00527EC7 <- 0x0052875C <- 0x00587579 <- 0x00522162`.

Implication:

- the runtime trace now positively confirms that `FUN_0056ad00` is not just adjacent constructor noise; it actively clears the same metadata block later consumed by `file_index_get_current_record_compression_type`,
- the unresolved writer problem is narrower: we now need the later repopulation site for `+0xB0`, not the reset path, and
- the best next runtime slice is to watch only the `+0xB0` field after the reset helper returns, or to instrument the caller chain above `FUN_0056ad00` so the first nonzero post-reset installation can be caught without repeatedly stopping on clears.

### 38. The failing JPG copy path does not hit the vendor's optional decompressor branch at all

After the noisy `+0xB0` reset watchpoints were removed, the next runtime pass moved one level higher and instrumented the only recovered decompressor edge in the vendor binary:

- `process_chunk_chain_with_optional_decompress` at `0x004EB720` is the recovered worker that appends per-node bytes into the output string,
- Ghidra confirms the sole recovered xref into `decompress_chunk_by_mode` (`0x005B57A0`) is the unconditional call at `0x004EB741`,
- the worker only reaches that call when the current node's `node[5]` field is nonzero,
- the same worker bypasses the optional decompressor when `node[7]` is nonzero, and otherwise still appends node bytes directly into the output buffer before the optional decompression decision,
- live breakpoints were armed at both `0x004EB741` and `0x005B57A0`, and
- a full vendor copy-out of `/mariabackups/historian/Phillips/Items/00/00000PORTRAIT_00000_BURST20190427213248464(rev 0).jpg` completed without pausing on either breakpoint.

Implication:

- for this failing `0x2A` JPG, the vendor EXE's successful copy path does not appear to use the recovered optional `decompress_chunk_by_mode` branch at all,
- therefore the unreadable Rust output is not currently explained by simply missing the vendor's ordinary raw-LZ4/zlib dispatch call, and
- the highest-value next target is now earlier in the shared restore-read path, especially `virtual_file_restore_fill_chunk_chain`, where the per-node payload slices and node fields are produced before `process_chunk_chain_with_optional_decompress` decides whether to call the optional decompressor.

### 39. The vendor producer already returns the logical first-chunk length before the optional decompressor gate

The next runtime pass moved the breakpoint from the decompressor branch to the producer side of `virtual_file_restore_fill_chunk_chain`.

Validated runtime state at the correct post-call site `0x00522162` immediately after `call pool_restore_read_bucket_chunk` (`0x0052215D`):

- `EAX = 0x00001E83` and `EDX = 0x00000000`, so `pool_restore_read_bucket_chunk` returned `0x1E83` bytes for the first observed chunk,
- `0x1E83` is decimal `7811`, which matches the earlier Rust-side manifest/logical size already observed for the failing JPG's first chunk,
- the out-parameter storage consumed by the node-construction block at `0x005221C8..0x0052221C` resolved to:
	- `[esp+0x64] = 0x00000000` -> stored into node `+0x10`,
	- `[esp+0x68] = 0x00000000` -> low byte stored into node `+0x14`,
	- `[esp+0x6C] = 0x00001E83` -> stored into node `+0x18`, and
	- `[esp+0x3B] = 0x00` -> stored into node `+0x1C`,
- this means the produced node for the first observed chunk had:
	- `node[5] = 0`,
	- `node[6] = 0x1E83`, and
	- `node[7] = 0`, and
- the node-creation block then copied those values verbatim into the list node before `process_chunk_chain_with_optional_decompress` ever examined it.

Implication:

- the vendor pipeline is already producing a logical-length `7811` chunk for the first failing JPG node before the optional decompressor branch is reached,
- this aligns with the earlier negative breakpoint result: `node[5] = 0` means the worker will not call `decompress_chunk_by_mode`, and `node[7] = 0` means it is also not taking the sparse/direct-read skip branch,
- therefore the behavior gap with the Rust extractor is now concentrated below the worker, inside `pool_restore_read_bucket_chunk` and/or its callees such as `pool_restore_prepare_bucket_entry`, rather than in the later `process_chunk_chain_with_optional_decompress` logic.

### 40. The producer-side output buffer already contains decoded JPEG bytes for the first failing chunk

After locating the correct post-return breakpoint at `0x00522162`, the next runtime pass recovered the producer destination buffer pointer from the live frame and inspected the bytes directly.

Validated runtime state:

- at the producer breakpoint, the current-frame slot corresponding to the original destination-buffer argument resolved to `0x00F5F140`,
- reading that buffer immediately at the breakpoint returned:
	- `FF D8 FF E0 00 10 4A 46 49 46 00 01 02 01 00 48 ...`, and
	- the extended read continued with normal JPEG/Exif structure (`JFIF`, then `Exif`, then TIFF header bytes),
- this observation was taken before `process_chunk_chain_with_optional_decompress` resumed past the node-construction block, and
- the same stop also showed `node[5] = 0`, `node[6] = 0x1E83`, and `node[7] = 0` for the node being built.

Implication:

- the vendor pipeline has already transformed the first failing JPG chunk into decoded JPEG bytes inside or below `pool_restore_read_bucket_chunk`,
- the later worker is simply handed already-correct bytes plus an expected logical length, so the missing Rust behavior is definitely upstream of `process_chunk_chain_with_optional_decompress`, and
- the next reverse-engineering target should stay inside `pool_restore_read_bucket_chunk` and `pool_restore_prepare_bucket_entry`, with special attention to the branch that can turn the failing backup's raw on-disk `7180`-byte chunk into a logical `7811`-byte JPEG prefix while still leaving `cType = 0` at the node layer.

### 41. The failing JPG takes a special `0x10` prepared-entry path with live metadata that does not match the current Rust tuple

The next runtime pass moved one level deeper, to `0x005878A2`, immediately after `pool_restore_prepare_bucket_entry` returns inside `pool_restore_read_bucket_chunk`.

Validated runtime state at that stop:

- `CIP = 0x005878A2`, with call stack `0x005878A2 -> 0x00522162`, which confirms the pause was on the inner bucket-read frame feeding the already-observed outer producer stop,
- the prepared-entry local block at `EBP-0x44 .. EBP-0x30` contained:
	- `[EBP-0x3C] = 0x01BD6984`,
	- `[EBP-0x38] = 0x00001CFA`,
	- `[EBP-0x34] = 0x066E1260`, and
	- `[EBP-0x30] = 0x00000010`,
- stepping the post-prepare block to `0x005878C0` showed `EAX = 0x1CFA`, `EDX = 0x01BD6984`, `EDI = 0x00F5EF1C`, and `ZF = 1`, so the `cmp [EBP-0x30], 0x10` test was true and the code was about to write `0x1CFA` through the caller out-pointer,
- executing that `mov [EDI], EAX` changed the caller-side slot at `0x00F5EF1C` from `0x00001E83` to `0x00001CFA`, proving that this inner helper is actively propagating a prepared-entry size of `7418` bytes before the later outer producer state shows the logical `7811`-byte result,
- the same special branch then jumped through the shared `0x0058794A` path rather than the ordinary non-`0x10` branch, and
- the side-buffer pointer at `[EBP-0x34] = 0x066E1260` referenced 16 bytes of nontrivial data (`66 7B 9E FF 8F 9B 30 0A 64 B9 0A 40 7A A1 75 ED ...`), consistent with the branch's use of a dedicated 16-byte auxiliary buffer.

Implication:

- the failing JPG is not merely missing a later decompressor call; it is taking a distinct prepared-entry path keyed by a live `0x10` type/size marker inside `pool_restore_read_bucket_chunk`,
- the vendor's inner metadata for this chunk currently points to a size/offset-like tuple that does not match the Rust-side resolved `(bucket_off, chunk_size)` tuple previously recorded for the same failing sample, and
- the most likely root cause has narrowed further: either the Rust parser is resolving the wrong bucket-entry tuple for this `0x2A` family, or the vendor's special `0x10` path derives the effective read offset/length from metadata that the Rust side is not yet modeling.

### 42. The special `0x10` branch side buffer matches bytes already present in the candidate-chunk manifest

The next repo-side comparison linked the vendor's live `0x10` branch buffer to data the Rust code already parses from SQLite candidate manifests.

Validated correlation:

- the live side-buffer pointer at `[EBP-0x34] = 0x066E1260` held the 16-byte sequence:
	- `66 7B 9E FF 8F 9B 30 0A 64 B9 0A 40 7A A1 75 ED`,
- the existing test fixture in `src/hyper/sqlite.rs` already contains those exact 16 bytes inside a candidate manifest record whose neighboring fields are:
	- first record `logical_size = 0x1E83`,
	- first record `next_logical_size = 0x1CFA`, and
	- first record `crc32 = 0xE5E64E4A`,
- that same fixture also asserts the second manifest record `logical_size = 0x1CFA`, which exactly matches the prepared-entry size written through by the vendor at `0x005878C0`, and
- this means the vendor's special `0x10` bucket-read path is not operating on mysterious ad hoc data; it is consuming per-chunk auxiliary bytes that are already represented in the candidate-chunk manifest model on the Rust side.

Implication:

- the current Rust extractor is almost certainly leaving relevant manifest-linked metadata unused for this `0x2A` family,
- the failing JPG gap is now best framed as a manifest-to-bucket materialization problem rather than a generic missing decompressor problem, and
- the highest-value next implementation target is the code that combines `ResolvedChunkRef` with candidate-manifest records during extraction, especially for `flags=0x2A` chunks where the live vendor path is clearly consulting manifest-derived auxiliary bytes before producing the final JPEG chunk buffer.

### 43. The vendor `0x10` prepared-entry struct advances contiguously across the failing chunk chain

Two consecutive live x32dbg stops inside `pool_restore_read_bucket_chunk` were dumped from the prepared-entry stack region.

Validated values on the first observed chunk:

- prepared size: `0x1CFA`
- prepared offset: `0x01BD6984`
- duplicate prepared size slot: `0x1CFA`
- side-buffer pointer: `0x066E1260`
- marker: `0x10`

Validated values on the immediately following chunk:

- prepared size: `0x1CE7`
- prepared offset: `0x01BD867E`
- duplicate prepared size slot: `0x1CE7`
- side-buffer pointer: `0x066E1198`
- marker: `0x10`

The prepared offset delta was:

- `0x01BD867E - 0x01BD6984 = 0x1CFA`

which exactly matches the previous prepared size.

Implication:

- the vendor `0x10` path is walking a contiguous prepared-byte stream rather than resolving each chunk independently from the raw `layout_d` tuple,
- the Rust parser needs a way to represent this prepared-stream view separately from the currently exposed raw bucket tuple, and
- the remaining unknown is the source of the first prepared-stream location and the final transform from prepared bytes to the current logical bytes.

### 44. A concrete prepared stream for the failing chain lives in `Pool/0/12/1112.bucket`

The vendor reader object's live strings exposed `J:/nas-ds418j_1.hbk/Pool/0/12/1112.bucket` as an active path candidate.

Reading `7418` bytes from that bucket at the live prepared offset `0x01BD6984` produced an MD5 of:

- `66 7B 9E FF 8F 9B 30 0A 64 B9 0A 40 7A A1 75 ED`

That MD5 exactly matches candidate record 1 (the adjacent manifest record), not candidate record 0.

Implication:

- the special `0x10` path does reach a stable prepared-byte stream in another bucket,
- the prepared stream bytes line up with the adjacent manifest record's MD5 and length,
- and the remaining extraction gap is now downstream of locating the prepared bytes themselves.

### 45. The confirmed prepared stream still does not decode through the currently probed LZ4-family variants

After identifying `Pool/0/12/1112.bucket` as the prepared-byte source for the failing chain, the existing probe surface was rerun against those exact prepared bytes.

Validated negative results on the `7418`-byte prepared slice at `0x01BD6984`:

- raw LZ4 block decode to logical size `7811` did not succeed,
- size-prefixed / skip-based LZ4-family probes still produced no current-record MD5 hit,
- the existing remap probes layered over that adjacent prepared stream still produced no current-record MD5 hit, and
- only unrelated Brotli false positives (zero-length decodes) appeared in the current probe output.

Implication:

- the blocker is no longer locating the prepared bytes for the failing `0x2A` path,
- the remaining unknown is the exact transform from the adjacent prepared stream into the current logical chunk, and
- extraction is still blocked on that final materialization rule even though the upstream prepared-stream source is now identified.

### 46. The failing `0x2A` chain also exists as a contiguous logical-byte stream starting at `0x01BD4B01` in `Pool/0/12/1112.bucket`

The prepared-offset observations were pushed one step backward by testing the live base candidate `0x01BD4B01` directly against `Pool/0/12/1112.bucket`.

Validated results:

- reading `7811` bytes at `0x01BD4B01` produced MD5 `43 1E 19 AE 33 4A F0 13 76 C9 12 66 48 FF 95 BE`, which exactly matches candidate record 0,
- those same `7811` bytes begin with a normal JPEG/JFIF header:
	- `FF D8 FF E0 00 10 4A 46 49 46 00 01 02 01 00 48 ...`,
- reading `7418` bytes at `0x01BD6984` produced candidate record 1's MD5 exactly,
- reading `7399` bytes at `0x01BD867E` produced candidate record 2's MD5 exactly, and
- reading `7595` bytes at `0x01BDA365` produced candidate record 3's MD5 exactly.

Those offsets are exactly:

- `0x01BD4B01 + 0x00000000`
- `0x01BD4B01 + 0x00001E83`
- `0x01BD4B01 + 0x00001E83 + 0x00001CFA`
- `0x01BD4B01 + 0x00001E83 + 0x00001CFA + 0x00001CE7`

where each step advances by the cumulative logical sizes from the candidate manifest.

Implication:

- the alternate `Pool/0/12/1112.bucket` stream is not merely a prepared neighbor slice for the next chunk,
- it contains the actual logical output bytes for the failing chain in manifest order,
- and the remaining missing behavior is now the mapping from the raw `layout_d`/`0x10` path onto this alternate logical-byte stream, not a decompressor transform on the bytes once the stream is found.

### 47. `Pool/0/12/1112.index` contains ordinary 32-byte bucket records for the same logical stream

The corresponding `Pool/0/12/1112.index` file was then searched for the inferred stream base and the first candidate MD5s.

Validated hits:

- `0x01BD4B01` appears in `1112.index` at offset `0x1BFE4`,
- candidate record 0's MD5 appears at `0x1BFEC`,
- candidate record 1's MD5 appears at `0x1C00C`, and
- the surrounding bytes form ordinary 32-byte bucket records of the now-familiar shape:

```text
00 00 1E 83 01 BD 4B 01 00 00 1E 83 43 1E 19 AE 33 4A F0 13 76 C9 12 66 48 FF 95 BE 37 74 8F 4D
00 00 1C FA 01 BD 69 84 00 00 1C FA 66 7B 9E FF 8F 9B 30 0A 64 B9 0A 40 7A A1 75 ED ...
```

This is structurally the same `32`-byte bucket-record family already validated elsewhere:

- `chunk_size`
- `bucket_offset`
- `original_size`
- `stored-byte MD5`
- trailing `u32` trailer

Implication:

- the alternate logical stream is already indexed in a normal bucket/index pair rather than being materialized only in RAM,
- the vendor `0x10` path is therefore most likely selecting an alternate bucket-record chain rather than decoding a custom byte transform over the raw `1/20` bytes, and
- the remaining structural gap is how the official tool derives the alternate `12/1112` bucket identity and starting record/base offset from the original failing `0x2A` metadata path.

### 48. The `0x10` branch marker is separate from the file-index compression type getter

Further static tracing around `virtual_file_restore_fill_chunk_chain -> pool_restore_read_bucket_chunk -> pool_restore_prepare_bucket_entry` clarified that two different metadata channels are in play:

- `pool_restore_prepare_bucket_entry` does three separate things:
	- initializes the bucket reader,
	- asks `bucket_index_adapter_read_record` to parse the current bucket-index record into a local output structure, and
	- independently fetches `version_id` and `compression_type` through `bucket_index_adapter_get_version_id` / `bucket_index_adapter_get_compression_type`.
- `bucket_index_adapter_get_compression_type` delegates to `file_index_get_current_record_compression_type`.
- `file_index_get_current_record_compression_type` reads the current record's compression byte from the file-index layer (`*(byte **)(param + 0xb0)` when the current-record cache is active).

That is distinct from the branch in `pool_restore_read_bucket_chunk`:

- after `bucket_index_adapter_read_record` fills the local bucket-entry structure, the restore path checks a parsed field in that structure for `== 0x10`,
- the live caller still receives the ordinary file-index `compression_type` separately through the out-parameter path, and
- the previously observed live `cType == 0` therefore does not contradict the simultaneous `0x10` special-case path.

Implication:

- the `0x10` selector is not the generic compression-type field,
- it is bucket-record-local metadata produced by the bucket-index record parser, and
- the missing alternate-chain lookup rule must be expressed in or reachable from that parsed bucket-entry structure rather than in the generic file-index compression getter.

### 49. The owning parser boundary for the special bucket-entry fields is `FUN_00577120` / `FUN_005771a2`

The static call path inside `bucket_index_adapter_read_record` now resolves cleanly:

- `bucket_index_record_size_by_version` chooses the raw record width,
- `file_index_prepare_read_record` / `file_index_read_prepared_record_bytes` read the raw bytes for the current bucket-index record, and
- `FUN_00577120` parses those raw bytes into the output structure later consumed by `pool_restore_read_bucket_chunk`.

For version `1` records, the decompiler is clear enough to show the simple baseline layout:

- parsed write length goes to output field `0`,
- parsed bucket offset goes to output field `1`,
- original size is mirrored from write length into output field `2`, and
- the special marker field later tested in `pool_restore_read_bucket_chunk` is explicitly zeroed.

For versions `2+`, `FUN_00577120` delegates to the larger shared parser `FUN_005771a2`, which owns the modern record families and the extra fields that feed the `0x10` branch.

Implication:

- the right place to recover the mapping from the raw `1/20` path to the alternate `12/1112` chain is no longer `pool_restore_read_bucket_chunk` itself,
- it is the version `2+` bucket-record parser and any helper callbacks it invokes while populating the bucket-entry structure,
- and future probing should target which parsed field corresponds to the in-memory side buffer / alternate-chain selector rather than treating `0x10` as a decompressor mode.

### 50. The modern bucket-record parser invokes string-building helpers, not byte transforms

A second pass over the version `2+` parser helpers substantially changed the likely interpretation of the special path.

Static results:

- `FUN_0051c2b0` is a formatting helper that converts a 64-bit integer into a decimal string via `std::ostream::_M_insert<long_long>`,
- `FUN_0052b940` builds a string result from fields inside a helper object and may append the literal suffix `"_dup"`,
- `FUN_005279a0` is a thin wrapper around another helper and is used by `FUN_0052b940` to obtain a string-like value from the object field at offset `+0x28`, and
- `FUN_00529650` is just destructor/cleanup glue for the same helper object family.

Crucially, none of those helpers look like compression, checksumming, or byte-materialization code. They are all in the territory of string/object-key construction.

Implication:

- the modern record family appears to carry metadata that is transformed into lookup strings or identifiers,
- the `0x10` path is increasingly likely to mean "resolve another resource/key/path" rather than "run another decompressor", and
- the alternate `12/1112` chain may be selected through metadata-derived naming rather than through raw bucket-byte reinterpretation.

### 51. One parser helper normalizes path prefixes before returning a final string

`FUN_005c7000`, which is called by `FUN_0052b940`, gives the strongest concrete hint yet about the lookup style.

Observed behavior from the decompile:

- it takes two string-like inputs,
- trims the third input back to the last non-`'/'` character and then appends a trailing slash,
- compares that normalized prefix against the start of the second input,
- and, if they match, returns the remainder of the second input after that prefix; otherwise it returns an empty string.

That is path-prefix stripping / relative-path derivation behavior, not chunk decoding.

Implication:

- the special parser path is very likely assembling and normalizing path-like metadata,
- the side buffer / alternate-chain selector may be keyed by a relative path, duplicated name, or other derived identifier,
- and the next productive RE step is to identify the helper object fields at offsets like `+0x28`, `+0x34`, `+0x48`, `+0x4c`, and `+0x61` inside `FUN_0052b940`, since those fields now look like parts of the alternate lookup key.