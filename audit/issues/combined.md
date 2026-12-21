# Reproducible pixel and metadata inconsistencies in Bio-Formats 9.0.0 readers

I found several cases in the Bio-Formats 9.0.0 release jar (build 8683f316) where a regional read disagrees with a full plane, or the reported sample layout disagrees with the stored data. The attached `bioformats-9-repros.zip` contains small synthetic fixtures and Java programs. No vendor files or third-party binaries are required beyond the Bio-Formats jar and a JDK.

### Reproduce

Extract the ZIP and run these commands from its root. Each program prints observed values. The SlideBook probe catches the exceptions to exercise both cases.

```sh
JAR=/path/to/bioformats_package.jar
javac -cp "$JAR" -d . VerifyReaders.java Slide.java Bits.java VerifyCellSens.java
for probe in VerifyReaders Slide Bits loci.formats.in.VerifyCellSens
do
  java -Xmx192m -cp ".:$JAR" "$probe"
done
```

### Region and resolution reads

| Reader | Actual result | Expected result |
|---|---|---|
| MRCReader, mode 16 | A 1 × 2 RGB plane returns [2,1,3,4,5,6]. | The two individual rows concatenate to [4,5,6,1,2,3]. |
| MicroCTReader, VFF | Individual rows return [1,2], [3,4], [5,6]. | The full plane has rows [5,6], [3,4], [1,2]. |
| ZeissXRMReader | Every individual row returns [1,2]. | The full plane has rows [5,6], [3,4], [1,2]. |
| CellSensReader | With a positive tile origin, copying starts at output offset zero. The top-left 2 × 2 crop disagrees with the same area of the full plane. | Preserve the uncovered margin when placing intersecting tile pixels. |
| JPEG2000Reader | At resolution 1, the 131 × 97 image gives the first 3,120 contiguous bytes of a 66 × 49 decoded image, reported as 65 × 48. | Read rows with stride 66. A row-wise comparison differs in 3,029 pixels. The even-width control matches exactly. |

The CellSens example uses reflection to initialize a one-tile pyramid and overrides only the compressed payload. The JPEG 2000 reference levels are raw 8-bit grayscale bytes decoded by OpenJPEG 2.5.2 with `opj_decompress -r 1`.

### Sample interpretation and indexing

| Reader | Actual result | Expected result |
|---|---|---|
| SlideBook7Reader, uint32 | Reports uint16, then throws `newLimit > capacity: (16 > 8)`. | A 2 × 2 uint32 plane requires 16 bytes. |
| SlideBook7Reader, sparse channels | Only Ch10 is present in an 11-channel group. SizeC becomes 2 and channel 10 is inaccessible. | Parse the full channel number and retain channel 10. |
| DicomReader | A five-pixel one-bit image containing 0x15 returns [21,0,0,0,0]. | Unpack the stored bits as [1,0,1,0,1]. |
| MRCReader, modes 3, 4 and 99 | Reports uint32, double and int8 respectively. | Modes 3 and 4 contain complex pairs of signed 16-bit integers and 32-bit floats. An unrecognized mode should produce an explicit error. |

Would individual issues for these readers be useful? The region cases can be tested by comparing each requested rectangle with the corresponding rows of a full read.
