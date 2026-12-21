# Follow-up to the Bio-Formats 9.0.0 reader audits

See the [translation review](translation-review-9.0.0.md), [layout review](reader-layout-review-2026-12-20.md) and [PR review](pr-15-reassessment.md) for the initial observations. PR #15 remains unmerged.

## Reader changes

- Grouped DICOM pixel and compressed reads use cumulative frame counts across files and reuse the last parsed companion. The dictionary comes from the pinned Java BSD module. Existing short aliases remain available.
- Zeiss XRM, PCO B16 and StreamPix SEQ now go through dispatch tests. The standard StreamPix path covers uncompressed monochrome frames. Legacy ASCII and JPEG handling remain. GE MicroCT reads VFF, skips unsuitable sidecars and handles row order in crops. Removed the unsupported CTF route.
- PicoHarp T3 tests verify 16-bit rollover, marker combinations and detector and lifetime counts across two frames. T2 remains metadata only.
- SimFCS accepts dimensioned signed B64 and compressed float R64/I64. Exact legacy frame sizes take precedence when the first pixels resemble a dimension. The decoded cache is limited to 16 MiB. Larger streams are counted on open and streamed on read.
- MetaImage reuses the most recent normalized compressed plane or crop up to 8 MiB. Memoizer checks a versioned header and regenerates old bincode caches.
- The Java parity harness permits bounded crops on the oversized NDPI and VSI levels with known tile geometry. The 512 MiB limit still applies to full planes.

Layout references include the [PCO manual](https://www.excelitas.com/sites/default/files/pco/software/application/camware/latest/PCO_MA_PCOCAMWARE.pdf#page=79), [PIMS StreamPix reader](https://github.com/soft-matter/pims/blob/master/pims/norpix_reader.py), [PicoQuant PTU demo](https://github.com/PicoQuant/PicoQuant-Time-Tagged-File-Format-Demos/blob/master/PTU/Python/Read_PTU.py) and [lfdfiles](https://www.cgohlke.com/docs/lfdfiles/). New layout and grouped-file cases use synthetic fixtures. Uncommon vendor variants still need real samples.

## JPEG 2000

At this stage the sibling openjpeg2-pure-rs checkout was at 0.1.2 with an unchanged public API. The partial inverse 5/3 transform shares scratch storage between passes. Both transforms now compute reconstruction bounds with the correct grouping. The 9/7 pass handles odd widths without advancing the high-frequency slice twice.

The decoder suite passed, including 13 HTJ2K reference files. The permanent region regression compares five rectangles at four resolution counts with both transforms on a 65 × 49 image. A separate local matrix compared 270 crops with full decodes across nine sizes. Bio-Formats retains a full-decode fallback when an unaligned crop omits the first subsampled component value.

The [later review](translation-fixes-2026-12-20.md) required a new method for native wavelet reduction and advanced the decoder to 0.2.0. For the earlier integration, Cargo used a local crates.io patch pointing to the sibling checkout. At that time the manifest still allowed 0.1.1. Recheck the resolved version with `cargo tree -p openjpeg2-pure-rs` when switching back to the registry.

## Verification with local 0.1.2

- `cargo test --offline --no-fail-fast` passed 1,567 tests with five ignored. The separately run ignored compressed-tile check passed on 18 series, including a reopen and reread of the first tile.
- Strict Bio-Formats 9.0.0 comparisons matched core metadata on 31 series and OME metadata on 11 files. Pixel samples matched bitwise on 15 series and within JPEG tolerance on 16. With `BIOFORMATS_RS_JAVA_PARITY_FULL_B64_MAX=4194304`, no JPEG checks needed CRC-only relaxation. All 15 writer cases passed.
- A lossless 4:2:2 codestream matched expected samples for the full image and two crops beginning at columns 6 and 7. The 21 focused JPEG 2000 tests passed.
- Clippy with warnings denied, the build without default features, changed-file rustfmt and Git whitespace checks passed.
