# SlideBook7Reader drops channels above 9 when recovering incomplete image groups

In Bio-Formats 9.0.0, [GetChannelIndexOfPath](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L889-L899) takes a single character after `_Ch`. For `ImageData_Ch10_TP0000000.npy` the expression returns 1. [CountImageDataFiles](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-bsd/src/loci/formats/in/SlideBook7Reader.java#L1260-L1308) uses this index to reset the channel count when the number of files differs from the declared dimensions.

Unpack the attached `slidebook7-repros.zip` and run the following in the extracted directory with the Bio-Formats 9.0.0 release jar.

```sh
javac -cp /path/to/bioformats_package.jar Slide.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar Slide
```

The synthetic `sparse.sldy` declares 11 channels and two timepoints. Its two arrays are for channel 10. The reader reports SizeC = 2 and `getIndex(0, 10, 0)` throws `IllegalArgumentException: Invalid C index: 10/2`. Expected SizeC = 11 with the recorded channel accessible, even when some channels are missing.

Could the fallback parse the complete decimal number between `_Ch` and `_TP`? The normal complete-file-count path skips this computation, so a sparse acquisition is important for reproducing it.
