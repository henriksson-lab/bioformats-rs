# Follow-up fixes and verification

This record follows the [parallel review](translation-followup-2026-12-20.md). The [nine upstream issue drafts](issues/README.md) include executable synthetic examples.

## JPEG 2000

The shifted-origin error was in the standalone Bio-Formats reader. It now inspects the header, translates relative rectangles to codestream coordinates, uses the shared component packer and reuses an existing plane when available. Independent, uncached comparisons against full planes passed for 70 crops each on shifted single-tile, shifted nine-tile and zero-origin codestreams.

Wavelet reduction required access to the decoder's internal reduction parameter. The sibling openjpeg2-pure-rs checkout now exposes `Decoder::decode_reduced_slice` in 0.2.0. Existing decode methods retain their signatures. Reduced image and component bounds use both endpoints, including for nonzero origins. The decoder suite passed with 13 HTJ2K reference files. OpenJPEG 2.5.2 level-one results matched sample for sample for 128 × 96, 131 × 97 and 17 × 13 inputs. Bio-Formats retains floor-sized levels and crops using the decoded stride. The 65 × 48 output matched all 3,120 samples of the row-wise reference crop.

**Release dependency.** The Bio-Formats manifest requires openjpeg2-pure-rs 0.2.0. This checkout uses an ignored Cargo override for the sibling. Publish the decoder before relying on registry-only builds. For development with both checkouts side by side, use the following local Cargo configuration.

```toml
[patch.crates-io]
openjpeg2-pure-rs = { path = "../openjpeg2-pure-rs" }
```

## Corrections and tradeoffs

- DICOM uses source layout and UIDs when grouping, sorts actual instance numbers, propagates positions, preserves native integer widths, normalizes writer byte order and validates provider sequences. Unsupported floats fail early. Native one-bit samples are unpacked, including consecutive frames starting inside a byte. Indexed WSI positions and direct row reads avoid repeated frame scans and full native crops.
- MRC preserves signed bytes and two-component complex samples. Invalid modes, unsupported writer types and incomplete planes fail explicitly. The version field is at byte offset 108. RGB rows include all three samples.
- XRM and VFF reject short requested rows. VFF validates dimensions independently of field order. StreamPix distinguishes allocation from recorded blocks and converts raw BGR to RGB. Camera dispatch gives stronger signatures precedence.
- SlideBook7 reuses array descriptors, reads raw regions directly and preserves sample types, byte order and multi-digit channels. ETS preserves background margins, indexes coordinates and exposes PNG/BMP tile identities. OBF distinguishes declared partial stacks from premature EOF. SimFCS prefers validated dimensioned compressed streams. PicoQuant uses version-specific wrap semantics, treats frame markers as triggers and rejects unsupported correction settings.
- Cache and reader wrappers preserve sample transformations, metadata options and compressed access where applicable. Incompatible shared memos are bypassed. ZIP temporary files have scoped ownership. MetaImage streams forward and only restarts on uncached backward access. FakeReader retains physical units through conversion. Inline OME-XML JPEG 2000 uses the requested sample order.
- Unaligned NDPI restart grids and raw access to synthetic JPEG 2000 levels are declined when the advertised bounds cannot describe the payload. This avoids returning misleading compressed data.

The Rust readers were also run directly on the issue attachments. MRC RGB, XRM and VFF full planes matched their individual rows. SlideBook7 read channel 10 of 11 and returned the four expected uint32 values 65537–65540. CellSens has a synthetic positive-origin regression. The tests do not establish performance on all vendor datasets. No throughput benchmark or fuzzing was used.

## Final verification

- The offline suite passed 1,594 tests with zero failures and five ignored. The separately run compressed tile check covered 18 series before and after reopening.
- Strict Java 9.0.0 comparisons matched 31 series across 11 files. Fifteen series matched bitwise and 16 within JPEG tolerance, with no CRC-only relaxations. All 15 writer comparisons passed. These comparisons use the existing parity selection, separate from the deliberately divergent bug examples.
- The combined ZIP was unpacked and all four Java probes were run with a 192 MiB heap cap. The Rust reader returned [1, 0, 1, 0, 1] on the same DICOM attachment that Java returned as [21, 0, 0, 0, 0]. A separate three-frame Rust regression verifies packed frame boundaries.
- Clippy with warnings denied, the build without default features, changed-file formatting checks and Git whitespace checks passed. The optional external QuickTime and PicoQuant samples were unavailable. The active PicoQuant integration target passed 21 tests.
