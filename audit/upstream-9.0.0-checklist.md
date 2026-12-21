# Bio-Formats 9.0.0 commit checklist

The [update record](upstream-2026-12-20.md) covers the Rust working tree and test evidence for the [translation plan](../UPSTREAM_TRANSLATION_UPDATE_PLAN.md). Each checked row belongs to the first-parent step where it became reachable. Checks record disposition, including superseded changes and Java-only work.

## Step 01 · 12d92de675

Combined with 02. File-only close in `src/registry.rs` releases the reader and its delegated streams. Reopening restores selection. See the memoizer and compressed tile checks in the update record.

- [x] [`f758eb9fdf`](https://github.com/ome/bioformats/commit/f758eb9fdf9be4ae1cfd4d0150361a41fcf8f562) Expand memo usage test to cover reopening when only the file was closed
- [x] [`075fb82a15`](https://github.com/ome/bioformats/commit/075fb82a153c3ccd83caeb760edd8cc99843e7cf) Make sure `close(true)` behaves as intended
- [x] [`c1b3d7bc58`](https://github.com/ome/bioformats/commit/c1b3d7bc58049719ada42ecf8f5b50913e1fb8b3) Make sure IFD array streams are set correctly
- [x] [`c1022fdb42`](https://github.com/ome/bioformats/commit/c1022fdb42e86747773cecbd5f66a5cb902d8591) Override `reopenFile()` when a helper reader is used
- [x] [`12d92de675`](https://github.com/ome/bioformats/commit/12d92de675a975d2c2b9afe4f88b944e74813892) Merge pull request #4496 from melissalinkert/4412-test-case

## Step 02 · f6d3bea185

Combined with 01. Rebuilding the reader avoids reuse of a closed input stream. Full close clears the saved state. Tested by `file_only_close_reopens_with_metadata_and_selection`.

- [x] [`744505c7d6`](https://github.com/ome/bioformats/commit/744505c7d64e062fa1a517de7cf40b1d4163ac33) Fix null pointer exception on reopen by ensuring input stream is closed properly
- [x] [`f6d3bea185`](https://github.com/ome/bioformats/commit/f6d3bea185bd84aa44b4f8d7fcda54c03678e557) Merge pull request #4412 from tlambert03/fix-null-pointer-on-reopen

## Step 03 · 6c69b36f0d

The TurboJPEG JNI dependency moved. Rust JPEG decoding uses its own codec. The JPEG fixture comparisons exercise this path.

- [x] [`32c8a3f630`](https://github.com/ome/bioformats/commit/32c8a3f630abd3f20865a3b7df61f75da82b767b) Switch to https://central.sonatype.com/artifact/com.glencoesoftware/libjpeg-turbo/0.1.0
- [x] [`6c69b36f0d`](https://github.com/ome/bioformats/commit/6c69b36f0da06065b008632a467828b29b7d49bb) Merge pull request #4497 from melissalinkert/turbojpeg

## Step 04 · 3f52d063ce

Guava removal affects Java collections and Base64 utilities. OME-XML already decodes Base64 in `src/formats/bsd/ome_xml.rs`. Legacy Slidebook in `src/formats/misc.rs` groups data by pixel block without a Guava multimap. No new on-disk encoding. Legacy grouping lacks new real-file coverage.

- [x] [`7fb1da3519`](https://github.com/ome/bioformats/commit/7fb1da3519bef4af2fa46f84a60d2adac004fbf7) Remove guava dependency
- [x] [`66f81f3061`](https://github.com/ome/bioformats/commit/66f81f3061613fecdb8b5b4eb2b6fc943a574a8c) Fix compile error in test
- [x] [`3f52d063ce`](https://github.com/ome/bioformats/commit/3f52d063ce38fccb251a922bab50fca802b9b077) Merge pull request #4499 from melissalinkert/remove-guava

## Step 05 · 77833925c4

GitHub Actions macOS runner change only.

- [x] [`9e3ffbff94`](https://github.com/ome/bioformats/commit/9e3ffbff94d39d4ff1d2ccaf39cd99028f6871ae) Update `macos-14` to `macos-15`
- [x] [`c4cc1367f1`](https://github.com/ome/bioformats/commit/c4cc1367f12b527aab7e8e773904518d4c16b593) Remove extra Java 21 build
- [x] [`77833925c4`](https://github.com/ome/bioformats/commit/77833925c46f0be6046e6f9bcaa94dc5511aec3e) Merge pull request #4501 from melissalinkert/remove-macos-14

## Step 06 · 0a1635e4ef

Maven org.json bump. Rust uses its own parser. See the malformed JSON check in 09.

- [x] [`7ccec2f962`](https://github.com/ome/bioformats/commit/7ccec2f9627e048a6bd546e61f1009c0ea2aca89) Bump org.json:json from 20231013 to 20260719 in /components/formats-bsd
- [x] [`0a1635e4ef`](https://github.com/ome/bioformats/commit/0a1635e4efe01a90d267e1da2d59ca7bcac1d7f7) Merge pull request #4500 from ome/dependabot/maven/components/formats-bsd/org.json-json-20260719

## Step 07 · 1641b92b9e

Removal of an unused Dockerfile.

- [x] [`e51f280e79`](https://github.com/ome/bioformats/commit/e51f280e7903ad3992732e85620455831ffa64a4) Remove unused Dockerfile from source code
- [x] [`1641b92b9e`](https://github.com/ome/bioformats/commit/1641b92b9ecd4fb9b7f40cffc570021e4c8005ec) Merge pull request #4507 from sbesson/dockerfile_removal

## Step 08 · 2eecc4c3f6

GitHub Actions permissions only.

- [x] [`5563314728`](https://github.com/ome/bioformats/commit/5563314728249db9c2551454bbff51deca5edca4) Add permissions to remaining workflows
- [x] [`3c6915d968`](https://github.com/ome/bioformats/commit/3c6915d96854fe3b0b8eeebd512060b4a08b3e6c) Switch from `write` to `read` for `ant` workflow
- [x] [`6b99ac5d4e`](https://github.com/ome/bioformats/commit/6b99ac5d4ecf421f4f06f7b35806a6c54b0a8d85) Switch from `write` to `read` for `deploy_snapshots` in `maven` workflow
- [x] [`2eecc4c3f6`](https://github.com/ome/bioformats/commit/2eecc4c3f6bf0c4af007a82f4111c27ea4a303c8) Merge pull request #4505 from melissalinkert/workflow-permissions

## Step 09 · f42e71f901

Added JSON and programmatic tag providers to `src/formats/bsd/dicom.rs`. Tested invalid input, nested sequences, registration order, conflict handling and Java readback.

- [x] [`1b27afacb6`](https://github.com/ome/bioformats/commit/1b27afacb6e7358ec7e71998efe77b1705b1baae) Update IExtraMetadataWriter.setExtraMetadata(...) to accept an Object
- [x] [`d12117c48b`](https://github.com/ome/bioformats/commit/d12117c48bd9c9a2d76e188daa5d83d7ab6a3264) Merge branch 'develop' of github.com:openmicroscopy/bioformats into extra-metadata-api-extension
- [x] [`f42e71f901`](https://github.com/ome/bioformats/commit/f42e71f901c25cf86ff34da39a5f63f22543157a) Merge pull request #4243 from melissalinkert/extra-metadata-api-extension

## Step 10 · 70e3607537

Maven publishing profile and repository configuration.

- [x] [`72d853bd64`](https://github.com/ome/bioformats/commit/72d853bd646042d88851f77737d457b8aa529138) Add `release` profile and remove `ome.releases` repository
- [x] [`155eaea275`](https://github.com/ome/bioformats/commit/155eaea275731c60011f579fd2910293c325b5a4) Automatically deploy to Maven Central on release
- [x] [`207415d47f`](https://github.com/ome/bioformats/commit/207415d47f9c3d73d53faa63e06692396afdf9e8) Update `groupId` to `org.openmicroscopy`
- [x] [`6d5597ba3b`](https://github.com/ome/bioformats/commit/6d5597ba3bc77fb827da93908f10a78f0cd430da) Remove `deploy_snapshots`
- [x] [`a4ee731a43`](https://github.com/ome/bioformats/commit/a4ee731a435a9d79d73484de8c95d14e6b735c4c) Merge branch 'develop' of github.com:openmicroscopy/bioformats into publish-workflow
- [x] [`fef06d4cfb`](https://github.com/ome/bioformats/commit/fef06d4cfb1de7aea9b6d7f45477c2fe172ba33d) Remove `ome.snapshots` repository from `pom.xml`
- [x] [`70e3607537`](https://github.com/ome/bioformats/commit/70e3607537304904b5cfc080e5e50485a6626177) Merge pull request #4506 from melissalinkert/publish-workflow

## Step 11 · 3ecd4adbd5

Java ome-common and model dependencies changed. Rust owns the corresponding metadata types. The OME parity comparison covers ten files.

- [x] [`5944f78de1`](https://github.com/ome/bioformats/commit/5944f78de1d461c2e12c0c9aa715f16fa55152d1) Update ome-common to 7.0.0
- [x] [`142cf24f67`](https://github.com/ome/bioformats/commit/142cf24f6757e4961ccaae5b400c1a33abddae1a) Add explicit compile-time guava dependency
- [x] [`d73f886ffa`](https://github.com/ome/bioformats/commit/d73f886ffa4c2090641ddbef95b6b5e717376433) Update ome-model to 6.7.0
- [x] [`f5fe17db23`](https://github.com/ome/bioformats/commit/f5fe17db2372ec2284fd8e229842e2ecdd9fdc9d) Update stubs, metakit, jai, poi, mdbtools, codecs to latest versions
- [x] [`3ecd4adbd5`](https://github.com/ome/bioformats/commit/3ecd4adbd510b8b81fe55c8e74ab0d8214d24755) Merge pull request #4502 from melissalinkert/ome-common-7.0.0

## Step 12 · 0cea8ce232

Maven RC3 version.

- [x] [`0cea8ce232`](https://github.com/ome/bioformats/commit/0cea8ce23271ad8c31c6ffc2fe35a39c2c41579a) Bump release version to 9.0.0-rc3

## Step 13 · af7554d9f3

Maven snapshot version.

- [x] [`af7554d9f3`](https://github.com/ome/bioformats/commit/af7554d9f36ea9d000bddaa158ba323662baeffe) Revert to 9.0.0-SNAPSHOT

## Step 14 · df48f10d75

Maven deployment and contributor configuration.

- [x] [`a393ef0b93`](https://github.com/ome/bioformats/commit/a393ef0b9346fc54208527166f9f4d7bec8674d2) Define developers in parent pom
- [x] [`f22ff94f49`](https://github.com/ome/bioformats/commit/f22ff94f49bfe5ab232032f0d112509ce89b761c) Attach javadocs
- [x] [`5b84ceac45`](https://github.com/ome/bioformats/commit/5b84ceac4549317d7bae6d973ff72920f60d3d9b) Add both licenses used by child poms to parent
- [x] [`df48f10d75`](https://github.com/ome/bioformats/commit/df48f10d75acac3afa179729d34890d59f08b2fc) Merge pull request #4514 from melissalinkert/deploy-fixes

## Step 15 · 523f736484

Maven RC4 version.

- [x] [`523f736484`](https://github.com/ome/bioformats/commit/523f7364840a06f4cf6a75db0e945adb4cf59a9d) Bump release version to 9.0.0-rc4

## Step 16 · 6f9f87fc8b

Maven snapshot version.

- [x] [`6f9f87fc8b`](https://github.com/ome/bioformats/commit/6f9f87fc8bf3e4eaf265307be00fe2f4d9f010cb) Revert to 9.0.0-SNAPSHOT

## Step 17 · fce8766794

Javadoc build, documentation and test commentary.

- [x] [`5dd053b22c`](https://github.com/ome/bioformats/commit/5dd053b22cc07b27e881a486abaf750090347d2c) Build javadocs as part of `mvn package`
- [x] [`9f88afe655`](https://github.com/ome/bioformats/commit/9f88afe655ee7238217688145d6c854d24e90bd1) Fix ImageJ javadoc link
- [x] [`4a118cafde`](https://github.com/ome/bioformats/commit/4a118cafdefcb43f714d525d052a37f039a356ea) Fix a few more javadoc errors
- [x] [`7d2ad4e1c4`](https://github.com/ome/bioformats/commit/7d2ad4e1c4b731283ccf95616005f1dae723ae9d) Replace `>`
- [x] [`fce8766794`](https://github.com/ome/bioformats/commit/fce8766794b7a398eaddbd85ef10eed60ca4fa26) Merge pull request #4516 from melissalinkert/javadocs

## Step 18 · 585d9ecdc1

Maven RC5 version.

- [x] [`585d9ecdc1`](https://github.com/ome/bioformats/commit/585d9ecdc1dce892979c2184b80b249d1c313a88) Bump version to 9.0.0-rc5

## Step 19 · d3c4cca578

Maven snapshot version.

- [x] [`d3c4cca578`](https://github.com/ome/bioformats/commit/d3c4cca5789c35e303737e2f740885be0565cb66) Revert to 9.0.0-SNAPSHOT

## Step 20 · bf3e054070

Ported scaled physical sizes and `scaled_physical_sizes_follow_format_tools` in `src/common/metadata.rs`. Missing values remain absent. Fake and HCS readers use the helpers.

- [x] [`225aaca983`](https://github.com/ome/bioformats/commit/225aaca983c7fe2a4d6c00bbc989a751401bfd49) Fix potential NPE when scaling a physical size
- [x] [`7fd7073754`](https://github.com/ome/bioformats/commit/7fd70737548d946c13aa46e21e1eb0e11a298777) Add a few tests for `FormatTools.getScaledPhysicalSize(...)`
- [x] [`bf3e054070`](https://github.com/ome/bioformats/commit/bf3e05407050e13788a646783211d53e0b3903a4) Merge pull request #4517 from melissalinkert/scaled-physical-size-npe

## Step 21 · 7bbbee0377

CDM and Guava dependency changes. Rust NetCDF code does not link CDM. No dedicated cross-version CDM fixture comparison.

- [x] [`2f06ac306e`](https://github.com/ome/bioformats/commit/2f06ac306ee14a478b680a0d52a08aa6b6e877ff) Update cdm-core to 5.11.0 and guava to 33.7.1-jre
- [x] [`7bbbee0377`](https://github.com/ome/bioformats/commit/7bbbee0377d861238396b4f9c0f533bfea693d3c) Merge pull request #4519 from melissalinkert/cdm-core-update

## Step 22 · 0d70501c7d

Applied the merged SlideBook7 behavior in `src/formats/flim2.rs`, including per-file encoding, typed YAML, crosshair lines, detection, used files and montage corrections. Exercised unit tests, both integration suites and a synthetic native Java comparison.

- [x] [`0e07d74b19`](https://github.com/ome/bioformats/commit/0e07d74b1910a4be334c15330bf3900cb9379ffc) Update to June 15 (base64)
- [x] [`f830c5db90`](https://github.com/ome/bioformats/commit/f830c5db907c1f7985ebb7285c06d898a30d1880) Update to September 8 (cross hair annotations)
- [x] [`73bb1de980`](https://github.com/ome/bioformats/commit/73bb1de9805f8cdcd046b26df880a1fec58a60e0) Logging cleanup; replace use of `printStackTrace()`
- [x] [`057268691f`](https://github.com/ome/bioformats/commit/057268691f05e49d78695d90b083516d526e1022) Replace remaining tabs with spaces
- [x] [`d1ea329bf3`](https://github.com/ome/bioformats/commit/d1ea329bf3d16b79d466e27fba14958c92d79743) Simplify exception handling where possible
- [x] [`b983a42bdb`](https://github.com/ome/bioformats/commit/b983a42bdb22637e6230e9b101ad42eeb26a9c48) Update `testSaneUsedFiles` and `testIsThisType` for `SlideBook7Reader`
- [x] [`78e95b8e50`](https://github.com/ome/bioformats/commit/78e95b8e50cdeff90312f694fb4bf0039bfa91a6) Make logger final
- [x] [`bf025db761`](https://github.com/ome/bioformats/commit/bf025db761fd97f5dabf84d965ae66b8fc69a928) Simplify some type conversion methods
- [x] [`8603608daa`](https://github.com/ome/bioformats/commit/8603608daad255e128a65466157c04da067d7321) Reduce duplicate yaml node parsing logic
- [x] [`6a0275f384`](https://github.com/ome/bioformats/commit/6a0275f384a54b981590e75f4864d2f93f14da93) Rework encoding so that there is not a `static` field in the reader
- [x] [`b2a040162c`](https://github.com/ome/bioformats/commit/b2a040162cd74085f840b57f30f52901f08e7f6b) Move file existence check to `ClassDecoder` instead of a static method in the reader
- [x] [`15463fce13`](https://github.com/ome/bioformats/commit/15463fce1309077508c3cc18e7bbb3c41a880f85) Make `DataLoader` closeable and rework `isThisType` to be consistent with othe readers
- [x] [`657d6ec4a0`](https://github.com/ome/bioformats/commit/657d6ec4a0516639a1c63338559fcd71388bc02e) Apply changes for montage error fix
- [x] [`5c92dc6429`](https://github.com/ome/bioformats/commit/5c92dc6429304cda01264d2d7097b11301358e14) Apply simplified patch from November 19 reader
- [x] [`0d70501c7d`](https://github.com/ome/bioformats/commit/0d70501c7db5456d370109c3dfb45cadd6a49898) Merge pull request #4522 from melissalinkert/sldy-develop

## Step 23 · 3fc549cb7c

Java Guava version change only.

- [x] [`48e3dac70b`](https://github.com/ome/bioformats/commit/48e3dac70b8902aabf112f642e0e8cff30cc4ca6) Bump com.google.guava:guava in /components/formats-gpl
- [x] [`3fc549cb7c`](https://github.com/ome/bioformats/commit/3fc549cb7c1adfb1d5a2625d4ed0017c1355a87d) Merge pull request #4521 from ome/dependabot/maven/components/formats-gpl/com.google.guava-guava-33.7.2-jre

## Step 24 · a01bbbd7e3

Combined with 25 in `src/formats/misc4.rs`. The initial complex sample widths counted both components together and were corrected upstream.

- [x] [`2a6a1f5db0`](https://github.com/ome/bioformats/commit/2a6a1f5db046841e84c7a18832013cd18af3fc1c) OBF: Support complex data stacks
- [x] [`a01bbbd7e3`](https://github.com/ome/bioformats/commit/a01bbbd7e3d3183bcb2353566bd17ac3c542b328) Merge pull request #4362 from ngladitz/obf-complex

## Step 25 · 769cdb9949

Applied the corrected 32/64 bits per component, interleaving, channel count and stride. Tested both precisions and crops in `obf_complex_planes_use_two_components_per_sample` and compared a real-valued OBF with Java.

- [x] [`5a8adab3ef`](https://github.com/ome/bioformats/commit/5a8adab3ef80d6586fad7884fc2f0dc9f35689fd) Fix RGB and valid bits per pixel for complex data
- [x] [`484273ddfa`](https://github.com/ome/bioformats/commit/484273ddfa09842cab7927e086053bd80100f4a4) Fix remaining pixel type inconsistencies
- [x] [`769cdb9949`](https://github.com/ome/bioformats/commit/769cdb9949c17701a11b54ee0a40eb83659761c7) Merge pull request #4533 from melissalinkert/obf-complex-followup

## Step 26 · 6437d6e1f9

Upstream contributor instructions only.

- [x] [`ff3e2b366d`](https://github.com/ome/bioformats/commit/ff3e2b366d113fd283fcbf9bb2452979a5e64bb5) Update `CONTRIBUTING.md` to reference current documentation
- [x] [`9e1d5e4c20`](https://github.com/ome/bioformats/commit/9e1d5e4c206b7215ab650a21d31150edd4ab3298) Add `AGENTS.md`
- [x] [`6437d6e1f9`](https://github.com/ome/bioformats/commit/6437d6e1f967bee9863100269eff33f202ed0c84) Merge pull request #4530 from melissalinkert/update-contributing-docs

## Step 27 · bd527b2254

Applied the merged compressed tile changes across the reader trait, wrappers, TIFF, NDPI, SVS, Fake, DICOM and CellSens. See `compressed_tiles_match_java_9` and the coverage limits in the update record.

- [x] [`3c382d4d22`](https://github.com/ome/bioformats/commit/3c382d4d22ec430e249d21398a76c41b753dd471) Initial precompressed implementation for `OMETiffReader`
- [x] [`fe411e0455`](https://github.com/ome/bioformats/commit/fe411e0455819bd44ca7631744e7dfda71c5346c) Initial precompressed tile implementation for `FakeReader`
- [x] [`49d519f472`](https://github.com/ome/bioformats/commit/49d519f4724949fef8f754c3a6051af37d94675f) Merge branch 'develop' of github.com:openmicroscopy/bioformats into more-precompressed
- [x] [`9dfef8e433`](https://github.com/ome/bioformats/commit/9dfef8e433f8e11cb963861e001e023fc3d1d9a0) Update `ICompressedTileReader` API to report a bounding box for each tile
- [x] [`1c8cad127f`](https://github.com/ome/bioformats/commit/1c8cad127fab447a6f78476b0c610727e4b94411) Implement precompressed tile support for `CellSensReader`
- [x] [`8ce1a0b3fd`](https://github.com/ome/bioformats/commit/8ce1a0b3fdda1af25e73ac8eb15ddc2921c4f0a3) Add test of precompressed tile reading to automated tests
- [x] [`a75019e5a2`](https://github.com/ome/bioformats/commit/a75019e5a2700bf3f9358e0b814cc8e9229fd6b8) Update incomplete `FakeReader` compressed tiles implementation
- [x] [`3896854254`](https://github.com/ome/bioformats/commit/389685425439cfee5e5faa9f6c9bc3efa45548cf) Remove unnecessary import
- [x] [`7ef6a06b3a`](https://github.com/ome/bioformats/commit/7ef6a06b3ae72a66a0cc40e08ae45401548796ac) Fix a few issues with compressed tile reading exposed by new test
- [x] [`2621ba7c9d`](https://github.com/ome/bioformats/commit/2621ba7c9d723c5a7c05922d705342776d452107) NDPI: fix tile row/column counts for subresolutions
- [x] [`371f3ba38a`](https://github.com/ome/bioformats/commit/371f3ba38a3c5a8118eeed184a79c225d677b956) Make sure `OnDemandLongArray` streams are up-to-date when reading compressed tiles
- [x] [`820d550f76`](https://github.com/ome/bioformats/commit/820d550f76f9997501736c274de02ca34db46225) Limit precompressed OME-TIFF tiles to non-planar
- [x] [`18cd2e95c6`](https://github.com/ome/bioformats/commit/18cd2e95c6ab39f9e1f7b660b2a483a06d6efa4e) Report series/resolution/plane in failed compressed tile tests
- [x] [`036143fd31`](https://github.com/ome/bioformats/commit/036143fd318d7f502ad907be6344ecf5bd5e6e0b) Relax some of the compressed tile assumptions
- [x] [`219f318017`](https://github.com/ome/bioformats/commit/219f31801793c75818d30a4d2aa8d241a805defe) Fix tile row/column count calculation when `originalX` or `originalY` are 0
- [x] [`1123eabfb5`](https://github.com/ome/bioformats/commit/1123eabfb526b63b2aaf7b5748407633dabf452e) Fix incorrect series index logging
- [x] [`b1343b744f`](https://github.com/ome/bioformats/commit/b1343b744f99f2e4badf064730c61bfe5c59561b) DICOM: log and return null on missing tiles
- [x] [`eacdcdb64a`](https://github.com/ome/bioformats/commit/eacdcdb64ac923c07352089bc36e50fa75c71461) Warn if a codec/codec options is not found, indicating undefined data
- [x] [`b7a74d8545`](https://github.com/ome/bioformats/commit/b7a74d8545e3a4c434495f512ddd20b93feef303) Limit `OnDemandLongArray` handling to strip/tile offsets and counts
- [x] [`631291c425`](https://github.com/ome/bioformats/commit/631291c425d0f1b2171a4b8bd78abdeb01f9f74c) Improve performance of tile offset/byte count lookup when copying compressed tiles
- [x] [`b895fbec3c`](https://github.com/ome/bioformats/commit/b895fbec3c52bdf7db8066ea9a5dcf34580508ad) Don't try to use precompressed if retrieving the tile codec throws `UnsupportedOperationException`
- [x] [`bd527b2254`](https://github.com/ome/bioformats/commit/bd527b22549ebaea2ec6e734740cf8e6f31060c5) Merge pull request #4504 from melissalinkert/more-precompressed

## Step 28 · 7e6747ad06

Reviewed warning cleanup with `c7fe0c45ab` and its revert `c52fe9018f` together. Unit aliases, enum delegation, boxing, varargs and JNI cleanup preserve the relevant values. Existing metadata unit tests passed.

- [x] [`bec614ca20`](https://github.com/ome/bioformats/commit/bec614ca20efa8294e3d9e4cf00f5b5bcb384269) Add missing `@Deprecated` annotations
- [x] [`e41572874b`](https://github.com/ome/bioformats/commit/e41572874b2673bde281045f4a159475990bce77) Fix incorrect use of `@link`
- [x] [`815bbd469a`](https://github.com/ome/bioformats/commit/815bbd469a6df21188011a1cb561b91338079f48) Fix `Double` and `Integer` construction
- [x] [`d3e5d2464e`](https://github.com/ome/bioformats/commit/d3e5d2464e5317521035b32d914e4aa5e4b9c85b) Use non-deprecated `UNITS` values
- [x] [`c7fe0c45ab`](https://github.com/ome/bioformats/commit/c7fe0c45ab66f9ca37bb30951f16768b0fda1765) Don't use deprecated `StreamTokenizer` constructor
- [x] [`1694686e2e`](https://github.com/ome/bioformats/commit/1694686e2ecf15e39eea96189255e907ab641508) Don't use deprecated `NativeLibraryUtil.loadNativeLibrary(...)` signature
- [x] [`9dccea66eb`](https://github.com/ome/bioformats/commit/9dccea66eb9223daedff17f095bea3e1988b5c8c) Fix varargs warnings
- [x] [`31ed3f6318`](https://github.com/ome/bioformats/commit/31ed3f6318dd6688d392da6f13ba5b5293fa1135) Use `MetadataTools` methods for constructing OME model enums
- [x] [`c52fe9018f`](https://github.com/ome/bioformats/commit/c52fe9018f2630b93c77be3c78863860db09199a) Revert "Don't use deprecated `StreamTokenizer` constructor"
- [x] [`7e6747ad06`](https://github.com/ome/bioformats/commit/7e6747ad06edcec2d4aaf4cdbb28f4b0b27564f2) Merge pull request #4527 from melissalinkert/build-warnings

## Step 29 · 8683f316a3

Release version. Used the corresponding 9.0.0 jar for validation.

- [x] [`8683f316a3`](https://github.com/ome/bioformats/commit/8683f316a394f145f567bf7078de9f5c6309c894) Bump release version to 9.0.0

## Step 30 · 06a96f3988

Maven 9.1.0-SNAPSHOT version only. The release and tip differ only in eight POM files.

- [x] [`06a96f3988`](https://github.com/ome/bioformats/commit/06a96f3988b0c99b3846853006e34b5617c2b92b) Bump version to 9.1.0-SNAPSHOT
