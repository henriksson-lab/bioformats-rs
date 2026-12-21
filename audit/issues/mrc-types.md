# MRCReader reports complex components as scalar values and accepts unknown modes as int8

Bio-Formats 9.0.0. Unpack the attached `reader-repros.zip` and run the following in the extracted directory.

```sh
javac -cp /path/to/bioformats_package.jar VerifyReaders.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar VerifyReaders
```

The final three probes open minimal MRC files and print the value of `FormatTools.getPixelTypeString(r.getPixelType())`.

| Mode | Reported | Expected interpretation |
|---|---|---|
| 3 | uint32 | Pair of signed 16-bit integers |
| 4 | double | Pair of 32-bit floats |
| 99 | int8 | Unsupported mode error |

The [MRC2014 specification](https://www.ccpem.ac.uk/mrc-format/mrc2014/) defines the two components of a complex sample. A scalar of the same total byte width changes their numerical interpretation. Could the reader expose both components, or report unsupported data when it cannot represent the layout? The [mode switch](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/MRCReader.java#L212-L245) also appears to leave the default pixel type in place for an unrecognized mode.
