# Translation audit, 23 December 2026

This pass follows round BZ. The scope is the changed compressed-input, paired-file, JPEG, TIFF, AVI and CellH5 paths and the shared codecs they use. Each round includes parallel review and direct fixes. A new medium or higher issue restarts the count of two clean rounds. Medium includes silently wrong pixels, selecting the wrong reader, losing output data, or disproportionate work on ordinary inputs.

## CA

- Wrapped TIFF and other compressed tile sources now return bytes from logical offsets. Plain files retain physical file ranges. A bounded replay buffer avoids restarting gzip or bzip2 for nearby seeks.
- NIfTI pairs can use different wrappers. Either file can open the dataset. Relative seeks preserve read-ahead for narrow crops.
- JPEG windows keep neighboring chroma samples. VMS indexes restart markers incrementally.
- AVI writes a frame index and handles odd-width 4-bit DIB rows. Raw crops read the requested rows. CellH5 checks completeness before truncating a destination and respects the input axis order.

## CB

- ICS1 paired lookup now uses the same wrapper preference as NIfTI. Reader selection checks the header when opening pixel files, including memoized opens.
- TIFF avoids retrying a successful NDPI window and reuses a prepared JPEG strip when restart decoding is unavailable. Separate component scans fall back to complete decoding. Grayscale restart geometry and NDPI marker origins were corrected.
- CellH5 discards stale staging after failed output creation. AVI reconstructs dependent frames on random access and handles AVI1 grayscale and RGB correctly.

## Independent checks

- Compared six Pillow-generated JPEG strips in TIFF with 4:4:4, 4:2:2 and 4:2:0 sampling, with and without row restart markers. All 510 three-row crops matched the full decoded planes. Full planes also matched between restart modes.
- Compared eight 64×48 frames each of uncompressed AVI, Cinepak and Microsoft Video 1 with FFmpeg RGB output. All matched exactly, including repeated nonsequential reads against the sequential Rust results.
- FFmpeg read an odd-width two-frame planar-input AVI from the Rust writer with exact RGB values. h5py confirmed the 3×2×2×3×5 channel dataset and expected channel, time and depth indices for twelve planes submitted in reverse order.

## CC

- Preserve per-strip Cinepak color tables between frames in AVI and QuickTime. An independent two-frame example reused an entry absent from the previous output pixels. FFmpeg returned gray 77 where the old decoder returned black. MS Video 1 now writes directly to top-down output.
- Check the shared stack-writer dimensions before creating an AVI. An integration test caught a changed diagnostic during CB.
- Analyze 7.5 pairs recognize their 348-byte header signature and use Analyze-specific axis and unit metadata. Paired lookup includes mixed-case wrappers.
- NDPI bottom-edge tiles describe their partial height. A narrow JPEG or JPEG 2000 crop no longer reserves full-width rows before choosing the decoding path.
- The full run at CC passed 2,820 tests with six ignored.

## CD

- Y-first ICS reads now follow file order for gzip crops. Analyze text fields use their actual NUL-terminated contents.
- QuickTime previously imitated a Java RPZA branch that discarded decoded pixels. The corrected path returns RGB and preserves unchanged blocks across frames. Indexed RPZA blocks now decode compact as well as explicit encodings and use the correct endpoint order. FFmpeg confirmed the red-channel sequence 0, 82, 165, 255 for palette indices 0 through 3.
- QuickTime replays each frame with its own codec. The first Cinepak flag denotes independent strip tables. Animation RLE accepts 128-pixel repeats. Both AVI and QuickTime retain the file handle for sequential wrapped reads.
- NDPI windows exceeding JPEG's 16-bit dimension limit are assembled from smaller crops. VMS can window horizontally as well as vertically.

## CE

- AVI metadata discovery skips frame payloads. RIFF traversal retains offsets in file order and resolves index entries against those offsets. A regression uses a declared 512 MiB frame with no available payload.
- QuickTime raw grayscale and byte-aligned RGB rows are handled correctly. Animation RLE preserves skipped pixels on full-height and unchanged frames.
- ICS Y-first windows follow file order even with interspersed channel and Z axes.
- Generic TIFF restart indexes are built incrementally and cached on the physical layout. Predictor-bearing strips retain the ordinary predictor pass. This supersedes CB's temporary strip reuse.
- Extended the crop comparison to 27 TIFFs, combining three chroma modes, three restart modes (none, row, individual MCU) and three table layouts (inline, separate with SOI, separate without SOI). All 2,295 crops matched and each full decode matched its inline reference.
- AVI and QuickTime comparisons used FFmpeg-generated 8-frame samples. The QuickTime cases covered RPZA, Cinepak and Animation RLE. Both gzip and bzip2 versions of all six movies matched the unwrapped FFmpeg references for sequential and random requests.

## CF

- Retry after a failed compressed skip or failed ICS buffer refill now avoids cached false EOF and stale pixel data.
- AVI recognizes AVIX continuation segments and keeps audio stream formats separate from video headers. QuickTime reads only the requested raw rectangle, handles 16-bit RGB555, and accepts a complete animation changed-line window.
- Checked odd-width QuickTime crops for RGB555, 24-bit RGB, ARGB and grayscale. On the 63-pixel RGB movie FFmpeg wrote 190 bytes per row but its own decode advanced 189. The Rust output matched the original generated RGB pixels, including the second and later rows. The other three layouts matched FFmpeg decoding directly.
- NDPI grid reuse now accounts for the physical IFD after remapping. The TIFF JPEG strip decoder accepts BYTE as well as UNDEFINED tables.

## CG

- A failed CellH5 finalization no longer appears successful on a second close. A failed NIfTI or Analyze reopen no longer leaves old metadata or pixels accessible.
- AVI selects the first video stream, counts dropped and repeated samples, and honors segment boundaries. JPEG TIFFs with 9–16-bit precision no longer unpack the decoder's 16-bit samples a second time.

## CH

- AVI validates offset origins across each index and honors deliberate omissions in mandatory indexes.
- RGB ICS calibration follows the channel-first dimensions. Failed ICS and missing NIfTI pixel-file reopens clear the previous state.
- Signed high-precision JPEG TIFFs use the declared precision for sign extension and inversion. Regressions cover strips and tiles in both byte orders.

## CI

- An FFmpeg-generated AVI with audio first and two video streams stored the second video's 32×24 size in the main header. Rust combined the main width with the selected stream's height, reporting 32×48. Multi-video files now use the selected bitmap's dimensions together.
- Verified 64×48 output and all eight frames against the first video stream, including nonsequential reads.
- QuickTime starts cold delta seeks at the preceding declared sync sample. Scalar ICS writes an explicit unknown time unit when no increment was supplied, preventing a spurious 1 ms interval on readback.

## CJ

- TIFF restart crops preserve fancy chroma interpolation when the final interval is four pixels wide or less. Window sizing now accounts for the decoded width of whole restart intervals.
- AVI batches reads for standard and field OpenDML indexes. A regression checks 2,049 entries with fewer than 16 reads.

## CK

- The JPEG window budget now also accounts for intervals spanning multiple MCU rows and the actual aligned height of the decoded band.
- Missing ICS spatial calibration stays unspecified. Mixed-case pixel filenames produce matching header names.
- An independent 98-pixel-wide 4:2:0 JPEG reproduced the right-edge mismatch on the pre-fix build. The corrected build passed 4,680 one-pixel comparisons at the last five columns of widths 97–104 with three sampling modes and restart intervals of one block, one row and two rows. The comparison used full decodes of equivalent JPEGs without restart markers.

## CL

- NDPI now divides crops at restart boundaries when the encoded span would exceed the JPEG dimension limit, even for a two-pixel request. The regression exercises horizontal and vertical crossings.

## CM

- A later OpenDML index covering frames from an earlier RIFF no longer causes those frames to appear twice.
- ICS protects an active destination and its metadata during retries. Stack writers share checked plane-size arithmetic, and ICS validates both size and plane count before file creation. Already formatted samples can be borrowed.

## CN

- Dropped AVI samples keep their positions in cross-segment OpenDML indexes. A regression combines located, unlocated and trailing drops.
- ICS1 opens both destinations before truncating existing contents. Output lengths are checked against file-offset limits. The pair is still written in place, so a later device write failure is not atomic.
- Wrapped TIFF compressed tile reads reuse the active parser stream. Plain original-byte requests retain physical file ranges.

## CO

- An unlocated trailing drop in an OpenDML index now uses the matching empty physical chunk at a segment boundary. Tests cover all four combinations of recorded and missing drop offsets.
- A single compressed block cannot represent separately stored RGB planes. The TIFF compressed-tile API no longer advertises a full-color block when it can only supply the first channel. Decoded access is unchanged.
- The Java 9 compressed tile check caught three NDPI CRC mismatches introduced during this audit. The last restart marker before EOI had been removed. Restored that marker while retaining corrected dimensions for partial tiles. Kept the original Java CRC expectations.

## CP

- Repeated AVI delta packets across dropped frames reuse their decoded reference. Wrapped Motion JPEG AVI, QuickTime, Norpix, older ND2 and cellSens ETS extractions reuse the reader's existing handle. Wrapped ETS paths select the correct reader through the logical filename.
- The unchanged Java compressed-tile checksums passed after restoring the NDPI restart marker.

## CQ

- Modern ND2 also reuses its reader. A wrapped JPEG 2000 support query can transfer the probed payload directly to extraction. The single-entry cache keys on physical chunk position and length and resets on close.

## CR

- TIFF strip geometry follows the image bounds when the offset array has padding or RowsPerStrip is maximal. The compressed API checks missing or truncated ranges without changing sparse zero-fill decoding.

## CS and CT

These were the first consecutive rounds with no new medium or higher findings. Each used three parallel reviewers. CS rechecked the strip grid, compressed API, paired readers and writers, and video and ND2 caches. CT rotated the assignments and checked those paths again.

- CS fixed a lower-severity mismatch where an ND2 JPEG 2000 prefix of seven bytes was accepted for decoding but missed during compressed extraction.
- CT reused the ND2 frame prefix after a split compressed read, avoiding an extra seek across concatenated gzip members. Invalid map extents fall back to scanning.

## Limits

The review covers the paths listed above. It does not certify every reader or every possible file. Large backward seeks beyond the replay buffer may restart a compressed stream. A restart interval is the minimum independently decodable JPEG unit, so the window budget cannot subdivide a single interval. The paired ICS write limitation is described in CN. No fuzz tools were used.

## Final verification

- `cargo test --offline --no-fail-fast` passed 2,871 tests with six ignored. The Java writer checks ran with the local Bio-Formats 9 jar.
- Separately enabled the strict Java pixel gate, compressed-tile checksums and thumbnail oracles. All three passed. The strict comparison matched core metadata and bitwise pixels on seven series and OME metadata on five files covering JPEG, SVS, Canon DNG, Nikon NEF and gzip Operetta TIFF.
- `cargo check --offline --no-default-features`, `cargo clippy --offline --all-targets` and `git diff --check` passed. Strict Clippy with warnings promoted to errors remains blocked by repository warnings. The ordinary Clippy run reported no primary warning spans on lines added in the working diff.
- Independent comparisons used local, temporary fixtures. The deterministic regressions in the Rust tests remain in the repository.
