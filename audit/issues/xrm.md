# ZeissXRMReader returns different pixels for a region and the same rows of a full plane

Bio-Formats 9.0.0, synthetic 2 × 3 uint8 image in `xrm/scan.txrm`. Unpack the attached `reader-repros.zip` and run the following in the extracted directory.

```sh
javac -cp /path/to/bioformats_package.jar VerifyReaders.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar VerifyReaders
```

The stored bytes are [1, 2, 3, 4, 5, 6]. The full-plane call `openBytes(0)` returns [5, 6, 3, 4, 1, 2].

Calling `openBytes(0, 0, y, 2, 1)` for y = 0, 1, 2 should therefore return [5, 6], [3, 4], [1, 2]. The actual rows are [1, 2], [1, 2], [1, 2].

The loop skips horizontally and reads from the start of the image stream for each call. Seek to the first requested stored row before the loop. For this bottom-up layout the first stored row for a rectangle should be `sizeY - y - h`. See [ZeissXRMReader.openBytes](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/ZeissXRMReader.java).
