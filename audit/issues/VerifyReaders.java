import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.Arrays;
import loci.formats.FormatTools;
import loci.formats.IFormatReader;
import loci.formats.in.JPEG2000Reader;
import loci.formats.in.MRCReader;
import loci.formats.in.MicroCTReader;
import loci.formats.in.ZeissXRMReader;

/** Run from the extracted fixture directory with bioformats_package.jar on the classpath. */
public class VerifyReaders {
    static void rows(IFormatReader reader, String name) throws Exception {
        try (IFormatReader r = reader) {
            r.setId(Paths.get(name).toAbsolutePath().toString());
            System.out.println(name + " full " + Arrays.toString(r.openBytes(0)));
            for (int y = 0; y < r.getSizeY(); y++) {
                System.out.println(name + " row " + y + " " +
                    Arrays.toString(r.openBytes(0, 0, y, r.getSizeX(), 1)));
            }
        }
    }

    static void compare(String name, int stride) throws Exception {
        try (JPEG2000Reader r = new JPEG2000Reader()) {
            r.setFlattenedResolutions(false);
            r.setId(Paths.get(name + ".j2k").toAbsolutePath().toString());
            r.setResolution(1);
            byte[] actual = r.openBytes(0);
            byte[] reference = Files.readAllBytes(Paths.get(name + ".level1.raw"));
            int width = r.getSizeX();
            int differences = 0;
            for (int i = 0; i < actual.length; i++) {
                if (actual[i] != reference[i / width * stride + i % width]) differences++;
            }
            System.out.println(name + " " + width + "x" + r.getSizeY() +
                " mismatches " + differences + " equals flat prefix " +
                Arrays.equals(actual, Arrays.copyOf(reference, actual.length)));
        }
    }

    public static void main(String[] args) throws Exception {
        System.out.println("Bio-Formats " + FormatTools.VERSION);
        rows(new MRCReader(), "mode16.mrc");
        rows(new MicroCTReader(), "vff/scan.vff");
        rows(new ZeissXRMReader(), "xrm/scan.txrm");
        compare("odd", 66);
        compare("even", 64);
        for (int mode : new int[]{3, 4, 99}) {
            try (MRCReader r = new MRCReader()) {
                r.setId(Paths.get("mode" + mode + ".mrc").toAbsolutePath().toString());
                System.out.println("mode " + mode + " " + FormatTools.getPixelTypeString(r.getPixelType()));
            }
        }
    }
}
