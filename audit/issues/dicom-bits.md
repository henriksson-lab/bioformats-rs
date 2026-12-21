# DicomReader returns a packed byte as the first pixel of a one-bit image

In Bio-Formats 9.0.0, a native Explicit VR Little Endian 5 × 1 MONOCHROME2 image with BitsAllocated = BitsStored = 1 reports the correct dimensions and bit depth, but `openBytes(0)` returns [21, 0, 0, 0, 0].

The attached `dicom-bits.zip` contains a minimal synthetic DICOM file and a Java program. Extract it and run the following in the extracted directory.

```sh
javac -cp /path/to/bioformats_package.jar Bits.java
java -Xmx192m -cp .:/path/to/bioformats_package.jar Bits
```

The OB Pixel Data value contains 0x15 and a padding byte. The five stored bits give the sample values [1, 0, 1, 0, 1]. Returning 21 as the first sample exceeds the range of a one-bit pixel.

Could the native reader unpack these samples before copying or cropping? For multi-frame inputs the starting bit offset can fall inside a byte because [DICOM PS3.5 §8.1.1](https://dicom.nema.org/medical/dicom/current/output/chtml/part05/chapter_8.html) applies padding to the whole value. A second regression case with three consecutive five-bit frames would check that boundary.
