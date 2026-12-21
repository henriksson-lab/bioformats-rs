# Parallel translation review and Java fork follow-up, 20 December 2026

## Java fork

[Commit c9363bc130](https://github.com/mahogny/bioformats-fixed20261220/commit/c9363bc1300935027228deb8a3f304f44cdc6840) extends the existing fix/reader-pixel-layouts branch. Two workers corrected the errors documented in [the previous audit](translation-round4-2026-12-20.md). The fork retains its earlier seven-reader fixes.

- PSDReader locates the merged composite using section lengths, handles negative layer counts and PSB length fields, indexes PackBits rows and reads the requested channels. Java reports unsupported ZIP compression explicitly. Rust still decodes ZIP composites.
- SIFReader reads the first SOLIS acquisition using the frame layout and timestamps. It accounts for binning and excludes appended background data. Unequal subimage widths produce an explicit error.
- Three TestNG cases cover PSD, PSB and SOLIS. No sample files were added to the fork. The branch is available for human review. No upstream PR was opened.

## Rust translation changes

| Area | Behavior and optimization |
| --- | --- |
| PCX | Treat unsigned endpoints as inclusive. Decode raw bytes, packed indices and RLE across padded channel boundaries. Identify palettes after the actual raster. Reject strides that cannot store a complete row. |
| EPS | Use inline raster dimensions, reset failed opens and account for sample size in preview crops. Scale output to the page bounds, interleave RGB once and write wrapped hex with decoded byte counts. Clean up temporary TIFF previews automatically. |
| PSD | Decode requested columns directly from PackBits runs while checking the rest of each row. Limit ICC reads to the header and check document dimensions. |
| SIF | Handle optional timestamp flags across buffer boundaries and CRLF line endings. Preserve flag-like pixel bytes when exactly one payload remains. Reject incomplete versioned headers. |
| V3Draw | Store every Z and T layer of each color component together. Reorder planar and interleaved samples without swapping their byte order. Reject unrepresentable sample types. Stage out-of-order writes on disk and publish only a complete volume. |

V3Draw now accepts the three types declared by the Java writer, unsigned 8-bit, unsigned 16-bit and float32. Previously the same byte count could incorrectly identify signed or integer data as another type. The writer uses the tempfile crate to stage data in the destination directory. This requires free space for the new file alongside an existing destination. Missing planes can be supplied after a failed close. The file is published by replacement, which can change permissions or inode identity.

## Verification

- The Java Ant suite ran 1,937 tests with zero failures and zero skips. The full build started before the final CMYK grouping adjustment. The final GPL component rerun passed all 110 tests, including the three new ones.
- The rebuilt Rust readers matched the patched fork for core metadata, OME metadata and all nine bitwise pixel checks on sample_rgb.psd, fgf8_pcw5.psd and image.sif. The previous independent regression checks remain in place for the original Java release.
- The offline Rust suite passed 1,674 tests, with five ignored by default. The strict Java gate passed separately. All-target Clippy with warnings denied, the no-default-features build, formatting and git whitespace checks passed.
- Ghostscript reported the expected 33 × 2 bounding box for both grayscale and planar RGB input written to EPS. Tests used deterministic fixtures without fuzzing or performance benchmarks.
