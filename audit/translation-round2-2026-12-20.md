# Parallel translation review, 20 December 2026

Three agents compared ND2, Amira/NorPix/XRM and OME-XML/ZIP with the Java sources. The main review covered NIfTI, wrappers and integration. This pass changed Rust only. It preserves behavior that improves on Java where format semantics or explicit tests support the difference.

| Area | Behavior corrected | Work avoided |
| --- | --- | --- |
| ND2 | Whole planes and crops agree on prefix lengths, odd-width padding and channel extraction. Truncated raw frames cannot borrow pixels from the next chunk. Failed reopens clear state. | Read raw rows directly, bound zlib output and reuse the last decoded frame up to 16 MiB. |
| Amira | Resolve channel markers and labels, preserve units and support out-of-order ASCII planes. | Index text planes and read raw regions by row. |
| NorPix | Check decoded JPEG dimensions and handle a missing final timestamp. | Reuse bounded decoded data for successive crops. |
| Zeiss XRM | Convert millisecond exposure to OME seconds and preserve numbered projection keys. | Index list keys once. |
| OME-XML | Preserve blank planes, select the physical companion TIFF page, normalize byte order and handle packed and split RGB. Multiple uniform RGB channels use total SizeC and a separate per-plane sample count. | Reuse the companion reader and weave only the requested sample columns. |
| ZIP | Resolve conflicting names during reader selection and forward metadata and orientations. | Avoid extra metadata reads. |
| NIfTI | Respect active dimensions, extra color planes and spatial units. Convert temporal spacing to seconds. Apply the 352-byte minimum for single-file data. | Stream raw and gzip regions. Resume forward gzip reads and restart on backward seeks. |
| Wrappers | Preserve axis orientations through dimension permutations and memo hits. Keep rich metadata and active resolution for single files. | Reuse the first reader, skip identity maps and serve crops from cached planes with correct LRU updates. |

The [NIfTI-1 header definition](https://raw.githubusercontent.com/NIFTI-Imaging/nifti_clib/master/niftilib/nifti1.h) supports unsigned RGB24 and RGBA32. Rust avoids Java switch fallthrough on these types. Bit-packed binary NIfTI and mixed OME-XML sample counts return explicit errors. The memo format version changed so older entries will be rebuilt.

## Verification

The tests use deterministic fixtures. No fuzzing or performance benchmarks were run. The optimizations describe changes in I/O, allocation and reuse without claiming measured speedups.

- The offline suite passed 1,635 tests with five ignored. Two ignored Java gates passed separately. The remaining exclusions cover two private Incucyte tests and one superseded SlideBook YAML behavior.
- After eliminating a duplicate ND2 layout probe, all 1,442 library tests passed again.
- Java Bio-Formats 9 matched core metadata, OME metadata and 219 bitwise pixel checks for BF007.nd2, test.am, tubhiswt_C0.ome.tif and both zstat1.nii and zstat1.nii.gz. The Amira comparison sampled 64 of 114 planes. The separate compressed-tile test passed for 18 series across OME-TIFF, SVS, NDPI, VSI and DICOM.
- Synthetic tests cover cases outside these real files, including RGB NIfTI, multi-channel RGB OME-XML round trips, short ND2 frames, XRM units, NorPix JPEG crops and memoized orientations.
- All-target Clippy with warnings denied, the no-default-features build, formatting checks on the reviewed Rust modules and git diff whitespace checks passed.
