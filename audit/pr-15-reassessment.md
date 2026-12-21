# PR #15 after the Bio-Formats 9.0.0 update

Reviewed the [four-commit PR](https://github.com/henriksson-lab/bioformats-rs/pull/15)
using `git diff 7008bddd05..8c3bb92665` across 33 files. Compared the patch
with Rust `b05a410` plus the December 20 working tree and the Java checkout
at `06a96f3988`. This is a source review. No PR code was applied or run.
The [initial notes](pr-15-suggestions.md) remain available for context.

**Keep the PR unmerged.** The status column includes independent fixes from the [second reader audit](reader-layout-review-2026-12-20.md) and its [follow-up](reader-fixes-2026-12-20.md). Covered means the specific behavior was addressed in Rust. Real-file limits are listed separately.

| Area | Status | Evidence and recommendation |
|---|---|---|
| IMOD | Declined | `gpl/sem.rs` returns the blank plane expected from Java's inactive drawing code. The PR draws contours and meshes. Keep any visualization opt-in and separate from raw reads. |
| Alicona magic | Covered | NUL and space padding accepted. Latin-1 metadata fields tested. |
| Alicona payload | Partial | Depth alignment and texture byte-plane crops tested synthetically. Retain raw float depth values. Real odd-width files remain useful. |
| Spider | Covered | Optional IREC and per-volume offsets tested. Indexed stacks use physical order. |
| INR | Covered | CPU selection, float typing, interleaved components and extended headers tested. |
| Zeiss XRM | Covered | Numbered stores, sparse indices and .xrm dispatch covered synthetically. Vendor files would help verify uncommon layouts. |
| MicroCT VFF | Covered | Removed stale .ctf routing. Bounded header and sidecar reads skip binary and non-file companions without a blanket file size limit. Tested crop row ordering. |
| LOF and MRC | Covered | Full LOF fixture with MRC-like dimensions exercises normal and memoized detection. MRC checks legacy dimensions and mode in the same byte order. |
| PCO B16 and Norpix | Covered | Registered both readers. Tested variable and legacy B16 headers, StreamPix FEED with UTF-16LE, legacy ASCII and TIFF SEQ dispatch. |
| FEI SER | Covered | Both offset widths, II, MM and prefixless headers tested synthetically. No real SER file available. |
| MetaImage | Covered | LOCAL boundaries, endian reporting and HeaderSize handling fixed. Reuse the last compressed region or plane up to 8 MiB. |
| PicoQuant | Covered | Synthetic PicoHarp T3 counts cover rollover, combined markers, detector and lifetime mapping across two frames. T2 remains metadata only. |
| SimFCS | Covered | Dimensioned B64 and compressed R64/I64 coexist with raw frames. Large compressed data uses streaming reads. |
| Memoizer | Covered | Versioned bincode cache header. Stale and corrupt entries regenerate. A postcard migration is optional. |
| Dependency adapters | Outstanding | The PR's quick-xml 0.42, zip 9, cfb 0.16, rusqlite 0.43 and criterion 0.8 changes remain separate migrations. XML and archive call-site edits in SlideBook7, OBF, HCS, ZIP and other readers are API adaptations. Recheck escaped text, attributes, archive entry names and both feature sets when upgrading. |
| HDF5 | Covered | The git revision remains pinned. Preserve the independent Imaris changes on main. |
| zstd-pure-rs | Declined for now | Keep the reminder to revisit the release after the PR's proposed 0.2 update. |
