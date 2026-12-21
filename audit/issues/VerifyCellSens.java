package loci.formats.in;

import java.lang.reflect.Field;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import loci.formats.CoreMetadata;
import loci.formats.FormatTools;

// Supply only a synthetic single-tile pyramid and the raw data.
// The reader performs the coordinate handling, decoding and row copies.
public class VerifyCellSens extends CellSensReader {
    private void set(String name, Object value) throws Exception {
        Field field = CellSensReader.class.getDeclaredField(name);
        field.setAccessible(true);
        field.set(this, value);
    }

    private void setOne(String name, Object value) throws Exception {
        set(name, new ArrayList<>(Collections.singletonList(value)));
    }

    VerifyCellSens() throws Exception {
        currentId = "synthetic.vsi";
        CoreMetadata image = new CoreMetadata();
        image.sizeX = image.sizeY = 3;
        image.sizeC = image.sizeZ = image.sizeT = image.imageCount = 1;
        image.dimensionOrder = "XYCZT";
        image.pixelType = FormatTools.UINT8;
        core = new ArrayList<>();
        core.add(image);
        core.add(new CoreMetadata()); // placeholder for the macro image

        Pyramid pyramid = new Pyramid();
        pyramid.tileOriginX = pyramid.tileOriginY = 1;
        pyramid.fillColor = 0;
        setOne("pyramids", pyramid);
        setOne("rows", 1);
        setOne("cols", 1);
        setOne("tileX", 4);
        setOne("tileY", 4);
        setOne("compressionType", 0);
        set("bgr", new boolean[1]);
    }

    @Override public byte[] openCompressedBytes(int no, int x, int y) {
        byte[] tile = new byte[16];
        for (byte i = 0; i < tile.length; i++) tile[i] = i;
        return tile;
    }

    public static void main(String[] args) throws Exception {
        VerifyCellSens reader = new VerifyCellSens();
        System.out.println(Arrays.toString(reader.openBytes(0)));
        System.out.println(Arrays.toString(reader.openBytes(0, 0, 0, 2, 2)));
        System.out.println(Arrays.toString(reader.openBytes(0, 1, 0, 2, 2)));
    }
}
