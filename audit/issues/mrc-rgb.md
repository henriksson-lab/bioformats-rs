# MRCReader returns different RGB pixels for a full plane and individual rows

In Bio-Formats 9.0.0, the attached 1 × 2 mode 16 MRC contains two interleaved RGB pixels. Reading the rows individually gives the expected vertical reversal. Reading both together swaps two channels of one pixel instead.

Unpack `reader-repros.zip`, then run the following in the extracted directory.

```sh
javac -cp /path/to/bioformats_package.jar VerifyReaders.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar VerifyReaders
```

- `openBytes(0, 0, 0, 1, 1)` returns [4, 5, 6].
- `openBytes(0, 0, 1, 1, 1)` returns [1, 2, 3].
- `openBytes(0)` returns [2, 1, 3, 4, 5, 6]. Expected [4, 5, 6, 1, 2, 3].

The [row reversal in MRCReader.openBytes](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/MRCReader.java#L117-L138) appears to size the temporary row using only width and bytes per sample. Including the RGB sample count should make both reads consistent.
