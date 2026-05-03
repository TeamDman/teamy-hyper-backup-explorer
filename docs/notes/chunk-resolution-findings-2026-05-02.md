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