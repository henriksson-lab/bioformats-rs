//! Integration tests for the formerly-stubbed `flim2` readers:
//! Olympus OIR (`OirReader`) and Volocity Library Clipping
//! (`VolocityClippingReader`).

#![cfg(feature = "gpl")]

use std::path::{Path, PathBuf};

use bioformats::common::pixel_type::PixelType;
use bioformats::formats::flim2::{MicroCtReader, OirReader, VolocityClippingReader};
use bioformats::FormatReader;

// ---------------------------------------------------------------------------
// Olympus OIR
// ---------------------------------------------------------------------------

const OIR_SAMPLE: &str = "testdata/oir/atg8_fig3a_mip.oir";

#[test]
fn oir_detects_extension() {
    let r = OirReader::new();
    assert!(r.is_this_type_by_name(Path::new("foo.oir")));
    assert!(r.is_this_type_by_name(Path::new("FOO.OIR")));
    assert!(!r.is_this_type_by_name(Path::new("foo.tif")));
}

#[test]
fn oir_detects_native_magic_only() {
    let r = OirReader::new();
    // Native OLYMPUSRAWFORMAT magic is claimed by bytes...
    assert!(r.is_this_type_by_bytes(b"OLYMPUSRAWFORMAT...."));
    // ...but a bare TIFF header is NOT (handled via extension fallback so we
    // do not hijack generic TIFF detection in the registry).
    assert!(!r.is_this_type_by_bytes(&[0x49, 0x49, 42, 0]));
    assert!(!r.is_this_type_by_bytes(&[0x4d, 0x4d, 0, 42]));
}

#[test]
fn oir_opens_sample_with_correct_dimensions_and_reads_plane0() {
    let path = Path::new(OIR_SAMPLE);
    if !path.exists() {
        eprintln!("skipping: {OIR_SAMPLE} not present");
        return;
    }

    let mut reader = OirReader::new();
    reader.set_id(path).expect("OIR sample should open");

    assert_eq!(reader.series_count(), 1);
    reader.set_series(0).unwrap();

    let meta = reader.metadata().clone();
    // The provided "OIR" is actually a big-endian ImageJ TIFF MIP export
    // (1024x1024, 3 channels, 16-bit). Verified directly from the TIFF/ImageJ
    // structure since the Java OIRReader crashes on this (non-OLYMPUSRAWFORMAT)
    // file.
    assert_eq!(meta.size_x, 1024, "size_x");
    assert_eq!(meta.size_y, 1024, "size_y");
    assert_eq!(meta.size_c, 3, "size_c (ImageJ channels=3)");
    assert_eq!(meta.image_count, 3, "image_count");
    assert_eq!(meta.pixel_type, PixelType::Uint16, "pixel_type");
    assert!(!meta.is_little_endian, "big-endian TIFF");

    // Plane 0 should read the full 16-bit grayscale plane.
    let plane = reader.open_bytes(0).expect("plane 0 should read");
    assert_eq!(plane.len(), 1024 * 1024 * 2, "plane byte count");
    assert!(plane.iter().any(|&b| b != 0), "plane should contain data");

    // All declared planes should be readable.
    for p in 0..meta.image_count {
        let bytes = reader
            .open_bytes(p)
            .unwrap_or_else(|e| panic!("plane {p}: {e:?}"));
        assert_eq!(bytes.len(), 1024 * 1024 * 2);
    }

    // A small region read should succeed and have the expected size.
    let region = reader.open_bytes_region(0, 10, 10, 32, 16).unwrap();
    assert_eq!(region.len(), 32 * 16 * 2);
}

#[test]
fn oir_rejects_non_oir_non_tiff() {
    let dir = std::env::temp_dir();
    let path = dir.join("bioformats_rs_stub_flim2_bad.oir");
    std::fs::write(&path, b"this is not an oir or tiff file at all").unwrap();
    let mut reader = OirReader::new();
    let err = reader.set_id(&path);
    assert!(err.is_err(), "non-OIR/non-TIFF should be rejected");
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Volocity Library Clipping
// ---------------------------------------------------------------------------

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("bioformats_rs_stub_flim2_{name}"))
}

/// Build a minimal little-endian, uncompressed Volocity clipping fixture
/// matching the layout parsed by `VolocityClippingReader::set_id`.
fn write_volocity_fixture(path: &Path, w: u32, h: u32, z: u32, pixels: &[u8]) {
    // Keep the file large enough that the LZO auto-detection branch is skipped
    // (Java only probes when sizeX*sizeY*100 >= fileLength).
    let plane_pixels = (w * h) as usize;
    let min_len = plane_pixels * 100 + 16;
    let pixel_offset = 25 + 65; // fp after dims (25) + 65
    let mut data = vec![0u8; min_len.max(pixel_offset + pixels.len() + 8)];

    data[0] = b'I'; // little-endian
    data[5..9].copy_from_slice(b"FFCA");
    data[9..13].copy_from_slice(&0x208u32.to_le_bytes()); // geometry marker
    data[13..17].copy_from_slice(&w.to_le_bytes());
    data[17..21].copy_from_slice(&h.to_le_bytes());
    data[21..25].copy_from_slice(&z.to_le_bytes());
    data[pixel_offset..pixel_offset + pixels.len()].copy_from_slice(pixels);

    std::fs::write(path, &data).unwrap();
}

#[test]
fn volocity_clipping_detection() {
    let r = VolocityClippingReader::new();
    assert!(r.is_this_type_by_name(Path::new("clip.acff")));
    assert!(!r.is_this_type_by_name(Path::new("clip.tif")));
    // Java isThisType(stream) always returns false.
    assert!(!r.is_this_type_by_bytes(b"FFCA....................."));
}

#[test]
fn volocity_clipping_reads_raw_synthetic_fixture() {
    let path = temp_path("raw.acff");
    let pixels: Vec<u8> = (0..12).collect(); // 4x3, uint8
    write_volocity_fixture(&path, 4, 3, 1, &pixels);

    let mut reader = VolocityClippingReader::new();
    reader.set_id(&path).expect("fixture should open");

    let meta = reader.metadata().clone();
    assert_eq!(meta.size_x, 4);
    assert_eq!(meta.size_y, 3);
    assert_eq!(meta.size_z, 1);
    assert_eq!(meta.size_c, 1);
    assert_eq!(meta.size_t, 1);
    assert_eq!(meta.image_count, 1);
    assert_eq!(meta.pixel_type, PixelType::Uint8);
    assert!(meta.is_little_endian);

    let plane = reader.open_bytes(0).unwrap();
    assert_eq!(plane, pixels);

    // Region: row 0, columns 1..3 -> [1, 2].
    let region = reader.open_bytes_region(0, 1, 0, 2, 1).unwrap();
    assert_eq!(region, vec![1u8, 2u8]);

    let _ = std::fs::remove_file(&path);
}

/// Java: `FormatTools.pixelTypeFromBytes(bytes, false, false)` on the LZO
/// plane size, so 4 bytes per pixel is UINT32 (not FLOAT).
#[test]
fn volocity_clipping_lzo_four_byte_pixels_are_uint32() {
    let path = temp_path("lzo32.acff");
    let pixels: Vec<u8> = (1..=8).collect(); // 2x1, 4 bytes per pixel
    let mut data = vec![b'I', 0, 0, 0, 0];
    data.extend_from_slice(b"FFCA");
    for v in [0x208u32, 2, 1, 1] {
        data.extend_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&[0u8; 65]);
    // LZO1X: literal run of 8 bytes, then end-of-stream marker.
    data.push(17 + pixels.len() as u8);
    data.extend_from_slice(&pixels);
    data.extend_from_slice(&[0x11, 0, 0]);
    std::fs::write(&path, &data).unwrap();

    let mut reader = VolocityClippingReader::new();
    reader.set_id(&path).expect("fixture should open");
    assert_eq!(reader.metadata().pixel_type, PixelType::Uint32);
    assert_eq!(reader.open_bytes(0).unwrap(), pixels);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn volocity_clipping_rejects_bad_magic() {
    let path = temp_path("badmagic.acff");
    let mut data = vec![0u8; 2000];
    data[0] = b'I';
    data[5..9].copy_from_slice(b"XXXX");
    std::fs::write(&path, &data).unwrap();

    let mut reader = VolocityClippingReader::new();
    let err = reader.set_id(&path);
    assert!(err.is_err(), "invalid magic should be rejected");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn microct_wrapper_detects_java_vff_magic_not_ctf() {
    let r = MicroCtReader::new();
    assert!(r.is_this_type_by_name(Path::new("slice0001.vff")));
    assert!(r.is_this_type_by_name(Path::new("slice0001.VFF")));
    assert!(!r.is_this_type_by_name(Path::new("slice0001.ctf")));
    assert!(r.is_this_type_by_bytes(b"ncaa\nrank=2;\n"));
    assert!(!r.is_this_type_by_bytes(&[0x49, 0x49, 42, 0]));
}

#[test]
fn microct_wrapper_reads_vff_with_java_row_reversal() {
    let dir = std::env::temp_dir().join(format!(
        "bioformats_rs_stub_flim2_microct_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("slice0001.vff");
    let header = "ncaa\nrank=2;\nsize=2 2;\nbits=8;\n\u{0c}\n";
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(&[1, 2, 3, 4]);
    std::fs::write(&path, bytes).unwrap();

    let mut reader = MicroCtReader::new();
    reader.set_id(&path).unwrap();
    assert_eq!(reader.metadata().size_x, 2);
    assert_eq!(reader.metadata().size_y, 2);
    assert_eq!(reader.metadata().image_count, 1);
    assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4, 1, 2]);

    let _ = std::fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------------------
// Bitplane Imaris 3 (TIFF)
// ---------------------------------------------------------------------------

/// Little-endian TIFF IFD entry (type 3 SHORT or 4 LONG, count 1).
fn imaris_entry(out: &mut Vec<u8>, tag: u16, typ: u16, value: u32) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&typ.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    if typ == 3 {
        out.extend_from_slice(&(value as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
    } else {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Imaris 3 TIFF layout seen in Convallaria_*_IMS3.ims: IFD 0 is a
/// NewSubfileType=1 RGB thumbnail, then one tiled uint16 IFD per channel whose
/// single tile is padded beyond ImageWidth/ImageLength.
fn write_imaris3_tiff(path: &Path) {
    const W: u32 = 3;
    const H: u32 = 3;
    const TILE: u32 = 16;
    let mut buf = vec![0u8; 8];
    buf[0..4].copy_from_slice(&[0x49, 0x49, 42, 0]);
    // pixel data
    let thumb_off = buf.len() as u32;
    buf.extend_from_slice(&[7u8; 2 * 2 * 3]);
    let mut tile_offs = Vec::new();
    for ch in 0..2u16 {
        tile_offs.push(buf.len() as u32);
        for y in 0..TILE {
            for x in 0..TILE {
                let v: u16 = if x < W && y < H {
                    1000 * (ch + 1) + (y * W + x) as u16
                } else {
                    0xffff
                };
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let mut ifd_starts = Vec::new();
    let tile_bytes = TILE * TILE * 2;
    for ifd in 0..3 {
        if buf.len() % 2 == 1 {
            buf.push(0);
        }
        ifd_starts.push(buf.len() as u32);
        let mut entries = Vec::new();
        let n: u16;
        if ifd == 0 {
            n = 9;
            imaris_entry(&mut entries, 254, 4, 1);
            imaris_entry(&mut entries, 256, 4, 2);
            imaris_entry(&mut entries, 257, 4, 2);
            imaris_entry(&mut entries, 258, 3, 8);
            imaris_entry(&mut entries, 259, 3, 1);
            imaris_entry(&mut entries, 262, 3, 2);
            imaris_entry(&mut entries, 273, 4, thumb_off);
            imaris_entry(&mut entries, 277, 3, 3);
            imaris_entry(&mut entries, 279, 4, 12);
        } else {
            n = 10;
            imaris_entry(&mut entries, 256, 4, W);
            imaris_entry(&mut entries, 257, 4, H);
            imaris_entry(&mut entries, 258, 3, 16);
            imaris_entry(&mut entries, 259, 3, 1);
            imaris_entry(&mut entries, 262, 3, 1);
            imaris_entry(&mut entries, 277, 3, 1);
            imaris_entry(&mut entries, 322, 4, TILE);
            imaris_entry(&mut entries, 323, 4, TILE);
            imaris_entry(&mut entries, 324, 4, tile_offs[ifd - 1]);
            imaris_entry(&mut entries, 325, 4, tile_bytes);
        }
        buf.extend_from_slice(&n.to_le_bytes());
        buf.extend_from_slice(&entries);
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD, patched below
    }
    buf[4..8].copy_from_slice(&ifd_starts[0].to_le_bytes());
    for i in 0..2 {
        let start = ifd_starts[i] as usize;
        let n = u16::from_le_bytes([buf[start], buf[start + 1]]) as usize;
        let next = start + 2 + n * 12;
        buf[next..next + 4].copy_from_slice(&ifd_starts[i + 1].to_le_bytes());
    }
    std::fs::write(path, buf).unwrap();
}

/// ImarisTiffReader.initFile: thumbnail IFDs removed (MinimalTiffReader), one
/// series with sizeC = #IFDs, sizeZ = #tiles / sizeC; tiled IFDs use
/// TILE_OFFSETS (IFD.getStripOffsets) and the padded tile is cropped.
#[cfg(feature = "gpl")]
#[test]
fn imaris_tiff_tiled_channels_with_thumbnail_ifd_form_one_series() {
    use bioformats::formats::flim2::ImarisTiffReader;
    let path = temp_path("imaris3_tiled.ims");
    write_imaris3_tiff(&path);
    let mut reader = ImarisTiffReader::new();
    reader.set_id(&path).unwrap();
    assert_eq!(reader.series_count(), 1);
    let m = reader.metadata().clone();
    assert_eq!(
        (m.size_x, m.size_y, m.size_z, m.size_c, m.size_t),
        (3, 3, 1, 2, 1)
    );
    assert_eq!(m.pixel_type, PixelType::Uint16);
    assert!(!m.is_rgb);
    for ch in 0..2u16 {
        let plane = reader.open_bytes(ch as u32).unwrap();
        let expected: Vec<u8> = (0..9u16)
            .flat_map(|i| (1000 * (ch + 1) + i).to_le_bytes())
            .collect();
        assert_eq!(plane, expected, "channel {ch}");
    }
    let _ = std::fs::remove_file(&path);
}

/// Oracle (Bio-Formats 9.0.0): Convallaria_3C_1T_2x2grid_confocal_IMS3.ims is
/// 1 series, 1949x1949 uint16, Z=1 C=3 T=1, PhysicalSizeX 1.2060021984404887 µm.
#[cfg(feature = "gpl")]
#[test]
fn imaris3_convallaria_grid_matches_java_core_metadata() {
    let path = Path::new(
        "/big/henriksson/ome_images/Imaris-IMS/davemason/Convallaria_3C_1T_2x2grid_confocal_IMS3.ims",
    );
    if !path.exists() {
        eprintln!("skipping: {} not present", path.display());
        return;
    }
    let mut reader = bioformats::formats::flim2::ImarisTiffReader::new();
    reader.set_id(path).unwrap();
    assert_eq!(reader.series_count(), 1);
    let m = reader.metadata().clone();
    assert_eq!(
        (m.size_x, m.size_y, m.size_z, m.size_c, m.size_t),
        (1949, 1949, 1, 3, 1)
    );
    assert_eq!(m.pixel_type, PixelType::Uint16);
    let ome = reader.ome_metadata().unwrap();
    let px = ome.images[0].physical_size_x.unwrap();
    assert!((px - 1.2060021984404887).abs() < 1e-9, "{px}");
    assert_eq!(reader.open_bytes(1).unwrap().len(), 1949 * 1949 * 2);
}

/// Oracle (Bio-Formats 9.0.0) on 1202-interval_30sec_sequence_frame_z stack.oir:
/// AcquisitionDate 2024-12-02T01:52:10.944, Plane DeltaT = t * 30000 ms,
/// PositionZ = 4876.4 + z * 3.93 µm.
#[cfg(feature = "gpl")]
#[test]
fn oir_z_stack_timelapse_matches_java_plane_timing() {
    let path = Path::new(
        "/big/henriksson/ome_images/Olympus-OIR/imagesc-105684/1202-interval_30sec_sequence_frame_z stack.oir",
    );
    if !path.exists() {
        eprintln!("skipping: {} not present", path.display());
        return;
    }
    let mut reader = OirReader::new();
    reader.set_id(path).unwrap();
    let ome = reader.ome_metadata().unwrap();
    let image = &ome.images[0];
    assert_eq!(
        image.acquisition_date.as_deref(),
        Some("2024-12-02T01:52:10.944")
    );
    assert_eq!(image.planes.len(), 80);
    for plane in &image.planes {
        let delta_t = plane.delta_t.expect("DeltaT");
        assert!((delta_t - plane.the_t as f64 * 30.0).abs() < 1e-9);
        let z = plane.position_z.expect("PositionZ");
        assert!((z - (4876.4 + plane.the_z as f64 * 3.93)).abs() < 1e-9);
        assert_eq!(plane.position_z_unit.as_deref(), Some("µm"));
    }
    let last = image.planes.last().unwrap();
    assert_eq!((last.the_z, last.the_c, last.the_t), (7, 1, 4));
    assert_eq!(image.objective_settings_refractive_index, Some(1.0));
    let objective = &ome.instruments[0].objectives[0];
    assert_eq!(objective.immersion.as_deref(), Some("Air"));
    assert!((objective.working_distance.unwrap() - 3100.0).abs() < 1e-9);
    assert_eq!(ome.instruments[0].detectors.len(), 5);
    // Channel.pinhole (fvCommonphase:pinholeDiameter, µm) and the first
    // detector linked by channelId (Java: Detector:0:2 / Detector:0:3).
    let channels = &image.channels;
    assert_eq!(channels[0].pinhole_size, Some(130.0));
    assert_eq!(channels[0].detector_ref.as_deref(), Some("Detector:0:2"));
    assert_eq!(channels[1].detector_ref.as_deref(), Some("Detector:0:3"));
}

/// Oracle (Bio-Formats 9.0.0) on etienne/amy slice z stack_0001.oir:
/// Laser Wavelength 960 (mainLaser laserDataId -> enabled imagingMainLaser),
/// Channel LightSourceSettings LightSource:0:0 (parseChannel laser linkage),
/// Channel Color -16776961 (last entry of the linear lut:LUT), Indexed = true.
#[cfg(feature = "gpl")]
#[test]
fn oir_laser_wavelength_channel_laser_and_lut_color_match_java() {
    let path =
        Path::new("/big/henriksson/ome_images/Olympus-OIR/etienne/amy slice z stack_0001.oir");
    if !path.exists() {
        eprintln!("skipping: {} not present", path.display());
        return;
    }
    let mut reader = OirReader::new();
    reader.set_id(path).unwrap();
    assert!(reader.metadata().is_indexed);
    let ome = reader.ome_metadata().unwrap();
    let lasers = &ome.instruments[0].light_sources;
    assert_eq!(lasers.len(), 1);
    assert_eq!(lasers[0].model.as_deref(), Some("INSIGHT DS-OL_65792"));
    assert_eq!(lasers[0].wavelength, Some(960.0));
    let channel = &ome.images[0].channels[0];
    assert_eq!(channel.color, Some(-16776961));
    assert_eq!(
        channel.light_source_settings_id.as_deref(),
        Some("LightSource:0:0")
    );
}

/// Oracle (Bio-Formats 9.0.0) on zenodo-12773657/DAPI-mCherry_3T_4Z_5Lambda...:
/// only the enabled LD405 imagingMainLaser gets a Wavelength, the lambda
/// channel has no laser linkage (LambdaChannel), Channel:0:0 Color -1, and the
/// LAMBDA axis yields ModuloAlongC spectra 420..620 step 50 (AnnotationRef).
#[cfg(feature = "gpl")]
#[test]
fn oir_lambda_axis_modulo_and_laser_wavelengths_match_java() {
    let path = Path::new(
        "/big/henriksson/ome_images/Olympus-OIR/gh-4205/zenodo-12773657/DAPI-mCherry_3T_4Z_5Lambda-420-630-w10nm-s50nm.oir",
    );
    if !path.exists() {
        eprintln!("skipping: {} not present", path.display());
        return;
    }
    let mut reader = OirReader::new();
    reader.set_id(path).unwrap();
    let ome = reader.ome_metadata().unwrap();
    let wavelengths: Vec<Option<f64>> = ome.instruments[0]
        .light_sources
        .iter()
        .map(|laser| laser.wavelength)
        .collect();
    assert_eq!(wavelengths, vec![Some(405.0), None, None, None]);
    let image = &ome.images[0];
    assert_eq!(image.channels[0].color, Some(-1));
    assert!(image
        .channels
        .iter()
        .all(|channel| channel.light_source_settings_id.is_none()));
    let modulo = image.modulo_c.as_ref().expect("ModuloAlongC");
    assert_eq!(modulo.modulo_type, "spectra");
    assert_eq!(
        (modulo.start, modulo.step, modulo.end),
        (420.0, 50.0, 620.0)
    );
}

/// Oracle (Bio-Formats 9.0.0): CellSensReader.initFile sets
/// `ms.thumbnail = s != 0` for the extra images stored as TIFF IFDs in the
/// .vsi (Image_V4.1_BF.vsi series 27, metadataTest_01.vsi series 1); the ETS
/// pyramid series stay non-thumbnail.
#[cfg(feature = "gpl")]
#[test]
fn cellsens_embedded_tiff_series_are_thumbnails_like_java() {
    use bioformats::formats::flim2::CellSensReader;
    for (path, count) in [
        (
            "/big/henriksson/ome_images/CellSens/evident/Image_V4.1_BF.vsi",
            28usize,
        ),
        (
            "/big/henriksson/ome_images/CellSens/zenodo-17590655/metadataTest_01.vsi",
            2,
        ),
    ] {
        let path = Path::new(path);
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
            continue;
        }
        let mut reader = CellSensReader::new();
        reader.set_id(path).unwrap();
        assert_eq!(reader.series_count(), count);
        for s in 0..count {
            reader.set_series(s).unwrap();
            assert_eq!(reader.is_thumbnail_series(), s == count - 1, "series {s}");
        }
    }
}

/// Oracle (Bio-Formats 9.0.0): VectraReader.initFile sets
/// `ms.thumbnail = s != 0 || r > 0`; LuCa-7color_Scan1.qptiff series 1-8 and
/// the HandEcompressed component TIFF series 1-2 are thumbnails.
#[cfg(feature = "gpl")]
#[test]
fn vectra_non_primary_series_are_thumbnails_like_java() {
    use bioformats::formats::extended::VectraReader;
    for (path, count) in [
        ("/big/henriksson/ome_images/Vectra-QPTIFF/perkinelmer/PKI_scans/LuCa-7color_Scan1.qptiff", 9usize),
        ("/big/henriksson/ome_images/Vectra-QPTIFF/perkinelmer/PKI_fields/HandEcompressed_[11004,54205]_2x2component_data.tif", 3),
    ] {
        let path = Path::new(path);
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
            continue;
        }
        let mut reader = VectraReader::new();
        reader.set_id(path).unwrap();
        assert_eq!(reader.series_count(), count);
        for s in 0..count {
            reader.set_series(s).unwrap();
            assert_eq!(reader.is_thumbnail_series(), s != 0, "series {s}");
        }
    }
}

/// Oracle (Bio-Formats 9.0.0) on manuel/test3.ndpis: channel 0 is named
/// "DAPI 2 (387)" (trimmed) and every channel of every series reports
/// SamplesPerPixel 1 (the extras come through ChannelSeparator).
#[cfg(feature = "gpl")]
#[test]
fn ndpis_channel_names_and_samples_per_pixel_match_java() {
    use bioformats::formats::flim2::NdpisReader;
    let path = Path::new("/big/henriksson/ome_images/Hamamatsu-NDPI/manuel/test3.ndpis");
    if !path.exists() {
        eprintln!("skipping: {} not present", path.display());
        return;
    }
    let mut reader = NdpisReader::new();
    reader.set_id(path).unwrap();
    let ome = reader.ome_metadata().unwrap();
    assert_eq!(ome.images.len(), 6);
    let names: Vec<Option<&str>> = ome.images[0]
        .channels
        .iter()
        .map(|c| c.name.as_deref())
        .collect();
    assert_eq!(
        names,
        vec![
            Some("DAPI 2 (387)"),
            Some("FITC 2 (485)"),
            Some("TRITC 2 (560)")
        ]
    );
    let channel_counts: Vec<usize> = ome.images.iter().map(|i| i.channels.len()).collect();
    assert_eq!(channel_counts, vec![3, 3, 3, 3, 3, 1]);
    for (i, image) in ome.images.iter().enumerate() {
        for (c, channel) in image.channels.iter().enumerate() {
            assert_eq!(channel.samples_per_pixel, 1, "image {i} channel {c}");
        }
    }
}

/// Oracle (Bio-Formats 9.0.0): OIR channel colours from the LUT.
/// etienne/venus stack.oir: Channel:0:0 Color -65281;
/// 1202-interval_30sec_sequence_frame_z stack.oir: 16711935, -16776961.
#[cfg(feature = "gpl")]
#[test]
fn oir_lut_channel_colors_match_java() {
    for (path, colors) in [
        ("/big/henriksson/ome_images/Olympus-OIR/etienne/venus stack.oir", vec![Some(-65281)]),
        (
            "/big/henriksson/ome_images/Olympus-OIR/imagesc-105684/1202-interval_30sec_sequence_frame_z stack.oir",
            vec![Some(16711935), Some(-16776961)],
        ),
    ] {
        let path = Path::new(path);
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
            continue;
        }
        let mut reader = OirReader::new();
        reader.set_id(path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let got: Vec<Option<i32>> = ome.images[0].channels.iter().map(|c| c.color).collect();
        assert_eq!(got, colors, "{}", path.display());
    }
}
