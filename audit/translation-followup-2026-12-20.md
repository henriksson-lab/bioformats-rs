# Follow-up translation audit after the reader fixes

Two rounds of three parallel source reviews and independent pixel comparisons covered the December 20 working tree. These were the findings before the [implementation and verification pass](translation-fixes-2026-12-20.md). The writer and JPEG 2000 tests below ran independently of the earlier parity suite. Other entries are source findings and proposed regression cases unless explicitly identified as existing tests. The performance findings describe work performed, with no speedup estimates.

## Reproduced writer and reader failures

Each probe used a one-pixel, single-channel plane with explicit bit width. The direct Rust writers accepted and closed all four files successfully. The direct Rust readers then returned the following results.

| Input | Readback | Relevant source |
|---|---|---|
| DICOM big-endian uint16 0x1234 | Bytes 12 34 with little-endian metadata, giving 0x3412 | `bsd/dicom.rs:3906–3914,4083–4111` |
| DICOM float32 1.0 | Integer Pixel Data on disk with bytes 00 00 80 3f. The reader reported uint32 and returned only 00 00. | `bsd/dicom.rs:3951–3955,2063–2104` uses u16 for wider input. Test native 32-bit integers separately. |
| MRC int8 −1 | uint8 255 | `gpl/mrc.rs:354–363,817–832` lacks the signed IMOD indication that the reader checks. |
| MRC uint32 1 | float32 with unchanged bits | `gpl/mrc.rs:376–389,740–748` falls back to mode 2. Reject unsupported types and validate RGB layout. |

Also check the MRC header at `gpl/mrc.rs:829–830`. It writes 20140 at zero-based offset 220 (NLABL). NVERSION belongs at 108. Mode 4 is complex float, so treating it as a scalar double copies a Java error. See the [MRC2014 specification](https://www.ccpem.ac.uk/mrc-format/mrc2014/). Retain the Rust RGB fix that flips complete rows.

## Reproduced JPEG 2000 issues

- **Shifted pixels at nonzero origins.** In `src/formats/misc.rs:7016` the standalone reader sends plane-relative coordinates directly to the absolute decode-area API at `src/common/codec.rs:289`. With origin (3,5), 65 of 70 crops were wrong on a single tile and 65 of 70 on nine tiles. The zero-origin control passed all 70. Direct openjpeg2-pure-rs 0.1.2 calls with the origin added passed all 210. Store the origin and use checked addition. When the current level is cached, crop the cached bytes directly.
- **Synthetic levels use point sampling.** `src/common/codec.rs:257–267,403–425` decodes all pixels and shifts sample coordinates. On a 128 × 96 lossless file, the equivalent point samples differed from Java in 2,473 of 3,072 level-one pixels. Java 9.0.0 and OpenJPEG 2.5.2 agreed on all 3,072. Request native wavelet reduction and use the actual decoded stride. This also avoids full-resolution work for thumbnails. Check the TIFF path at `src/tiff/compression.rs:79` as well.
- **Java error to avoid.** At 131 × 97, OpenJPEG returned 66 × 49 at level one. Java reported 65 × 48 and returned exactly the first 3,120 bytes of the wider plane. That differs in 3,029 places from a row-wise crop to the same shape. Rust differed from the row-wise crop in 3,039 places. Preserve the true stride even if exposing floor-sized levels. Do not copy Java's contiguous truncation.
- **Redundant decoding.** `src/formats/misc.rs:6876–6896,6945,6976–7025` clones compressed input, decodes and caches the full plane on open, then starts another decode for a small region. The existing decoder offers `inspect` and borrowed `decode_slice`. Prefer lazy decoding and one shared component packer. The standalone packer at line 7060 uses proportional indexing while the shared codec uses component spacing.

### Reproduction

Use an 8-bit PGM with row-major sample `(i*37 + i/11) % 249` using integer division. Encode with `opj_compress -i odd.pgm -o shift.j2k -n 4 -d 3,5`. Repeat with `-t 49,35` and with neither offset nor tiling. Read 21 × 9 rectangles starting at `((17*i+10)%109, (13*i+11)%83)` for i from 0 through 69. Compare rows with a full decode. For level one use zero-origin images at both sizes, `opj_decompress -r 1` and Java JPEG2000Reader with flattening disabled and resolution set to 1.

## High-priority source findings

| Area and Rust location | Risk and regression case |
|---|---|
| DICOM writer, `src/formats/bsd/dicom.rs:3889–3914,3951–3955,4083–4111` | Always emits integer Pixel Data in explicit little endian and copies bytes unchanged. Big-endian uint16 bytes 12 34 become 0x3412. Float32 1.0 becomes unsigned 1065353216. Normalize byte order and reject unsupported floats before opening the destination. Java DicomWriter limits output to integers. |
| DICOM grouping, same file at 1540–1577, 1617–1678, 2535–2580 | Compare available study and series UIDs and effective pixel layout. Different bit depths can share a bucket and all differing sizes go into one secondary bucket. Bare relative paths can skip siblings. Sorting by clamped instance positions can reverse 101 and 102 when opening 102 first. Sort real keys without allocating placeholders. |
| DICOM plane metadata, same file at 2578–2580, 3538–3564 | Preserve companion positions in grouped order. Use effective channel count so two RGB frames map to Z0 and Z1 at C0. Verify against Java DicomReader lines 989–993. |
| SlideBook7, `src/formats/flim2.rs:4474–4500,5008–5021,5095,5872,5989` | Java's hard-coded little-endian uint16 is copied even when NPY validation accepts other types. A 2 × 1 uint32 plane yields eight bytes with four declared. Derive type and byte order from the validated descriptor. Test big-endian uint16 and float32 regions. |
| CellSens ETS, same file at 14947–15085, 25823–25838 | An existing test enshrines Java's compaction of shifted tiles. For origin (1,1) the top-left 2 × 2 read is all zeros while cropping the current full plane yields [0,1,4,5]. Anchor both reads at the actual intersection minus the request origin, retaining uncovered fill bands. Verify both against physical coordinates. |
| DimensionSwapper, `src/wrappers.rs:642–662` | RGB Z=2, C=3, T=1 with two planes maps target XYCZT plane 1 to invalid XYZCT plane 2. Use effective channel count and image_count for pixels and tiles. Java DimensionSwapper line 338 uses effective C. |
| Memoizer, `src/memoizer.rs:136–156,248–300,324–345` | A warm flattened memo replaces a supplied reader with autodetection. Warm a plain TIFF then open it through a memoized ChannelSeparator. Keep wrapper and metadata options in cache identity or bypass shared memos for incompatible configurations, including lazy tile access. |
| OBF, `src/formats/misc4.rs:6337–6341,6409–6421,6531` | Short physical reads, premature zlib end and stalled inflation can leave zeros inside the declared written range. Return an error there and preserve intentional zero fill beyond samples_written. Test truncation separately from valid partial stacks. |
| PicoQuant, `src/formats/gpl/spm.rs:1320–1342,1435,1532–1556` | HydraHarp v1 needs one wrap per overflow and T2 period 33,552,000. Current v2 arithmetic can misplace photons. ImgHdr_Frame is a trigger input even outside PicoHarp. Value 4 with a single complete frame can create three empty frames. Check repeated starts, incomplete lines and nonzero sinusoidal correction. See the [vendor decoder](https://github.com/PicoQuant/PicoQuant-Time-Tagged-File-Format-Demos/blob/master/PTU/Python/Read_PTU.py) and [image appendix](https://github.com/PicoQuant/PicoQuant-Time-Tagged-File-Format-Demos/blob/master/doc/apx_tttrrecords.html). |
| NDPI, `src/tiff/jpeg_restart.rs:112–185,336–363` | Compressed extraction omits the decoded path's restart alignment check and JPEGTables merge. A 2,056-pixel row with 257 eight-pixel MCUs and restart interval 16 crosses rows. Reject unsupported grids and test abbreviated streams. |

## Other correctness and compatibility cases

- At `src/tiff/reader.rs:1208–1243,1884,5392–5412` synthetic JPEG 2000 levels can expose full-resolution payloads with reduced geometry and no reduction hint. Decline unsupported raw extraction until consumers can determine the correct level.
- `src/stitcher.rs:722,845–865` lacks Java FileStitcher's compressed delegation at lines 945–968. Map each plane to its local reader where no transformation changes the samples.
- DICOM UIDs at line 3869 use milliseconds and fixed suffixes, allowing same-millisecond collisions. At lines 369–432, 3611–3639 and 3743–3747, check AT/SV/UV readback and reject invalid sequence payloads before writing.
- `src/formats/simfcs.rs:159–181` gives legacy frame sizes priority even after verified zlib decoding. A 1,175-square float32 stack with 15 planes plus a four-byte dimension is exactly 316 legacy frames. Prefer a validated dimensioned layout for compressed files. Keep raw ambiguity handling.
- `src/formats/metaimage.rs:244–275` eagerly expands numbered paths and increments past the last value. Check inclusive end values near the integer limit and derive paths by index.

## Missed optimizations

| Location | Work to avoid |
|---|---|
| ETS, `flim2.rs:14576,14606–14612,14680,14764,14996` | Repeated linear tile searches make full-grid checks quadratic. Index coordinates once, preserve first-match semantics, reuse the file handle and visit only intersecting rows and columns. |
| DICOM, `dicom.rs:2812–2824,2920–2924,3445–3469` | Index whole-slide frame positions. Seek native rows for uncompressed crops instead of loading the frame. |
| SlideBook7, `flim2.rs:4602–4611,4686–4688,4938,5008–5021,5855–5872,5986–5989` | Avoid reading entire arrays twice to inspect headers. Reuse descriptors, seek raw rows and bound decompressed caching. |
| MetaImage, `metaimage.rs:435–464` | Sequential uncached planes restart inflation from byte zero. Retain forward decoder state and restart on backward seeks. |
| OBF, `misc4.rs:6326,6539–6552` | Combine contiguous full-width reads across rows within the written prefix. Preserve chunk handling, inflater reuse and FLIM block caching. |

Retain Rust's exact compressed payload boundaries, NDPI high-word rollover handling, transformed-channel restrictions, cumulative DICOM frame counts, pre-truncation writer validation, bounded caches and partial montage support. The JPEG 2000 evidence gives no reason to revert the sibling 0.1.2 fixes or change its public API for the crop correction.

## Additional source findings from both rounds

Paths below are relative to src. These candidates need focused regressions before changing behavior.

| Area | Finding |
|---|---|
| SlideBook7, `formats/flim2.rs:4460,5048–5058,22644` | Existing sparse test declares 11 channels and stores only Ch10. Java's single-digit fallback reports two. Use the already parsed full channel index. Verify plane 10 yields 100,110 and missing plane 1 stays unavailable. |
| OME-XML, `formats/bsd/ome_xml.rs:292–307,328,846–851,916` | Inline JPEG 2000 uses little-endian output before resolving Pixels/BinData byte order. Test big-endian uint16 0x1234. Resolve order before decoding, as Java OMEXMLReader does. |
| FakeReader, `formats/bsd/fake.rs:158–168,1285–1287,2171–2177` | Dropping length suffixes can turn 500 nm into 500 µm. Splitting at the first letter misreads 1e-3mm. Convert units before pyramid scaling. Keep the Rust remainder tiles. |
| ZIP, `formats/bsd/zip.rs:169–296,390–394` | Pre-open metadata and flattening options do not reach the inner reader. Failed extraction or dropping without close can leave temporary files. Use an owned cleanup guard from directory creation. |
| CachedReader, `cache.rs:119–212` | Missing delegation for per-channel lookup tables, orientation, flattening, suffix requirements and compressed-level APIs. Compare an indexed FakeReader and an unflattened SVS with and without caching. |
| Dispatch, `registry.rs:86–88,486–489,847–850` | A .b16 suffix can preempt unrelated PNG/JPEG magic. Require a positive signature on the fast path. Keep suffix fallback for legacy B16. |
| XRM and VFF, `formats/gpl/zeiss_xrm.rs:148–155,1627`, `formats/gpl/bruker.rs:985–1004,1100–1113,1186–1193` | EOF silently pads short rows, including half of a uint16 value. A zero-width VFF can reach a zero-size reverse chunk iterator. Validate dimensions, require complete requested samples and preserve corrected Y orientation. |
| StreamPix, `formats/gpl/norpix.rs:237,279,346–363,451–452,646–686` | Check allocated frames against complete physical frame blocks for stopped recordings. Raw BGR24 needs conversion to match RGB metadata in full and region reads. Leave JPEG output untouched. |
| ETS, `formats/flim2.rs:14768–14776,17787–17832` | PNG/BMP payloads can be read but lack grid bounds. Zero-count entries may decode by inferred length yet appear absent during compressed access. Distinguish missing coordinates from unknown byte counts. |

Further opportunities include bypassing the full-plane clone when caching is disabled (`cache.rs:176`), building the TIFF wrapper list once (`registry.rs:611–612`), retaining an active external OME-TIFF companion (`tiff/reader.rs:1576–1583,5463`), forwarding caller-owned tile buffers through compatible wrappers (`common/reader.rs:76–90`), borrowing cached planes for PicoQuant and inline OME-XML crops (`formats/gpl/spm.rs:2159–2174`, `formats/bsd/ome_xml.rs:1105`) and avoiding full-plane VFF thumbnails (`formats/gpl/bruker.rs:1218`).
