# PR #15 follow-up ideas

See the [post-9.0.0 reassessment](pr-15-reassessment.md) for current coverage and priorities.

[PR #15](https://github.com/henriksson-lab/bioformats-rs/pull/15) at `8c3bb92`, reviewed against Java `d54bf462e3` on 2026-12-20. Do not merge as a batch. Reimplement suitable changes independently. Verify each against the current Java target and fixtures before adopting it. These are suggestions, not completed fixes.

| Area | Follow-up |
|---|---|
| IMOD | Keep Java's unchanged pixel buffer. Its contour rendering is commented out. Skip default line and mesh rendering. |
| Alicona | Check Java string handling for NUL/CR/LF magic. Defer depth row padding, texture bounds changes and conversion of sentinel values to NaN pending upstream support. |
| Spider | Defer the zero IREC and nonpositive MAXIM exception to Java's header calculation. |
| INR | Defer float and CPU byte-order changes pending upstream support. |
| Zeiss XRM | Match Java's ImageData prefix for numbered directories. Treat the .xrm suffix as a separate extension. |
| MicroCT | Remove stale .ctf routing after checking dispatch. Java uses .vff. Compare sibling handling before adding binary, size or read-error filters. |
| LOF/MRC | Reproduce false MRC detection and compare Java reader ordering and signature checks. |
| PCO B16 and Norpix | Test registration of the extra readers, including Norpix 0xFEED and UTF-16LE headers. Check collisions with other .seq readers. |
| FEI SER | Test the byte-order prefix, header offsets and both endian modes. |
| MetaImage | Test binary LOCAL payload boundaries, Zlib and normalized byte order. |
| PicoQuant | Validate PicoHarp T3 marker rasterization and timestamp wraparound on real fixtures. |
| SimFCS | Test compressed .r64/.i64, dimension headers and legacy headerless files. |
| Memoizer | Evaluate postcard and a versioned cache header separately. Check invalidation of old bincode caches. |
| Dependencies | Review quick-xml, cfb, rusqlite, zip and criterion separately. Preserve the current HDF5 pin and run regression tests. |
| zstd-pure-rs | Revisit after the upcoming version beyond the proposed 0.2 update. |
