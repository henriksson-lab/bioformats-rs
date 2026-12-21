# Parallel translation review, 20 December 2026, fourth pass

Parallel reviews covered Gatan DM2/DM3/DM4, Photoshop PSD/PSB, and SIF/SPE. Integration work covered BMP, Photoshop HDR samples, versioned SOLIS acquisitions and independent fixture validation. The changes are in Rust.

| Format | Corrections | Work avoided |
| --- | --- | --- |
| BMP | Decode RGB555, RGB565 and channel masks, including explicit alpha. Read indexed palettes after the declared header. Correct RLE4 commands, RLE8 row boundaries, deltas, padding and bottom-up order. Reject invalid masks and truncated rows. | Read raw or masked windows directly. Decode RLE into one index buffer and crop it without cloning the plane. |
| Gatan | Decode UTF-16 metadata, convert nanometre scales to µm, preserve uneven montage stacks and read DM2 doubles. | Read pixel windows directly and skip pixel data during the DM2 footer scan. |
| PSD/PSB | Locate the merged composite, handle PSB layer lengths and row tables, split logical planes, decode ZIP and prediction, and expose 32-bit HDR samples as big-endian float32. | Seek to raw or PackBits rows. ZIP still decodes the composite as a unit. |
| SIF | Read the primary SOLIS acquisition from its header, respect binning and frame count, and convert microsecond timestamps to OME seconds. Reject inconsistent dimensions and unequal subimage widths. Preserve the legacy layout fallback. | Retain the file for region reads. Omit plane metadata at minimal metadata level. |
| SPE | Account for frame stride in SPE3 XML. Keep footer and frame metadata out of the image. Preserve blank frames for incomplete payloads. | Reuse the open file and read just the requested rows. |

## Independent evidence for differences from Java

- In `psd/sample_rgb.psd`, the section lengths are 0, 28 and 818000 bytes. After the compression word the raw composite begins at byte 818068. The following 817920 planar bytes match Pillow. Java's full-plane CRC is 2819041976. The independently verified CRC is 961222742.
- In `sif/image.sif`, the first acquisition begins at byte 2656, after its timestamp. The 512 × 512 float32 array begins with 887.0, 881.25 and 875.6500244140625. Another acquisition follows. Java calculates byte 1053842 from the end of the file, four bytes before the second array. The Java CRC is 3757330250. The primary array CRC is 2320147314. The independent [SIF header parser](https://github.com/fujiisoup/sif_parser/blob/master/sif_parser/_sif_open.py) and [time conversion](https://github.com/fujiisoup/sif_parser/blob/master/sif_parser/sif_open.py) support this interpretation.
- For both files, the strict parity gate recognizes the specific fixture and Java checksum for each of three windows and requires the independently calculated checksum and length. It reports these separately from Java matches. A separate test checks the entire plane and both windows byte for byte against the raw data whenever the fixtures are present.
- Java rejects the vector content in `psd/fgf8_pcw5.psd`. Rust reads the stored raster composite. An independent Pillow comparison matched all 2769600 RGBA bytes and a 377 × 151 crop at (127, 23). Vector editing and rasterizing individual layers remain outside the composite reader.
- BMP reference material includes Microsoft's [bitmap headers](https://learn.microsoft.com/en-us/windows/win32/api/wingdi/ns-wingdi-bitmapinfoheader) and [RLE commands](https://learn.microsoft.com/en-us/windows/win32/gdi/bitmap-compression). Regression tests use deterministic, hand-encoded rows.

## Verification

- The offline suite passed 1,661 tests, including 1,467 library tests. Five were ignored by default. The strict Java gate passed separately. The other exclusions were the two private Incucyte tests, a compressed-tile test covered in the second pass and a superseded SlideBook metadata test.
- All six Java-readable files matched core and OME metadata. The Gatan DM4, DM3, SPE and BMP fixtures matched Java on 12 bitwise checks. The PSD and SIF fixtures passed six independent pixel checks and the separate byte comparison. The additional PSD containing vectors was checked with Pillow.
- All-target Clippy with warnings denied, the no-default-features build, formatting checks on the reviewed modules and git diff whitespace checks passed.
- No fuzz tools or performance benchmarks were used. The reported optimizations concern access patterns and allocations. No measured speedups are claimed.
