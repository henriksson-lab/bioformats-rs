# CellSensReader can shift ETS pixels between full-plane and regional reads

In Bio-Formats 9.0.0, [getTileBoundingBox](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/CellSensReader.java#L474-L484) accounts for the pyramid tile origin. [openBytes](https://github.com/ome/bioformats/blob/v9.0.0/components/formats-gpl/src/loci/formats/in/CellSensReader.java#L698-L753) intersects those bounds with the requested region, then copies the first intersection to output offset zero. This removes any uncovered margin at the top or left.

I reproduced this with the 9.0.0 release JAR (build 8683f316). The attached `VerifyCellSens.java` supplies one 4 × 4 grayscale tile containing bytes 0 through 15 in row order, a full-resolution tile origin of (1, 1), a 3 × 3 image and zero background. It initializes the pyramid via reflection and overrides only the tile payload. The original reader computes the bounds, decodes the tile and assembles each region.

```sh
javac -cp /path/to/bioformats_package.jar -d . VerifyCellSens.java
java -cp .:/path/to/bioformats_package.jar loci.formats.in.VerifyCellSens
```

| Read | Observed pixels in row order | Expected pixels |
| --- | --- | --- |
| `openBytes(0)` | 0 1 0 / 4 5 0 / 0 0 0 | 0 0 0 / 0 0 1 / 0 4 5 |
| `openBytes(0, 0, 0, 2, 2)` | 0 0 / 0 0 | 0 0 / 0 0 |
| `openBytes(0, 1, 0, 2, 2)` | 0 1 / 0 0 | 0 0 / 0 1 |

The first 2 × 2 crop should agree with cropping the full plane. Could the destination offset be calculated as `(intersection.y - image.y) * outputRowLen + (intersection.x - image.x) * pixel`? This would preserve the background outside the tile bounds and make all three reads consistent.
