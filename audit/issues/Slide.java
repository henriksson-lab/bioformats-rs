import java.nio.file.Paths;
import java.util.Arrays;
import loci.formats.in.SlideBook7Reader;
import loci.formats.FormatTools;
public class Slide {
    public static void main(String[] args) throws Exception {
        for (String file : new String[]{"wide.sldy", "sparse.sldy"}) {
            try (SlideBook7Reader r = new SlideBook7Reader()) {
                r.setId(Paths.get(file).toAbsolutePath().toString());
                System.out.println(file + " channels " + r.getSizeC() + " type " + FormatTools.getPixelTypeString(r.getPixelType()));
                int channel = file.startsWith("sparse") ? 10 : 0;
                System.out.println(file + " pixels " + Arrays.toString(r.openBytes(r.getIndex(0,channel,0))));
            } catch (Exception e) { e.printStackTrace(); }
        }
    }
}
