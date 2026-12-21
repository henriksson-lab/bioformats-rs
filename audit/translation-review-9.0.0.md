# Bio-Formats 9.0.0 translation audit

Reviewed December 20, 2026 against `ome/bioformats` at `06a96f3988`.
This review covers behavior changed by the [9.0.0 translation](upstream-2026-12-20.md)
and the reader paths those changes use. It does not certify every format.

## Findings and changes

| Area | Finding | Correction and evidence |
|---|---|---|
| TIFF and SVS | Java returns two bytes of the next JPEG when inserting shared tables and doubles some LZW strip lengths. The initial Rust translation reproduced both. | Use the stored count once and account for the two JPEG markers removed during assembly. A raw IFD check on CMU-1-Small-Region found 3,583 bytes for the LZW strip. The JPEG counts were 3,684 and 17,622 before adding 289 bytes of shared tables and removing four marker bytes. |
| CellSens VSI | Java reads a decoded-size buffer from the compressed stream. In the first level this crossed the end of a 30,993-byte JPEG and returned 786,432 bytes. | Bound reads by the ETS chunk, including regular and region reads. All eight first-tile JPEGs ended immediately before another JPEG header in the Java output. Preserve zero filling for truncated raw image decoding. |
| DICOM | Java included the sequence delimiter. The initial reader could return item headers and trailing elements. Whole-slide crops decoded unrelated frames, and planar RGB crops mixed channels. | Concatenate only fragment values. The test CT frame ends at byte 143,474, followed by an eight-byte delimiter in Java. Added fragmented frame, planar crop and whole-slide tests in `src/formats/bsd/dicom.rs`. |
| DICOM writer | Malformed JSON could silently lose metadata. Provider tags could invalidate pixel layout or overwrite the destination before validation. | Report invalid input, validate provider output before truncation, protect pixel layout and synchronize SOP instance identifiers. Test invalid metadata against an existing destination. |
| NDPI | Reconstructing marker offsets without the high words failed after multiple 4 GiB rollovers. | Accumulate wraps. The synthetic rollover regression covers offsets beyond 8 GiB. Five real series exercise restart extraction. |
| Reader wrappers | Delegating unchanged plane numbers could return another dimension's tile. A stored tile could represent different channels from the wrapper's pixels. | Remap DimensionSwapper planes. Report unsupported compressed access when a wrapper splits or merges channels. |
| OBF | Chunk selection and compressed lengths could include physical gaps or truncate incompressible data. Complex FLIM frames counted components twice. | Test discontiguous chunks, compressed complex stacks, both precisions and FLIM extraction in `src/formats/misc4.rs`. Compare the real seven-series v6 file separately. |
| SlideBook7 | Upstream integer division drops the last position in an incomplete montage. | Keep every recorded position. Added a partial montage integration test and exercised unpadded Base64. |
| Memoizer | A pyramid could show base dimensions while serving a smaller level. A flattened memo could override an unflattened reader. Tile queries could fail before the first pixel read. | Preserve selected dimensions across file-only close. Bypass shared flattened memos for unflattened readers. Initialize the reader lazily on the first grid request and reuse it for pixel access. |
| FakeReader | Java floor division drops remainder pixels when splitting uneven dimensions. | Keep interior tile sizes and include remainders in the last row and column. The 17 × 11 regression covers a 4 × 3 grid. |

## Performance changes

- Reuse the TIFF file stream and cache the current NDPI strip's index and handle.
- Process DICOM offsets in a single pass, fill caller buffers directly and decode only intersecting whole-slide frames.
- Preserve OBF stream and inflation state between reads. Cache one FLIM block.
- Avoid redundant SlideBook7 string conversions and memo serialization clones. Generate Fake JPEG input in encoder order directly. A big-endian planar RGB test checks the JPEG 2000 round trip.

These changes remove work visible in the code. No timing or memory benchmark was run.

## Validation

- The final offline Rust suite passed 1,531 tests with five ignored. The compressed tile check ran separately.
- The strict 9.0.0 comparison matched core metadata on 30 series and OME metadata on ten files. Fourteen series matched bitwise and fourteen passed the JPEG comparison rules. All seven OBF series matched bitwise across 511 checks.
- All 18 first-tile payloads matched the bounded Java reference before and after reopening. Twelve samples required removing out-of-payload bytes from the Java reference.
- The writer comparison passed all 15 cases. A separate Java DICOM readback confirmed the replacement Body Part Examined value and both pixels.
- Clippy with warnings denied, the build without default features, changed-file formatting checks and Git whitespace checks passed.

## Reproducing the payload comparison

Use the [9.0.0 jar and fixture selection](upstream-2026-12-20.md#validation).
For plane zero and tile (0, 0), compare the Java grid and bounds before checking
CRC32. Use the complete Java buffer for NDPI and OME-TIFF. For the SVS and
VSI JPEG fixtures, use the prefix through the JPEG end marker. For the SVS
LZW strip, use the first StripByteCounts entry. For the DICOM fixture, exclude
the sequence delimiter. These are fixture-specific oracle adjustments.
The readers use source offsets and counts.

```sh
cargo test --offline --test java_parity_test compressed_tiles_match_java_9 -- --ignored --nocapture
```

The test checks the same payload again after closing and reopening each reader.
The comparison covers first tiles only. Full-resolution NDPI and VSI planes
exceed the parity harness's 512 MiB limit. The [follow-up](reader-fixes-2026-12-20.md) covers bounded crops on large levels, grouped DICOM access and dictionary coverage. Real complex multi-chunk FLIM still needs independent validation.

The [PR #15 reassessment](pr-15-reassessment.md) is a separate source review.
