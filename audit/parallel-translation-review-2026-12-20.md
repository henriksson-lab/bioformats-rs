# Rust translation review after the Java reader fixes

Three parallel inspections covered DICOM and MetaImage, SlideBook and pixel layouts, and CZI, LIF and TIFF. The main review covered wrappers and ran focused synthetic probes against the existing debug library. Java references use Bio-Formats develop 06a96f3988 with [the proposed reader corrections](https://github.com/mahogny/bioformats-fixed20261220/commit/48adfdfb83247e332a627dff0aa20ef42b84b625). That branch is a comparison point, not an upstream release. The initial review used focused probes without fuzzing. File locations refer to the current working tree.

## Implementation follow-up

The table below records the original observations. The Rust changes now address them as follows.

- DICOM indexes source frames by focal plane, optical path and position. Decoded and stored tile access use the same source frame. Undefined-length groups preserve frame numbers. Extended offsets and JPEG or JPEG 2000 end markers support fragmented frames. Ambiguous layouts, multiple packed RGB optical paths and deflated datasets return explicit errors. Supplementary writer tags cannot redefine slide geometry.
- TIFF widens half and 24-bit floats, extends 24-bit integers and rejects unsupported 64-bit integers. Pages retain their palettes and sample formats. Each OME-TIFF sublevel follows the physical IFD in its own file. Decoded planes within a series use consistent endianness. Raw tile bytes remain in source order.
- MRC retains signed minima, calibrates ordinary files in Å and AGAR files in µm, and exposes complex data as pairs of samples. JPEG 2000 retains packed component layout and text comments. Standalone reduced levels use both reference-grid endpoints. Synthetic levels inside TIFF keep their separate tile geometry.
- SlideBook determines packed time from stack depth and actual channel coverage, indexes sorted files and reuses bounded forward decoders. CellSens adjusts JPEG 2000 coordinates, PNG byte order and background fill for complete samples.
- CZI respects signed tile origins and padded row strides, reads only intersecting subblocks and validates compressed grid geometry and payload signatures. Signature checks do not prove an entire payload is intact. LIF limits compressed reads to the selected block. Both readers expose channel palettes.
- MetaImage handles reserved literal filenames, opens detached outputs before truncating them, bounds compressed input and reuses a raw handle. Preopening prevents the specific companion-open failure. It does not make two-file writes atomic.
- Wrappers refresh OME pixels and channel mappings, preserve compressed access when the transformation permits it and cache up to 8 MiB of source data in ChannelSeparator. Oversized requests use strips.

## Verification after fixes

- The offline default suite passed 1,618 tests with five ignored. Two ignored Java reference checks were then run separately and passed. The other three require private Incucyte inputs or exercise legacy SlideBook YAML behavior. No fuzz tools were used.
- Strict comparisons with the Bio-Formats 9.0.0 JAR matched core metadata on 34 series and OME metadata on ten files. Sampled pixels matched bitwise on ten series and passed JPEG comparisons on 24. A 512 MiB full-plane cap remains in effect. The oversized Leica SCN level was tested at the origin and center using 256 × 256 reads on its JPEG tile grid. Compressed tile checks passed on 18 series.
- Independent probes recovered both DICOM focal planes, both SlideBook timepoints, signed MRC minima and 2 Å spacing. All 3,234 samples of the 66 × 49 reduced JPEG 2000 reference matched. TIFF tests cover both byte orders and full and cropped reads.
- Clippy with warnings denied, the build without default features, changed-file rustfmt and Git whitespace checks passed. The local Cargo override selects the sibling openjpeg2-pure-rs 0.2.0 checkout. Performance changes were checked with targeted tests, without timing benchmarks.

## Reproduced in Rust before fixes

| Priority | Where | Input and observation | Regression criterion |
|---|---|---|---|
| High | src/formats/bsd/dicom.rs 1775–86, 2683–2727, 2989–3036, 3129–40 | Native 2×1 slide, 1×1 tiles, two focal planes, repeated XY with Z offsets 0 and 1, bytes 10,11,20,21. One plane reported. Decoded plane 0 returns 20,21 while its first compressed-access tile returns 10. Plane 1 errors. | Include focal plane and optical path in the tile index. Both APIs must select the same frames. Reject unsupported layouts before combining planes. |
| High | src/tiff/reader.rs 2029, 3034, 3520–59 | Little-endian single-pixel strips, both full and regional reads. Half float 0x3c00 returned Uint16 15360. 24-bit unsigned and float returned three bytes despite Uint32 and Float32. A 64-bit integer returned eight bytes labelled Uint8. | Widen half and 24-bit floats to Float32. Extend integer samples with correct sign or reject unsupported types. Cover both byte orders. |
| High | src/formats/gpl/mrc.rs 550–68, 698–703 and src/common/ome_metadata.rs 963 | Ordinary MRC with XLEN=20 and MX=10 returned 2 with no unit, serialized by default as µm. This inflates spacing 10,000-fold. | Preserve 2 Å or convert to 0.0002 µm on all spatial axes. AGAR uses µm directly. |
| High | src/formats/gpl/mrc.rs 328–40, 457–68, 573–86 | Mode 1 with DMIN=-32768 and DMAX=1 becomes Uint16. Mode 3 exposes one packed plane but two OME channels with one sample each. | Use exact i16 bounds. Represent modes 3/4 as two components of one logical channel and retain complex semantics. |
| High | src/formats/flim2.rs 5084–94, 5856–75 | Adapt the wide SlideBook fixture from audit/issues to C=2, T=2, Z=1. Retain only Ch0 at TP0 and TP1, each shaped (1,2,2). Rust reports C=2, T=1. | Require actual stacked timepoints and unique channel coverage before using packed-time mode. Keep TP1 readable even with a missing channel. |
| High | src/formats/misc.rs 6932–35 and src/common/codec.rs 264–80 | At reduction 1 the 131×97 odd.j2k example still yields 65×48, 3120 samples. The patched Java reader and OpenJPEG return 66×49, 3234 samples. | Use reduced endpoint differences for shifted origins and preserve the real stride. Retire the earlier floor-sized compatibility expectation. |
| Medium | src/wrappers.rs 93–129, 673–706, 878 | DimensionSwapper on XYZCT with Z=C=T=2 returns XYTCZ in core metadata but XYZCT in OmePixels. ChannelSeparator with sizeC=6, rgb=3 and emissions 520,610 yields 520,610,empty,empty,empty,empty. | Refresh adjusted pixel metadata. Map each output sample to its source channel, so 610 cannot label the second component of the first RGB group. |

## Additional findings from source inspection

These are targeted regression cases for follow-up. They were identified by inspection during the initial review.

| Where | Evidence and proposed check |
|---|---|
| src/formats/bsd/dicom.rs 750–811, 1226–39 | Undefined-length functional groups or items lose positions. Missing XY pairs compact later frame indices. Test reversed sparse tiles and a missing middle position. Preserve original frame indices. |
| Same file 992–1032, 2318–28, 3329–44 | Empty basic offset table with two JPEG frames in four fragments collapses to one frame. Use valid frame boundaries or reject ambiguity. Prefix matching advertises JPEG-LS and MPEG as JPEG. The deflate UID is misspelled and dataset compression needs distinct handling. Avoid copying Java's broad prefix checks. |
| Same file 4277–84 | Supplementary tags may override total matrix geometry (0048,0006/0007) and reinterpret two frames as one tiled plane. Protect layout-defining tags. |
| src/formats/gpl/zeiss_czi.rs 1749–50, 2433–34, 2818–45 | Move the mosaic test at 4812 to X=-2,0. Clamping before normalization collapses the span. For padded 3×3 data representing 2×2, linear truncation includes padding in row two. Preserve signed offsets and actual row stride as in ZeissCZIReader.java 392–477. |
| Same file 1835–38, 2932–69, 3029–59 | Check raw and zero-fill JPEG XR fallback cases at 5022–44 and overlapping origins 0,1 for width-2 tiles. Only advertise compressed extraction for genuine payloads on a supported grid. |
| src/tiff/reader.rs 741–81, 995–1009, 1110–49, 1563–67 | Equal-depth IFDs with different SampleFormat can be grouped. Per-page palettes use the first map. Multi-file OME-TIFF pyramids lose levels when external IFDs leave empty SubIFD slots. Test two files with separate channels and one reduced IFD each, including opposite byte orders. |
| src/formats/flim2.rs 14910, 14965–79, 15039–52, 15082–112, 15146 | CellSens JPEG 2000 passes tile-relative coordinates to a codestream-coordinate API. Try origin (3,5) and crop (4,6,2,2). PNG uint16 decodes little-endian but metadata says big-endian. Margin fill repeats one byte rather than the whole background sample. Compare against full tiles and use a nonuniform uint16 fill. |
| src/formats/gpl/lif.rs 2380, 2452–78 and src/formats/gpl/zeiss_czi.rs 2648–89 | Indexed data may expose no lookup table despite known channel colors. Test red and green channel ramps using LIF and CZI fixtures. |
| src/formats/misc.rs 6894–6924 | Two-component JPEG 2000 has the packed-sample issue seen in MRC. COM comments are omitted. Test a key=value comment against JPEG2000Reader.java 243–57. |
| src/formats/metaimage.rs 181–97, 256–84, 449–79, 755–96 | Rust-only round-trip risks. Detached scan%d.mhd can reopen scan1.raw instead of the literal filename. Check percent and LIST names, header truncation when the companion cannot be created, and reads beyond CompressedDataSize. |

## Missed optimizations

No speedups were benchmarked. Measure source reads, bytes and peak memory alongside elapsed time.

1. CZI crops assemble the whole plane (zeiss_czi.rs 2879). Filter by intersection and decode only touched tiles. Compressed LIF crops read the entire file (lif.rs 515). Read the relevant block range instead.
2. SlideBook sorts files but searches linearly per plane (flim2.rs 5000, 5856). Index by timepoint and channel. Sequential compressed stack reads restart inflation at zero (5890–5926). Reuse a forward decoder as in MetaImage.
3. ChannelSeparator rereads RGB data for sibling channels (wrappers.rs 315–374). Java caches the last region. Bound retained bytes and invalidate on file, series, resolution or region changes. Allow strip reads for oversized inputs.
4. DICOM parses the primary file twice and opens files per tile (dicom.rs 2572, 3258–69, 968, 2959). Reuse parsed state and a file handle per crop. Avoid cloning all metadata at 2993.
5. The wrapper macro in wrappers.rs forwards raw tile access but drops compressed_level_info and read_compressed_tile. Preserve them on transparent or safely remapped paths. Keep refusing extraction for transformed channel layouts.

Keep the prior Rust improvements in native DICOM crops, actual JPEG 2000 reduction, shifted standalone crops, signed complex samples, and bounded caching. A Java behavior that drops valid samples or silently mislabels data should not become a parity requirement.
