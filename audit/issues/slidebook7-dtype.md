# SlideBook7Reader can allocate too few bytes for a uint32 NPY plane

Unpack the attached `slidebook7-repros.zip` and run the following in the extracted directory with the Bio-Formats 9.0.0 release jar.

```sh
javac -cp /path/to/bioformats_package.jar Slide.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar Slide
```

The synthetic `wide.sldy` contains 2 × 2 planes in little-endian uint32 NPY arrays. The first plane holds 65537 through 65540. On Bio-Formats 9.0.0 the reader reports uint16 and `openBytes(0)` throws `IllegalArgumentException: newLimit > capacity: (16 > 8)` in `DataLoader.ReadPlane` at line 2867. Expected UINT32 and 16 bytes.

* [The NPY parser](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L1015-L1022) records four bytes per sample for u4.
* [GetBytesPerPixel](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L1886-L1889) always returns two and [initFile](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L3399-L3415) sets little-endian metadata unconditionally.
* [openBytes](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L3039-L3048) therefore allocates eight bytes. [ReadPlane](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L2855-L2867) requests sixteen bytes into that buffer.

Could the reader derive type, signedness and byte order from the array descriptor before allocating planes? An additional regression case with `>u2` would exercise byte order independently. If a descriptor is unsupported, an explicit error at initialization would also avoid misinterpreting the image.
