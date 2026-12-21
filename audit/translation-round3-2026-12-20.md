# Parallel translation review, 20 December 2026, third pass

The three parallel reviews covered ICS, NRRD and the DeltaVision and Bio-Rad readers. The integration review covered FITS, IMAGIC, and NRRD axis order and data offsets. Comparisons used the Bio-Formats Java sources and the local Bio-Formats 9 oracle. All implementation changes in this pass are in Rust.

| Format | Corrections | I/O and memory |
| --- | --- | --- |
| ICS | Return bytes in the declared order, retain significant bits, address lifetime bins and multiple channel axes correctly, and interleave planar RGB when writing. Open both ICS1 output files before truncating them. | Reuse the file and a 1 MiB gzip window. Read raw regions directly. |
| DeltaVision | Preserve available sample bytes when a plane is truncated. Reject plane counts that cannot be represented. | Read the requested rows and flip them in place. Buffer extended headers and index stage positions. |
| Bio-Rad PIC | Ignore invalid calibration notes after a valid spacing. Read the correct byte range for multi-byte crops on later planes. | Skip unrelated rows and planes. |
| FITS | Skip intervening tables including their heaps, keep slash characters within quoted values, retain original axis lengths and expose higher axes as a stack. Preserve leading space-valued pixels and reject signed 64-bit samples rather than treating them as doubles. | Keep the file open and use the shared scalar region reader. |
| IMAGIC | Correct physical calibration and restore the final record's acquisition fields. Resolve uppercase companion files. | Buffer sequential headers, avoid per-record string allocation, keep the pixel file open and read only cropped rows. |
| NRRD | Fix signed ASCII and byte order, detached headers, calibration, line and byte offsets, nonzero-Y gzip crops and explicit axis kinds. Write interleaved RGB and reorder time-fast input to Z-fast storage. | Seek directly for raw regions. Reuse gzip and bzip2 streams for forward reads and reset on backward reads. |

## Independent checks

- The IMAGIC header contains an active-image count at byte 484 and three floats at 488, 492 and 496. A 2×2 fixture with count 17 and calibration values 10000, 20000 and 30000 yielded 1, 2 and 3 µm in Java. Before correction Rust produced missing, 1 and 2 µm. The regression test writes literal offsets independently of the parser constants.
- The [FITS standard](https://fits.gsfc.nasa.gov/standard40/fits_standard40aa-le.pdf) distinguishes integer BITPIX 64 from floating-point BITPIX −64. The reader keeps the existing raw big-endian sample convention without applying BZERO or BSCALE. It exposes the first populated image, with no tile decompression.
- The [NRRD specification](https://teem.sourceforge.net/nrrd/format.html) places line skips before decompression and byte skips inside the decoded stream. A raw byte skip of −1 locates data from the end. Tests cover inline prefixes, backwards gzip reads, unambiguous small grayscale stacks, and planar big-endian RGB input. Unlabeled small leading axes still use the Java heuristic. ASCII and irregular file lists still require buffering.

## Verification

- The offline suite passed 1,650 tests, including 1,457 library tests. Five were ignored by default. The strict Java pixel gate was run separately and passed. The other exclusions were two private Incucyte tests, a compressed-tile comparison covered in the previous pass and a superseded SlideBook metadata test.
- The strict gate matched core and OME metadata on all seven inputs. All 254 pixel checks were bitwise matches. The six real fixtures were WFPC2u5780205r_c0fx.fits (8), benchmark_v1.ics (10), P-TRE_12_R3D_D3D.dv (129), 12409.stpm.hed (7), sdub1.pic (18) and dt-helix.nrrd (80). The synthetic IMAGIC fixture added two checks. DeltaVision coverage sampled 64 of 165 planes.
- All-target Clippy with warnings denied, the build without default features, formatting checks on the reviewed modules and git diff whitespace checks passed.
- No fuzzing or benchmarks were run. Performance changes describe avoided reads and allocations. No measured speedups are claimed.
