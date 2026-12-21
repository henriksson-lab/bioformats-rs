# Translate Bio-Formats 9.0.0

**Status** · Completed 2026-12-20. The [commit checklist](audit/upstream-9.0.0-checklist.md) contains all 117 commits in 30 first-parent steps. The [update record](audit/upstream-2026-12-20.md) describes the implementation, tests and remaining coverage gaps.

Start at `d54bf462e3cbe07715c6002eb614e2ced2278189`. Translate through [v9.0.0](https://github.com/ome/bioformats/releases/tag/v9.0.0) at `8683f316a394f145f567bf7078de9f5c6309c894`. Account for the final Maven version bump and finish at `06a96f3988b0c99b3846853006e34b5617c2b92b`, the develop tip fetched on 2026-12-20. The release and tip have identical Java sources. Track later arrivals in a new range.

## Before editing

1. Confirm the pinned range and clean Java reference. Keep Java source read-only. Use a separate target build or a verified 9.0.0 package for comparison. Record the jar version and checksum. Preserve the bundled jar.
2. Run the existing suite and capture baseline parity on the same fixtures planned for the update. Record existing failures, skipped inputs and the reference jar used for each run. Include both feature configurations below.
3. Use the existing updaterust scan and first-parent export in `.tmp/upstream-2026-12-20/` as an index. If missing, run the following from the repository root.

```bash
u=/home/mahogny/github/claude/updaterust
"$u/target/release/updaterust" scan -c "$u/updaterust.toml" --only java-bioformats --no-fetch --min-severity low --all
"$u/target/release/updaterust" plan -c "$u/updaterust.toml" bioformats-rs/java-bioformats --first-parent --include-noop --no-fetch --out .tmp/upstream-2026-12-20
```

The export follows local refs. If they have moved, use the pinned checklist and Git diffs for this replay.

## How to process a step

- Read each commit in the checklist in order. For merge commits compare the entire first-parent diff, including conflict resolutions. Exported merge patches can omit branch commits.
- Map changed Java methods and tests to Rust. Preserve control flow and output where possible. Retain optimizations only with equivalence evidence. For an existing equivalent, cite its Rust location and a regression check. Separate JVM-only changes from observable effects.
- Combine a change with its correction when the earlier state would introduce a known defect or a change is reverted. Review both diffs and implement the combined result. Record the grouping and why. Keep unrelated behavior changes separate.
- Run focused tests after each coherent change. Record upstream IDs, Rust commit, tests, fixture coverage and remaining gaps in the checklist. For a skipped port record the reason. Resume at the first unchecked row.

```bash
git -C java-bioformats show --stat "$commit"
git -C java-bioformats diff "${commit}^1" "$commit"
git -C java-bioformats diff "${first}^1" "$last"   # combined result for adjacent steps
```

## Ordered work

| Steps | Work and acceptance checks |
|---|---|
| 01–02 | **Close and reopen together.** Cover file-only close, full close, delegated readers, TIFF array streams and memoized reopen across the 19 affected readers. Compare metadata and pixel reads before and after reopening. |
| 03–04 | Review TurboJPEG packaging and Guava removal separately. Check OME-XML Base64 decoding, Slidebook series grouping and any observable ordering changes. |
| 05–08 | Classify CI, JSON dependency, Docker and workflow changes individually. Check for effects on metadata parsing. |
| 09 | **DICOM writer.** Support tag providers alongside JSON paths. Test registration order, malformed inputs and tag readback with Java. |
| 10–19 | Review publishing, ome-common 7, deployment, Javadoc and RC version changes. Inspect API and dependency effects before recording reasons for no Rust edits. |
| 20 | **Physical sizes.** Port the missing-value regression test and verify absent and present sizes at multiple scales. |
| 21 | Review the CDM update for NetCDF behavior and fixture impact. |
| 22 | **SlideBook7.** Follow the branch history through Base64 and crosshair annotations, YAML conversions and per-reader encoding, then file detection, cleanup and corrected montage handling. Test each part against the merged behavior using both SlideBook7 integration suites, used files, annotations and pixel crops. |
| 23 | Classify the Guava dependency bump separately from the earlier removal. |
| 24–25 | **OBF complex stacks together.** Use the corrected RGB, valid bits and byte stride from step 25. Check both precisions, real/imaginary channel order, plane offsets, OME metadata and unchanged real-valued stacks. |
| 26 | Record upstream contribution documentation as a documentation change. |
| 27 | **Compressed tiles.** Follow the detailed sequence below. |
| 28 | Review warning cleanup. Pair `c7fe0c45ab` with its revert `c52fe9018f`. Check units, enum coercion and numeric conversions for observable differences. |
| 29–30 | Verify the release tag and Maven-only snapshot bump. Reconcile all checklist entries with the cumulative diff before advancing the pin. |

### Step 27 checkpoints

1. Review the initial OME-TIFF and Fake implementations with their later fixes. Map Java tile bounding boxes to the Rust compressed tile API and wrappers. Test shifted origins, overlaps and edge tiles.
2. Apply the corrected reader rules for CellSens, Fake, OME-TIFF, MinimalTIFF, NDPI, SVS and tile stitching. Test planar restrictions, resolution changes, zero origins and cropped boundaries.
3. Verify missing DICOM tiles, unchanged caller buffers and fallback when codecs are unsupported. Limit lazy TIFF array handling to offsets and counts. Exercise repeated access after reopening.
4. Port the upstream compressed-tile checks. Compare geometry, encoded ranges and decoded pixels against Java and ordinary region reads. Record codec tolerances and missing real fixtures. Preserve existing Rust fast paths where verified.

## Validation and completion

Run focused checks throughout, then repeat the baseline suite. Set `target_jar` to the verified 9.0.0 jar. Both harnesses accept the same jar override.

```bash
cargo test
cargo check --no-default-features
BIOFORMATS_RS_JAVA_PARITY_JAR="$target_jar" BIOFORMATS_RS_JAVA_PARITY=1 BIOFORMATS_RS_JAVA_PARITY_STRICT=1 cargo test --test java_parity_test -- --nocapture
BIOFORMATS_RS_JAVA_PARITY_JAR="$target_jar" BIOFORMATS_RS_JAVA_PARITY=1 cargo test --test java_writer_parity_test -- --nocapture
git diff --check
```

Check changed Rust files for formatting. Record actual fixture and series counts, metadata and pixel differences, skipped tests and unresolved gaps. Investigate regressions against the baseline. Verify every upstream commit has a disposition and that the grouped diffs cover the entire range. Then advance the Java checkout, update the README pin and audit record, and check updaterust status for the Java source.

## Independent maintenance

ZarrReader has been removed. Exclude the standalone Java ZarrReader repository from translation and parity tracking. Users can choose a dedicated array API. Keep [PR #15 ideas](audit/pr-15-suggestions.md) separate too.

See the [previous completed replay](audit/upstream-2026-10-26.md), [archived August plan](audit/archive/2026-10-26/UPSTREAM_TRANSLATION_UPDATE_PLAN.md) and [other parity work](TOFIX.md).
