# MicroCTReader returns different pixels for a region and the same rows of a full plane

Bio-Formats 9.0.0, synthetic 2 × 3 uint8 image in `vff/scan.vff`. Unpack the attached `reader-repros.zip` and run the following in the extracted directory.

```sh
javac -cp /path/to/bioformats_package.jar VerifyReaders.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar VerifyReaders
```

The stored bytes are [1, 2, 3, 4, 5, 6]. The full-plane call `openBytes(0)` returns [5, 6, 3, 4, 1, 2].

Calling `openBytes(0, 0, y, 2, 1)` for y = 0, 1, 2 should therefore return [5, 6], [3, 4], [1, 2]. The actual rows are [1, 2], [3, 4], [5, 6].

The reader passes the display y coordinate to readPlane and then reverses only the requested rows. Convert y to the stored coordinate before reading. For this bottom-up layout the first stored row for a rectangle should be `sizeY - y - h`. See [MicroCTReader.openBytes](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/MicroCTReader.java).
