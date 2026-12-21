# Second translation audit · Reader layouts and region access

This pass followed the [Bio-Formats 9.0.0 review](translation-review-9.0.0.md).
Three parallel reviews and a separate LOF, MRC and codec review compared
the working tree with Java `06a96f3988` and independently constructed data.
The [PR #15 reassessment](pr-15-reassessment.md) identified several of the
questions. The fixes were implemented independently.

## Behavior changes

| Reader | What went wrong | Change and evidence |
|---|---|---|
| Leica LOF | Some valid headers looked like 112 × 128 × 3882 MRC data. Counting the trailer as pixels also let XML leak into short planes. | MRC probes check mode and dimensions together. LOF uses the declared memory boundary and Y byte increment. Tested normal dispatch, two memoized opens, padded rows and a short last plane. |
| MRC | The old Rust crop allocated a full plane and a second flipped copy. Java's reversal loop swaps only one sample per pixel in RGB. | Read the requested rows and reverse complete rows in place. A two-plane RGB fixture includes an extended header and an odd crop height. Preserve blank fills for truncated planes. |
| Alicona AL3D | NUL-terminated fields and independent depth and texture padding could cause rejection or shift samples. | Parse Latin-1 fields and offsets, align rows in bytes and combine the stored byte planes. Preserve raw depth sentinel bits. Compared with the [Surfalize reader and writer](https://github.com/fredericjs/surfalize/blob/main/surfalize/file/al3d.py). Exercised two new tests and three archived checks. |
| Zeiss XRM | Numbered ImageData directories could be missed. Java can ignore the requested vertical offset. | Map global ImageN indices across numbered stores without allocating absent indices. Read only the requested bottom-up rows. Tested numbered stores, missing indices and short streams. |
| SPIDER | Optional IREC could cause a nonexistent second header to be skipped. Stack headers occur per volume. | Validate layout against file length. Support indexed volumes in physical order and retain implicit per-slice layouts where the lengths fit. See the [SPIDER file description](https://spider-em.github.io/SPIDER/docs/image_doc.html). |
| INR | Java's fixed byte order and integer interpretation lose float values. VDIM samples are interleaved at each voxel. | Honor CPU, float width and vector layout while preserving the XYZTC axes. Recognize extended headers with a final marker at the position implied by payload length. Compared with [CGAL ImageIO](https://github.com/CGAL/cgal/blob/main/CGAL_ImageIO/include/CGAL/ImageIO/inr_impl.h). |
| FEI SER | Reading the series identifier at byte zero missed the byte-order prefix. | Read 32- and 64-bit offset tables and retain prefixless compatibility. Standard II and additional MM inputs are tested synthetically. See [FEI header layout](https://personal.ntu.edu.sg/cbb/info/TIAformat/index.html) and [offset widths](https://openreadout.github.io/openreadout/formats/ser.html). |
| MetaImage | The header parser could continue into LOCAL binary data. Normalized pixels retained a conflicting endian flag. | Stop at the payload, handle HeaderSize and report the byte order returned. Stream compressed crops and seek directly for raw crops. See [ITK MetaIO](https://docs.itk.org/en/latest/learn/metaio.html). |
| JPEG 2000 | Mapping output coordinates as component indices could repeat the last subsampled value. Fallback packed a full image and then cropped it. | Map coordinates using component spacing and the image origin. Interleave only the requested rectangle after a full decode. A synthetic odd-width test verifies an off-center crop and reduced sampling. |

## Validation and limits

- The final offline Cargo suite passed 1,556 tests with five ignored. Clippy with warnings denied, the build without default features, changed-file rustfmt checks and Git whitespace checks passed.
- The strict Bio-Formats 9.0.0 comparison matched core metadata for 31 series and OME metadata on 11 files. Fifteen series matched bitwise and fourteen passed the JPEG rules. The two largest NDPI and VSI levels exceeded the 512 MiB pixel budget. All 15 writer cases passed.
- All 21 focused JPEG 2000 tests passed. A standalone lossless 64 × 32 4:2:2 codestream reproduced the expected component values across a full image and two 11 × 3 crops starting at columns 6 and 7.

- The real MRC file `EMD-2225.map` matched Java 9.0.0 for core and OME metadata and all 128 pixel comparisons. The real MetaImage file `HeadMRVolume.mhd` matched the raw source for all 42 full planes and 42 crops.
- Cargo disables test autodiscovery here. Registered the existing `stub_extended_test` target under the GPL feature. All 14 checks ran, including the two new LOF tests.
- A separate debug executable read the last three bytes of a 32,768 × 32,768 sparse LOF plane through ImageReader. The bytes matched and peak process RSS was 27,840 KiB on this machine. This is a memory check on a 1 GiB logical plane. No throughput benchmark was run.
- LOF, XRM, Alicona, SPIDER, INR and FEI SER coverage is synthetic. MetaImage and FEI SER have no direct reader in the pinned Java tree. Additional vendor samples would strengthen coverage of uncommon layouts.
- The openjpeg2-pure-rs 0.1.1 decoder caught internal panics in several region tests. The fallback returns matching pixels but still decodes full component planes. The [follow-up](reader-fixes-2026-12-20.md) fixes the decoder in the local 0.1.2 checkout.
