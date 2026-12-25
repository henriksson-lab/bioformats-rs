use bioformats::common::error::BioFormatsError;
use bioformats::common::metadata::MetadataValue;
use bioformats::common::pixel_type::PixelType;
use bioformats::ImageReader;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

fn external_root() -> Option<PathBuf> {
    std::env::var_os("BIOFORMATS_RS_EXTERNAL_FIXTURES").map(PathBuf::from)
}

fn fixture_path(root: &Path, relative: &str) -> PathBuf {
    root.join(relative)
}

fn open_external_image_if_present(root: &Path, relative: &str) -> bool {
    let path = fixture_path(root, relative);
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return false;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();
    assert!(meta.size_x > 0, "zero width for {}", path.display());
    assert!(meta.size_y > 0, "zero height for {}", path.display());
    assert!(
        meta.image_count > 0,
        "zero plane count for {}",
        path.display()
    );

    let plane = reader
        .open_bytes(0)
        .unwrap_or_else(|err| panic!("failed to read first plane from {}: {err}", path.display()));
    assert!(
        !plane.is_empty(),
        "empty first plane for {}",
        path.display()
    );
    true
}

fn open_external_metadata_if_present(root: &Path, relative: &str) -> bool {
    let path = fixture_path(root, relative);
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return false;
    }

    let reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata();
    assert!(meta.size_x > 0, "zero width for {}", path.display());
    assert!(meta.size_y > 0, "zero height for {}", path.display());
    assert!(
        meta.image_count > 0,
        "zero plane count for {}",
        path.display()
    );
    true
}

fn assert_metadata_int(
    meta: &std::collections::HashMap<String, MetadataValue>,
    key: &str,
    value: i64,
) {
    assert!(
        matches!(meta.get(key), Some(MetadataValue::Int(actual)) if *actual == value),
        "wrong metadata value for {key}"
    );
}

fn assert_metadata_float(
    meta: &std::collections::HashMap<String, MetadataValue>,
    key: &str,
    value: f64,
) {
    assert!(
        matches!(meta.get(key), Some(MetadataValue::Float(actual)) if *actual == value),
        "wrong metadata value for {key}"
    );
}

fn assert_metadata_bool(
    meta: &std::collections::HashMap<String, MetadataValue>,
    key: &str,
    value: bool,
) {
    assert!(
        matches!(meta.get(key), Some(MetadataValue::Bool(actual)) if *actual == value),
        "wrong metadata value for {key}"
    );
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn read_file_row(path: &Path, offset: u64, row_bytes: usize) -> Vec<u8> {
    let mut file = File::open(path).unwrap_or_else(|err| {
        panic!(
            "failed to open {} for raw row comparison: {err}",
            path.display()
        )
    });
    file.seek(SeekFrom::Start(offset)).unwrap_or_else(|err| {
        panic!(
            "failed to seek {} to raw row offset {offset}: {err}",
            path.display()
        )
    });
    let mut row = vec![0u8; row_bytes];
    file.read_exact(&mut row).unwrap_or_else(|err| {
        panic!(
            "failed to read {row_bytes} raw row bytes from {}: {err}",
            path.display()
        )
    });
    row
}

fn read_file_f32(path: &Path, offset: u64) -> f32 {
    let mut file = File::open(path).unwrap_or_else(|err| {
        panic!(
            "failed to open {} for raw sample comparison: {err}",
            path.display()
        )
    });
    file.seek(SeekFrom::Start(offset)).unwrap_or_else(|err| {
        panic!(
            "failed to seek {} to raw sample offset {offset}: {err}",
            path.display()
        )
    });
    let mut sample = [0u8; 4];
    file.read_exact(&mut sample).unwrap_or_else(|err| {
        panic!(
            "failed to read raw f32 sample from {}: {err}",
            path.display()
        )
    });
    f32::from_le_bytes(sample)
}

fn le_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn le_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn czi_reduced_stored_xy_entry_count(path: &Path) -> usize {
    let bytes = std::fs::read(path).unwrap_or_else(|err| {
        panic!(
            "failed to read CZI directory from {}: {err}",
            path.display()
        )
    });
    assert!(
        bytes.len() >= 112 && bytes.starts_with(b"ZISRAWFILE"),
        "not a CZI file: {}",
        path.display()
    );

    let file_header = &bytes[32..112];
    let real_dir_position = le_u64(file_header, 52) as usize;
    let legacy_dir_position = le_u64(file_header, 36) as usize;
    let dir_position = [real_dir_position, legacy_dir_position]
        .into_iter()
        .find(|position| *position > 0 && position + 160 <= bytes.len())
        .unwrap_or_else(|| panic!("missing CZI directory in {}", path.display()));

    let dir_header = &bytes[dir_position..dir_position + 32];
    let allocated = le_u64(dir_header, 16) as usize;
    let used = le_u64(dir_header, 24) as usize;
    let entry_count = le_i32(&bytes[dir_position + 32..dir_position + 160], 0).max(0) as usize;
    let body_start = dir_position + 160;
    let body_len = allocated.max(used).saturating_sub(128);
    let body = &bytes[body_start..body_start + body_len.min(bytes.len() - body_start)];
    let fixed_stride = if body.len() >= entry_count.saturating_mul(256) {
        Some(256)
    } else {
        None
    };

    let mut reduced = 0usize;
    let mut offset = 0usize;
    for _ in 0..entry_count {
        if offset + 32 > body.len() {
            break;
        }
        let dim_count = le_i32(body, offset + 28).max(0) as usize;
        let compact_len = 32 + dim_count * 20;
        if offset + compact_len > body.len() {
            break;
        }
        let entry =
            &body[offset..offset + fixed_stride.unwrap_or(compact_len).min(body.len() - offset)];
        let mut has_reduced_xy = false;
        for dim in 0..dim_count {
            let dim_offset = 32 + dim * 20;
            let name = std::str::from_utf8(&entry[dim_offset..dim_offset + 4])
                .unwrap_or("")
                .trim_end_matches('\0')
                .trim();
            if name == "X" || name == "Y" {
                let size = le_i32(entry, dim_offset + 8);
                let stored_size = le_i32(entry, dim_offset + 16);
                has_reduced_xy |= stored_size > 0 && stored_size != size;
            }
        }
        reduced += usize::from(has_reduced_xy);
        offset += fixed_stride.unwrap_or(compact_len);
    }
    reduced
}

fn assert_close_f32(actual: f32, expected: f32, context: &str) {
    assert!(
        (actual - expected).abs() <= 1.0e-6,
        "{context}: expected {expected}, got {actual}"
    );
}

#[test]
fn external_nd2_smoke_set_opens_and_reads_all_planes() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external ND2 fixture tests");
        return;
    };

    // Sizes, image counts and bits-per-pixel match Bio-Formats 9.0.0
    // (.tmp/bf9.jar ND2Reader: BF007 16, Exception_2 14, MeOh_high_fluo_003 12,
    // header_test2 14 significant bits; plane 0 FNV-1a64 identical to Rust).
    // `nd2_chunks` is a Rust-only diagnostic (chunk-map entries plus the
    // pre-image prefix scan added in 70d754f) with no Java counterpart.
    let fixtures = [
        (
            "nd2/downloads.openmicroscopy.org/maxime/BF007.nd2",
            164,
            156,
            1,
            16,
            1,
            51_168,
            34,
        ),
        (
            "nd2/downloads.openmicroscopy.org/jonas/jonas_nd2Test/Exception_2.nd2",
            696,
            520,
            1,
            14,
            31,
            723_840,
            44,
        ),
        (
            "nd2/downloads.openmicroscopy.org/aryeh/MeOh_high_fluo_003.nd2",
            800,
            600,
            1,
            12,
            13,
            960_000,
            47,
        ),
        (
            "nd2/downloads.openmicroscopy.org/jonas/header_test2.nd2",
            696,
            520,
            1,
            14,
            20,
            723_840,
            33,
        ),
    ];

    for (relative, size_x, size_y, size_c, bits_per_pixel, image_count, plane_len, chunk_count) in
        fixtures
    {
        let path = fixture_path(&root, relative);
        assert!(path.exists(), "missing external fixture {}", path.display());

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(
            meta.size_c,
            size_c,
            "wrong channel count for {}",
            path.display()
        );
        assert_eq!(
            meta.bits_per_pixel,
            bits_per_pixel,
            "wrong bit depth for {}",
            path.display()
        );
        assert_eq!(
            meta.image_count,
            image_count,
            "wrong plane count for {}",
            path.display()
        );
        assert!(
            matches!(
                meta.series_metadata.get("nd2_chunks"),
                Some(MetadataValue::Int(actual)) if *actual == chunk_count
            ),
            "wrong ND2 chunk count for {}: {:?}",
            path.display(),
            meta.series_metadata.get("nd2_chunks")
        );

        for plane_index in 0..meta.image_count {
            let plane = reader.open_bytes(plane_index).unwrap_or_else(|err| {
                panic!(
                    "failed to read plane {plane_index} from {}: {err}",
                    path.display()
                )
            });
            assert_eq!(
                plane.len(),
                plane_len,
                "wrong plane {plane_index} byte length for {}",
                path.display()
            );
        }
    }
}

#[test]
fn external_old_nd2_jp2_candidates_open_with_nd2_metadata() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external ND2 fixture tests");
        return;
    };

    let fixtures = [
        (
            "nd2/downloads.openmicroscopy.org/aryeh/b16_14_12.nd2",
            1280,
            1024,
            8,
            PixelType::Uint8,
            1,
            2,
            50,
            100,
            1_310_720,
            0xeb4c_020c_f243_2a21,
        ),
        (
            "nd2/downloads.openmicroscopy.org/aryeh/but3_cont200-1.nd2",
            1392,
            1040,
            16,
            PixelType::Uint16,
            5,
            2,
            1,
            2,
            2_895_360,
            // Java ND2Reader marks old JP2-backed ND2 as big-endian
            // (littleEndian=false) and Rust now does too, returning the same
            // raw bytes: bf9.jar (9.0.0) plane 0 FNV-1a64 = 0xef3630ad38628e8a.
            // (The old 0xdd72ef4645f15e54 was the byte-swapped little-endian view.)
            0xef36_30ad_3862_8e8a,
        ),
    ];

    let mut checked = 0;
    for (
        relative,
        size_x,
        size_y,
        bits_per_pixel,
        pixel_type,
        series_count,
        size_c,
        size_t,
        image_count,
        plane_len,
        expected_hash,
    ) in fixtures
    {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        checked += 1;

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        assert_eq!(
            reader.series_count(),
            series_count,
            "wrong series count for {}",
            path.display()
        );
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(
            meta.bits_per_pixel,
            bits_per_pixel,
            "wrong bit depth for {}",
            path.display()
        );
        assert_eq!(
            meta.pixel_type,
            pixel_type,
            "wrong pixel type for {}",
            path.display()
        );
        assert_eq!(meta.size_c, size_c, "wrong SizeC for {}", path.display());
        assert_eq!(meta.size_t, size_t, "wrong SizeT for {}", path.display());
        assert_eq!(
            meta.image_count,
            image_count,
            "wrong old ND-box JP2-backed ND2 plane count for {}",
            path.display()
        );
        assert!(
            matches!(
                meta.series_metadata.get("nd2_old_jp2"),
                Some(MetadataValue::Bool(true))
            ),
            "old ND2 JP2 metadata flag missing for {}",
            path.display()
        );

        let plane = reader.open_bytes(0).unwrap_or_else(|err| {
            panic!("failed to read first plane from {}: {err}", path.display())
        });
        assert_eq!(
            plane.len(),
            plane_len,
            "wrong decoded plane byte length for {}",
            path.display()
        );
        let actual_hash = fnv1a64(&plane);
        assert_eq!(
            actual_hash,
            expected_hash,
            "wrong decoded plane hash for {}: {actual_hash:#018x}",
            path.display()
        );
    }

    if checked == 0 {
        eprintln!("skipping old ND2 JP2 candidate test; no optional fixtures are present");
    }
}

#[test]
fn external_nd2_zenodo_vpa002_opens_and_reads_first_plane() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external ND2 fixture tests");
        return;
    };

    let path = fixture_path(
        &root,
        "nd2/zenodo.org/records/8161776/files/2D%20500uM%20VPA002.nd2",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();
    assert_eq!(reader.series_count(), 1, "wrong series count");
    assert_eq!(meta.size_x, 1608, "wrong width for {}", path.display());
    assert_eq!(meta.size_y, 1608, "wrong height for {}", path.display());
    // Java 9.0 reports 4 channels whose planes are the first third of the
    // 12-component interleaved buffer; Rust exposes all 12 components.
    assert_eq!(
        meta.size_c,
        12,
        "wrong channel count for {}",
        path.display()
    );
    assert_eq!(meta.size_z, 1, "wrong Z count for {}", path.display());
    assert_eq!(meta.size_t, 1, "wrong T count for {}", path.display());
    // Java 9.0.0: Indexed = false. The only uiColor is white; the camera's
    // plain "Color: 255" LV entry is not a channel colour.
    assert!(
        !meta.is_indexed,
        "wrong indexed flag for {}",
        path.display()
    );
    assert_eq!(
        meta.bits_per_pixel,
        8,
        "wrong bit depth for {}",
        path.display()
    );
    assert_eq!(
        meta.pixel_type,
        PixelType::Uint8,
        "wrong pixel type for {}",
        path.display()
    );
    assert_eq!(
        meta.image_count,
        12,
        "wrong plane count for {}",
        path.display()
    );
    assert!(
        matches!(
            meta.series_metadata.get("nd2_chunks"),
            Some(MetadataValue::Int(actual)) if *actual == 31
        ),
        "wrong ND2 chunk count for {}: {:?}",
        path.display(),
        meta.series_metadata.get("nd2_chunks")
    );

    let plane = reader.open_bytes(0).unwrap_or_else(|err| {
        panic!(
            "failed to read first VPA002 plane from {}: {err}",
            path.display()
        )
    });
    assert_eq!(
        plane.len(),
        1608 * 1608,
        "wrong first VPA002 plane byte length for {}",
        path.display()
    );
    let actual_hash = fnv1a64(&plane);
    assert_eq!(
        actual_hash,
        0x432d_90b5_b257_0299,
        "wrong first VPA002 plane hash for {}: {actual_hash:#018x}",
        path.display()
    );
}

#[test]
fn external_nd2_modern_uicomp_candidate_reads_sample_planes() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external ND2 fixture tests");
        return;
    };

    let path = fixture_path(
        &root,
        "nd2/downloads.openmicroscopy.org/jonas/100217_OD122_001.nd2",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();
    assert_eq!(reader.series_count(), 1, "wrong series count");
    assert_eq!(meta.size_x, 277, "wrong width for {}", path.display());
    assert_eq!(meta.size_y, 311, "wrong height for {}", path.display());
    assert_eq!(meta.size_c, 2, "wrong channel count for {}", path.display());
    // Bio-Formats 9.0.0 (.tmp/bf9.jar): 277x311, Z=29 C=2 T=25, 1450 planes,
    // uint16 with 14 significant bits, XYCZT, non-RGB 172294-byte planes.
    assert_eq!(meta.size_z, 29, "wrong Z count for {}", path.display());
    assert_eq!(meta.size_t, 25, "wrong T count for {}", path.display());
    assert_eq!(
        meta.bits_per_pixel,
        14,
        "wrong bit depth for {}",
        path.display()
    );
    assert_eq!(
        meta.pixel_type,
        PixelType::Uint16,
        "wrong pixel type for {}",
        path.display()
    );
    assert_eq!(
        meta.image_count,
        1450,
        "wrong plane count for {}",
        path.display()
    );
    assert!(
        matches!(
            meta.series_metadata.get("nd2_chunks"),
            Some(MetadataValue::Int(actual)) if *actual == 739
        ),
        "wrong ND2 chunk count for {}: {:?}",
        path.display(),
        meta.series_metadata.get("nd2_chunks")
    );

    for (plane_index, expected_hash) in [
        // FNV-1a64 of the Java 9.0.0 openBytes output for the same planes.
        (0, 0xf677_4d68_4459_1bbc),
        (1, 0xf8bc_6e6c_1033_e3aa),
        (724, 0x07c6_8f0f_407a_0d4c),
    ] {
        let plane = reader.open_bytes(plane_index).unwrap_or_else(|err| {
            panic!(
                "failed to read plane {plane_index} from {}: {err}",
                path.display()
            )
        });
        assert_eq!(
            plane.len(),
            172_294,
            "wrong plane {plane_index} byte length for {}",
            path.display()
        );
        let actual_hash = fnv1a64(&plane);
        assert_eq!(
            actual_hash,
            expected_hash,
            "wrong plane {plane_index} hash for {}: {actual_hash:#018x}",
            path.display()
        );
    }
}

#[test]
fn external_czi_smoke_set_opens_and_reads_all_planes() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external CZI fixture tests");
        return;
    };

    let fixtures = [
        "czi/downloads.openmicroscopy.org/idr0011/Plate1-Blue-A_TS-Stinger/Plate1-Blue-A-03-Scene-1-P1-D1-01.czi",
        "czi/downloads.openmicroscopy.org/idr0011/Plate1-Blue-A_TS-Stinger/Plate1-Blue-A-03-Scene-2-P3-D1-02.czi",
        "czi/downloads.openmicroscopy.org/idr0011/Plate1-Blue-A_TS-Stinger/Plate1-Blue-A-03-Scene-3-P2-D1-03.czi",
    ];

    for relative in fixtures {
        let path = fixture_path(&root, relative);
        assert!(path.exists(), "missing external fixture {}", path.display());

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, 672, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, 512, "wrong height for {}", path.display());
        assert_eq!(
            meta.image_count,
            63,
            "wrong plane count for {}",
            path.display()
        );
        assert_eq!(
            meta.resolution_count,
            1,
            "CZI smoke fixture unexpectedly has pyramid levels for {}",
            path.display()
        );
        assert!(
            matches!(
                meta.series_metadata.get("czi_subblocks"),
                Some(MetadataValue::Int(63))
            ),
            "wrong CZI subblock count for {}",
            path.display()
        );

        for plane_index in 0..meta.image_count {
            let plane = reader.open_bytes(plane_index).unwrap_or_else(|err| {
                panic!(
                    "failed to read plane {} from {}: {err}",
                    plane_index,
                    path.display()
                )
            });
            assert_eq!(
                plane.len(),
                688_128,
                "wrong plane {} byte length for {}",
                plane_index,
                path.display()
            );
        }
    }
}

#[test]
fn external_czi_targeted_mosaic_sets_have_expected_structure() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external CZI fixture tests");
        return;
    };

    let fixtures = [
        "czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Flat.czi",
        "czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
        "czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
        "czi/zenodo.org/records/7015307/files/S=2_2x2_CH=1.czi",
        "czi/zenodo.org/records/7015307/files/W96_B2+B4_S=2_T=1=Z=1_C=1_Tile=5x9.czi",
    ];

    let mut checked = 0usize;
    for relative in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        checked += 1;

        let reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata();
        assert!(meta.size_x > 0, "zero width for {}", path.display());
        assert!(meta.size_y > 0, "zero height for {}", path.display());
        assert!(
            meta.image_count > 0,
            "zero plane count for {}",
            path.display()
        );
        assert!(
            meta.resolution_count >= 1,
            "zero resolution count for {}",
            path.display()
        );
        let subblocks = match meta.series_metadata.get("czi_subblocks") {
            Some(MetadataValue::Int(value)) => *value,
            other => panic!("missing czi_subblocks for {}: {other:?}", path.display()),
        };
        assert!(subblocks > 0, "zero CZI subblocks for {}", path.display());

        assert!(
            subblocks > i64::from(meta.image_count),
            "expected multiple CZI subblocks per logical plane for {}",
            path.display()
        );
    }

    if checked == 0 {
        eprintln!("skipping targeted CZI fixture test; no targeted CZI fixtures are present");
    }
}

#[test]
fn external_czi_real_pyramid_sets_have_expected_directory_structure() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external CZI fixture tests");
        return;
    };

    let fixtures = [
        (
            "czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
            96,
        ),
        (
            "czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
            150,
        ),
    ];

    let mut checked = 0usize;
    for (relative, expected_reduced_xy_entries) in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        checked += 1;

        let reduced_xy_entries = czi_reduced_stored_xy_entry_count(&path);
        assert_eq!(
            reduced_xy_entries,
            expected_reduced_xy_entries,
            "wrong CZI reduced stored X/Y entry count for {}",
            path.display()
        );
    }

    if checked == 0 {
        eprintln!(
            "skipping targeted CZI pyramid test; no targeted CZI pyramid fixtures are present"
        );
    }
}

#[test]
fn external_czi_manifest_tracks_targeted_mosaic_candidates() {
    let manifest = include_str!("../external-fixtures/manifests/fixture_sets.tsv");
    let expected = [
        (
            "czi-openslide-zeiss5-smoke",
            "52281408",
            "https://openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Flat.czi",
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Flat.czi",
        ),
        (
            "czi-openslide-zeiss5-feature",
            "68811968",
            "https://openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
        ),
        (
            "czi-openslide-zeiss5-feature",
            "80002752",
            "https://openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
        ),
        (
            "czi-openslide-zeiss5-pyramid",
            "68811968",
            "https://openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-JXR.czi",
        ),
        (
            "czi-openslide-zeiss5-pyramid",
            "80002752",
            "https://openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
        ),
        (
            "czi-synthetic-tile-smoke",
            "2585792",
            "https://zenodo.org/records/7015307/files/S=2_2x2_CH=1.czi?download=1",
            "external-fixtures/data/czi/zenodo.org/records/7015307/files/S=2_2x2_CH=1.czi",
        ),
        (
            "czi-synthetic-tile-feature",
            "31262496",
            "https://zenodo.org/records/7015307/files/W96_B2+B4_S=2_T=1=Z=1_C=1_Tile=5x9.czi?download=1",
            "external-fixtures/data/czi/zenodo.org/records/7015307/files/W96_B2+B4_S=2_T=1=Z=1_C=1_Tile=5x9.czi",
        ),
        (
            "czi-synthetic-tile-regression-large",
            "737698784",
            "https://zenodo.org/records/7015307/files/W96_B2+B4_S=2_T=2=Z=4_C=3_Tile=5x9.czi?download=1",
            "external-fixtures/data/czi/zenodo.org/records/7015307/files/W96_B2+B4_S=2_T=2=Z=4_C=3_Tile=5x9.czi",
        ),
    ];

    for (set, size, url, path) in expected {
        let found = manifest.lines().any(|line| {
            let fields = line.split('\t').collect::<Vec<_>>();
            fields.len() >= 5
                && fields[0] == set
                && fields[1] == "czi"
                && fields[2] == size
                && fields[3] == url
                && fields[4] == path
        });
        assert!(found, "missing targeted CZI manifest row for {path}");
    }
}

#[test]
fn external_dicom_j2ki_smoke_set_opens_and_reads_first_plane() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external DICOM fixture tests");
        return;
    };

    let fixtures = [
        (
            "dicom/downloads.openmicroscopy.org/nema/WG04/IMAGES/J2KI/CT2_J2KI",
            512,
            512,
            1,
            524_288,
        ),
        (
            "dicom/downloads.openmicroscopy.org/nema/WG04/IMAGES/J2KI/MR1_J2KI",
            512,
            512,
            1,
            524_288,
        ),
        (
            "dicom/downloads.openmicroscopy.org/nema/WG04/IMAGES/J2KI/NM1_J2KI",
            256,
            1024,
            1,
            524_288,
        ),
    ];

    for (relative, size_x, size_y, image_count, plane_len) in fixtures {
        let path = fixture_path(&root, relative);
        assert!(path.exists(), "missing external fixture {}", path.display());

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(
            meta.image_count,
            image_count,
            "wrong plane count for {}",
            path.display()
        );

        let plane = reader.open_bytes(0).unwrap_or_else(|err| {
            panic!("failed to read first plane from {}: {err}", path.display())
        });
        assert_eq!(
            plane.len(),
            plane_len,
            "wrong first plane byte length for {}",
            path.display()
        );
    }
}

#[test]
fn external_sdt_smoke_opens_and_reads_first_plane() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external SDT fixture tests");
        return;
    };

    let path = fixture_path(
        &root,
        "sdt/downloads.openmicroscopy.org/gh-4198/FocalCheck_A1_20x_8xzoom_800nm.sdt",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();
    assert_eq!(meta.size_x, 512, "wrong width for {}", path.display());
    assert_eq!(meta.size_y, 512, "wrong height for {}", path.display());
    assert_eq!(
        meta.image_count,
        8192,
        "wrong plane count for {}",
        path.display()
    );

    let plane = reader
        .open_bytes(0)
        .unwrap_or_else(|err| panic!("failed to read first plane from {}: {err}", path.display()));
    assert_eq!(
        plane.len(),
        524_288,
        "wrong first plane byte length for {}",
        path.display()
    );
}

#[test]
fn external_nrrd_sidecar_smoke_set_opens_and_reads_first_plane() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external NRRD fixture tests");
        return;
    };

    let fixtures = [
        (
            "nrrd/downloads.openmicroscopy.org/gordon/dt-helix.nhdr",
            38,
            39,
            40,
            7,
            41_496,
        ),
        (
            "nrrd/downloads.openmicroscopy.org/glencoe/version4/dt-helix.nhdr",
            38,
            39,
            40,
            7,
            41_496,
        ),
        (
            "nrrd/downloads.openmicroscopy.org/gordon/gk2-rcc-mask.nhdr",
            148,
            190,
            160,
            7,
            787_360,
        ),
    ];

    for (relative, size_x, size_y, image_count, size_c, plane_len) in fixtures {
        let path = fixture_path(&root, relative);
        assert!(path.exists(), "missing external fixture {}", path.display());

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(
            meta.image_count,
            image_count,
            "wrong plane count for {}",
            path.display()
        );
        assert_eq!(
            meta.size_c,
            size_c,
            "wrong channel count for {}",
            path.display()
        );

        let plane = reader.open_bytes(0).unwrap_or_else(|err| {
            panic!("failed to read first plane from {}: {err}", path.display())
        });
        assert_eq!(
            plane.len(),
            plane_len,
            "wrong first plane byte length for {}",
            path.display()
        );
    }
}

#[test]
fn external_multi_format_smoke_set_opens_and_reads_first_plane() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external fixture smoke tests");
        return;
    };

    let fixtures = [
        (
            "amiramesh/downloads.openmicroscopy.org/imagesc-50585/BF_Check.tif",
            100,
            100,
            1,
            10_000,
        ),
        (
            "amiramesh/downloads.openmicroscopy.org/imagesc-50585/BF_CheckMIB.am",
            100,
            100,
            1,
            10_000,
        ),
        (
            "amiramesh/downloads.openmicroscopy.org/imagesc-50585/BF_CheckAmira.am",
            100,
            100,
            1,
            10_000,
        ),
        (
            "ecat7/downloads.openmicroscopy.org/torsten/gradient-512x512x10.v",
            512,
            512,
            10,
            524_288,
        ),
        (
            "cellomics/downloads.openmicroscopy.org/BBBC001/AS_09125_050118150001_A03f00d0.DIB",
            512,
            512,
            1,
            524_288,
        ),
        (
            "mrc/downloads.openmicroscopy.org/EMDB/EMD-2225/EMD-2225.map",
            128,
            128,
            128,
            65_536,
        ),
        (
            "nrrd/downloads.openmicroscopy.org/gordon/dt-helix.nhdr",
            38,
            39,
            40,
            41_496,
        ),
        (
            "nrrd/downloads.openmicroscopy.org/glencoe/version4/dt-helix.nhdr",
            38,
            39,
            40,
            41_496,
        ),
        (
            "nrrd/downloads.openmicroscopy.org/gordon/gk2-rcc-mask.nhdr",
            148,
            190,
            160,
            787_360,
        ),
        (
            "gatan/downloads.openmicroscopy.org/imagesc-36590/SmallMontage0000.dm4",
            1024,
            1024,
            1,
            4_194_304,
        ),
        (
            "gatan/downloads.openmicroscopy.org/imagesc-36590/SmallMontage0001.dm4",
            1024,
            1024,
            1,
            4_194_304,
        ),
        (
            "gatan/downloads.openmicroscopy.org/imagesc-36590/SmallMontage0002.dm4",
            1024,
            1024,
            1,
            4_194_304,
        ),
        (
            "ome-tiff/downloads.openmicroscopy.org/2008-09/single-image.ome.tiff",
            6,
            4,
            1,
            24,
        ),
        (
            "ome-tiff/downloads.openmicroscopy.org/2008-09/multi-pixel-default.ome.tiff",
            6,
            4,
            1,
            24,
        ),
        (
            "ome-tiff/downloads.openmicroscopy.org/2008-09/multi-pixel-aquired.ome.tiff",
            6,
            4,
            1,
            24,
        ),
        (
            "png/downloads.openmicroscopy.org/user-1/dataset-user-1/user-1%2001%20TEST.png",
            285,
            285,
            1,
            324_900,
        ),
        (
            "png/downloads.openmicroscopy.org/user-1/Pdataset-user-1/user-1%2007%20TEST.png",
            285,
            285,
            1,
            324_900,
        ),
        (
            "png/downloads.openmicroscopy.org/user-10/dataset-user-10/user-10%2001%20TEST.png",
            285,
            285,
            1,
            324_900,
        ),
    ];

    for (relative, size_x, size_y, image_count, plane_len) in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(
            meta.image_count,
            image_count,
            "wrong plane count for {}",
            path.display()
        );

        let plane = reader.open_bytes(0).unwrap_or_else(|err| {
            panic!("failed to read first plane from {}: {err}", path.display())
        });
        assert_eq!(
            plane.len(),
            plane_len,
            "wrong first plane byte length for {}",
            path.display()
        );
    }
}

#[test]
fn external_targeted_public_fixture_sets_open_supported_images() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run targeted external fixture tests");
        return;
    };

    let readable_fixtures = [
        "dcimg/downloads.openmicroscopy.org/zenodo-14287640/Cell09/Cell09_642_000_000.dcimg",
        "dcimg/downloads.openmicroscopy.org/zenodo-14287640/Cell09/Cell09_642_000_001.dcimg",
        "dcimg/downloads.openmicroscopy.org/zenodo-14287640/Cell09/Cell09_642_000_002.dcimg",
        "cv7000/downloads.openmicroscopy.org/cpg0016/Dest21053D1-15214/Dest210531-152149_A01_T0001F001L01A01Z01C01.tif",
        "perkinelmer-columbus/downloads.openmicroscopy.org/idr0019/22_lines_HC_EGF_200145913/002003-11.tif",
        "perkinelmer-columbus/downloads.openmicroscopy.org/idr0019/22_lines_HC_EGF_200145913/002003-10.tif",
        "perkinelmer-columbus/downloads.openmicroscopy.org/idr0019/22_lines_HC_EGF_200145913/002003-2.tif",
        "incell3000/downloads.openmicroscopy.org/BBBC013/BBBC013_v1_images_bmp/Channel1-01-A-01.BMP",
        "incell3000/downloads.openmicroscopy.org/BBBC013/BBBC013_v1_images_bmp/Channel1-02-A-02.BMP",
        "incell3000/downloads.openmicroscopy.org/BBBC013/BBBC013_v1_images_bmp/Channel1-03-A-03.BMP",
        "scanr/downloads.openmicroscopy.org/idr0009/0307-10--2007-05-30/data/--W00002--P00001--Z00000--T00000--nucleus-dapi.tif",
        "scanr/downloads.openmicroscopy.org/idr0009/0307-10--2007-05-30/data/--W00002--P00001--Z00000--T00000--pm-647.tif",
        "scanr/downloads.openmicroscopy.org/idr0009/0307-10--2007-05-30/data/--W00002--P00001--Z00000--T00000--vsvg-cfp.tif",
    ];
    let metadata_fixtures = [
        "hamamatsu-ndpi/downloads.openmicroscopy.org/manuel/test3-TRITC%202%20%28560%29.ndpi",
        "hamamatsu-ndpi/downloads.openmicroscopy.org/manuel/test3-DAPI%202%20%28387%29%20.ndpi",
        "hamamatsu-ndpi/downloads.openmicroscopy.org/manuel/test3-FITC%202%20%28485%29.ndpi",
    ];

    let mut opened = 0usize;
    for relative in readable_fixtures {
        if open_external_image_if_present(&root, relative) {
            opened += 1;
        }
    }
    for relative in metadata_fixtures {
        if open_external_metadata_if_present(&root, relative) {
            opened += 1;
        }
    }
    if opened == 0 {
        eprintln!("skipping targeted external fixture test; no targeted fixtures are present");
    }
}

#[test]
fn external_mrc_emd_2225_records_orientation_header_metadata() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external MRC fixture tests");
        return;
    };

    let path = fixture_path(
        &root,
        "mrc/downloads.openmicroscopy.org/EMDB/EMD-2225/EMD-2225.map",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();

    assert_eq!(meta.size_x, 128);
    assert_eq!(meta.size_y, 128);
    assert_eq!(meta.size_z, 128);
    assert_eq!(meta.image_count, 128);
    assert_eq!(meta.pixel_type, PixelType::Float32);
    assert!(meta.is_little_endian);

    assert_metadata_int(&meta.series_metadata, "MapColumnAxis", 1);
    assert_metadata_int(&meta.series_metadata, "MapRowAxis", 2);
    assert_metadata_int(&meta.series_metadata, "MapSectionAxis", 3);
    assert_metadata_int(&meta.series_metadata, "ColumnStart", -64);
    assert_metadata_int(&meta.series_metadata, "RowStart", -64);
    assert_metadata_int(&meta.series_metadata, "SectionStart", -64);
    assert_metadata_float(&meta.series_metadata, "OriginY", 0.0);
    assert_metadata_bool(&meta.series_metadata, "FlipY", true);

    let row_bytes = meta.size_x as usize * meta.pixel_type.bytes_per_sample();
    let stored_first_row = read_file_row(&path, 1024, row_bytes);
    let stored_last_row = read_file_row(&path, 1024 + 127 * row_bytes as u64, row_bytes);
    assert_eq!(crc32_ieee(&stored_first_row), 0xb0c6_fc1f);
    assert_eq!(crc32_ieee(&stored_last_row), 0x1ad4_2bb0);
    assert_ne!(
        stored_first_row, stored_last_row,
        "EMD-2225 edge rows must differ for this row-flip regression check"
    );

    let plane = reader.open_bytes(0).unwrap_or_else(|err| {
        panic!(
            "failed to read first MRC plane from {}: {err}",
            path.display()
        )
    });
    assert_eq!(plane.len(), meta.size_x as usize * meta.size_y as usize * 4);
    assert_eq!(
        crc32_ieee(&plane[..row_bytes]),
        0x1ad4_2bb0,
        "decoded first row should be the stored last row when FlipY=true"
    );
    let decoded_last_row = &plane[plane.len() - row_bytes..];
    assert_eq!(
        crc32_ieee(decoded_last_row),
        0xb0c6_fc1f,
        "decoded last row should be the stored first row when FlipY=true"
    );
}

#[test]
fn external_mrc_emdb_small_and_feature_sets_record_axis_metadata() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external MRC fixture tests");
        return;
    };

    let fixtures = [
        (
            "mrc/raw.githubusercontent.com/ccpem/mrcfile/master/tests/test_data/EMD-3197.map",
            20,
            20,
            20,
            1,
            2,
            3,
            Some(-2),
        ),
        (
            "mrc/raw.githubusercontent.com/ccpem/mrcfile/master/tests/test_data/EMD-3001.map",
            73,
            43,
            25,
            3,
            1,
            2,
            None,
        ),
    ];

    let mut checked = 0usize;
    for (relative, size_x, size_y, size_z, mapc, mapr, maps, column_start) in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        checked += 1;

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, size_x, "wrong width for {}", path.display());
        assert_eq!(meta.size_y, size_y, "wrong height for {}", path.display());
        assert_eq!(meta.size_z, size_z, "wrong depth for {}", path.display());
        assert_eq!(
            meta.image_count,
            size_z,
            "wrong plane count for {}",
            path.display()
        );
        assert_eq!(
            meta.pixel_type,
            PixelType::Float32,
            "wrong pixel type for {}",
            path.display()
        );
        assert_metadata_int(&meta.series_metadata, "MapColumnAxis", mapc);
        assert_metadata_int(&meta.series_metadata, "MapRowAxis", mapr);
        assert_metadata_int(&meta.series_metadata, "MapSectionAxis", maps);
        if let Some(column_start) = column_start {
            assert_metadata_int(&meta.series_metadata, "ColumnStart", column_start);
        }
        // Java MRCReader.openBytes always reverses the row order (lower-left
        // origin) regardless of MAPC/MAPR/MAPS, and the Rust port mirrors that,
        // so FlipY is true for every file. Oracle: bf9.jar (9.0.0) plane 0 of
        // EMD-3001.map (MAPR=1) hashes to 0xc447ab5259378c1a, as Rust does.
        assert_metadata_bool(&meta.series_metadata, "FlipY", true);

        let plane = reader.open_bytes(0).unwrap_or_else(|err| {
            panic!(
                "failed to read first MRC plane from {}: {err}",
                path.display()
            )
        });
        assert_eq!(
            plane.len(),
            size_x as usize * size_y as usize * 4,
            "wrong first MRC plane byte length for {}",
            path.display()
        );
        // Plane 0 FNV-1a64 from the Bio-Formats 9.0.0 oracle (.tmp/bf9.jar).
        let java_plane0_hash = if relative.ends_with("EMD-3197.map") {
            0x2f9c_5004_124a_a4d9u64
        } else {
            0xc447_ab52_5937_8c1a
        };
        assert_eq!(
            fnv1a64(&plane),
            java_plane0_hash,
            "first MRC plane differs from Java for {}",
            path.display()
        );

        if relative.ends_with("EMD-3197.map") {
            let bytes_per_sample = 4u64;
            let row_bytes = size_x as u64 * bytes_per_sample;
            let plane_bytes = size_x as u64 * size_y as u64 * bytes_per_sample;

            let public_samples = [
                (0u64, 0u64, 0u64, -1.801_309_1f32),
                (9, 6, 13, 4.620_779),
                (9, 6, 14, 5.037_393),
                (19, 19, 19, 1.307_857_4),
            ];
            for (z, y, x, expected) in public_samples {
                let offset = 1024 + z * plane_bytes + y * row_bytes + x * bytes_per_sample;
                assert_close_f32(
                    read_file_f32(&path, offset),
                    expected,
                    "EMD-3197 upstream mrcfile storage-order sample",
                );
            }

            assert_metadata_bool(&meta.series_metadata, "FlipY", true);
            assert_close_f32(
                f32::from_le_bytes(
                    plane[plane.len() - row_bytes as usize..][0..4]
                        .try_into()
                        .unwrap(),
                ),
                -1.801_309_1,
                "EMD-3197 decoded last row should contain upstream stored first-row sample",
            );
        }
    }

    if checked == 0 {
        eprintln!("skipping targeted MRC fixture test; no targeted MRC fixtures are present");
    }
}

#[test]
fn external_mrc_imod_signed_mode0_records_signed_orientation_evidence() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external MRC fixture tests");
        return;
    };

    let path = fixture_path(
        &root,
        "mrc/bio3d.colorado.edu/imod/nightlyBuilds/ImodTests/fortIOtests/tst0.sbyte",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let meta = reader.metadata().clone();

    assert_eq!(meta.size_x, 101);
    assert_eq!(meta.size_y, 128);
    assert_eq!(meta.size_z, 1);
    assert_eq!(meta.image_count, 1);
    assert_eq!(meta.pixel_type, PixelType::Int8);
    assert_metadata_bool(&meta.series_metadata, "FlipY", true);

    let row_bytes = meta.size_x as usize;
    let stored_first_row = read_file_row(&path, 1024, row_bytes);
    let stored_last_row = read_file_row(&path, 1024 + 127 * row_bytes as u64, row_bytes);
    assert_eq!(crc32_ieee(&stored_first_row), 0x5183_44f2);
    assert_eq!(crc32_ieee(&stored_last_row), 0xfb1f_abcb);

    let plane = reader.open_bytes(0).unwrap_or_else(|err| {
        panic!(
            "failed to read first IMOD signed-byte MRC plane from {}: {err}",
            path.display()
        )
    });
    assert_eq!(plane.len(), meta.size_x as usize * meta.size_y as usize);
    assert_eq!(crc32_ieee(&plane[..row_bytes]), 0xfb1f_abcb);
    assert_eq!(crc32_ieee(&plane[plane.len() - row_bytes..]), 0x5183_44f2);
}

#[test]
fn external_nikon_raw_manifest_tracks_targeted_no_download_candidates() {
    let manifest = include_str!("../external-fixtures/manifests/fixture_sets.tsv");
    let expected = [
        (
            "nikon-nef-d70-compression-34713-smoke",
            "nikon-nef",
            "https://raw.pixls.us/data/Nikon/D70/20170902_0047.NEF",
            "external-fixtures/data/nikon-nef/raw.pixls.us/data/Nikon/D70/20170902_0047.NEF",
        ),
        (
            "nikon-nef-d40-d50-alternates-smoke",
            "nikon-nef",
            "https://raw.pixls.us/data/Nikon/D40/DSC_1842.NEF",
            "external-fixtures/data/nikon-nef/raw.pixls.us/data/Nikon/D40/DSC_1842.NEF",
        ),
        (
            "nikon-nef-d40-d50-alternates-smoke",
            "nikon-nef",
            "https://raw.pixls.us/data/Nikon/D50/DSC_5155.NEF",
            "external-fixtures/data/nikon-nef/raw.pixls.us/data/Nikon/D50/DSC_5155.NEF",
        ),
        (
            "nikon-nrw-p7000-smoke",
            "nikon-nrw",
            "https://raw.pixls.us/data/Nikon/Coolpix%20P7000/RAW_NIKON_P7000.NRW",
            "external-fixtures/data/nikon-nrw/raw.pixls.us/data/Nikon/Coolpix%20P7000/RAW_NIKON_P7000.NRW",
        ),
    ];

    for (set, format, url, path) in expected {
        let found = manifest.lines().any(|line| {
            let fields = line.split('\t').collect::<Vec<_>>();
            fields.len() >= 5
                && fields[0] == set
                && fields[1] == format
                && fields[3] == url
                && fields[4] == path
        });
        assert!(found, "missing targeted Nikon RAW manifest row for {path}");
    }
}

#[test]
fn external_nikon_nef_34713_reports_explicit_unsupported_decoder_contract() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external Nikon RAW fixture tests");
        return;
    };

    let fixtures = [
        "nikon-nef/raw.pixls.us/data/Nikon/D70/20170902_0047.NEF",
        "nikon-nef/raw.pixls.us/data/Nikon/D40/DSC_1842.NEF",
        "nikon-nef/raw.pixls.us/data/Nikon/D50/DSC_5155.NEF",
    ];

    let mut checked = 0usize;
    for relative in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        checked += 1;

        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        assert!(
            reader.metadata().size_x > 0,
            "zero width for {}",
            path.display()
        );
        assert!(
            reader.metadata().size_y > 0,
            "zero height for {}",
            path.display()
        );
        assert!(
            reader.metadata().image_count > 0,
            "zero plane count for {}",
            path.display()
        );

        let mut saw_nikon_34713 = false;
        for series in 0..reader.series_count() {
            reader
                .set_series(series)
                .unwrap_or_else(|err| panic!("failed to select series {series}: {err}"));
            for plane_index in 0..reader.metadata().image_count {
                let meta = reader.metadata().clone();
                match reader.open_bytes(plane_index) {
                    Ok(plane) => {
                        assert!(
                            !plane.is_empty(),
                            "empty decoded Nikon plane for {}",
                            path.display()
                        );
                        if meta.bits_per_pixel == 12 && meta.size_x >= 3000 && meta.size_y >= 2000
                        {
                            saw_nikon_34713 = true;
                            if relative.ends_with("D70/20170902_0047.NEF") {
                                assert_eq!(meta.size_x, 3040);
                                assert_eq!(meta.size_y, 2014);
                                // The reader now mirrors Java NikonReader.openBytes
                                // (interpolated 3-channel interleaved uint16, big-endian),
                                // not the packed 12-bit NikonCodec output. Bio-Formats
                                // 9.0.0 and 8.5.0 both give 36735360 bytes with
                                // FNV-1a64 0xa47feb80c769f651 for this plane.
                                assert_eq!(plane.len(), 36_735_360);
                                assert_eq!(fnv1a64(&plane), 0xa47f_eb80_c769_f651);
                            }
                        }
                    }
                    Err(BioFormatsError::UnsupportedFormat(message))
                        if message.contains("Nikon NEF compression 34713")
                            && (message.contains(
                                "maker-note IFD tag 150 metadata was parsed",
                            ) || (message.contains("maker-note IFD tag 150")
                                && message.contains("compressed strip byte count/maxBytes"))) =>
                    {
                        saw_nikon_34713 = true;
                    }
                    Err(err) => panic!(
                        "unexpected Nikon NEF decode error for series {series} plane {plane_index} in {}: {err}",
                        path.display()
                    ),
                }
            }
        }
        assert!(
            saw_nikon_34713,
            "no Nikon compression 34713 plane was reached for {}",
            path.display()
        );
    }

    if checked == 0 {
        eprintln!("skipping Nikon NEF fixture test; no Nikon NEF fixtures are present");
    }
}

#[test]
fn external_nikon_d70_34713_matches_java_nikon_reader_output_if_tools_present() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external Nikon RAW fixture tests");
        return;
    };
    let path = fixture_path(
        &root,
        "nikon-nef/raw.pixls.us/data/Nikon/D70/20170902_0047.NEF",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }
    // The Rust reader mirrors Java NikonReader.openBytes (CFA interpolation to
    // interleaved RGB uint16), so the oracle is the Java reader itself rather than
    // the packed NikonCodec stream this test originally compared against.
    let Some(jar) = [".tmp/bf9.jar", "bioformats_package.jar"]
        .into_iter()
        .map(PathBuf::from)
        .find(|jar| jar.exists())
    else {
        eprintln!("skipping Nikon Java parity test; no Bio-Formats package jar is present");
        return;
    };
    if Command::new("javac").arg("-version").output().is_err() {
        eprintln!("skipping Nikon Java parity test; javac is not available");
        return;
    }
    if Command::new("java").arg("-version").output().is_err() {
        eprintln!("skipping Nikon Java parity test; java is not available");
        return;
    }

    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    let mut rust_plane = None;
    for series in 0..reader.series_count() {
        reader
            .set_series(series)
            .unwrap_or_else(|err| panic!("failed to select series {series}: {err}"));
        let meta = reader.metadata().clone();
        if meta.size_x == 3040 && meta.size_y == 2014 && meta.bits_per_pixel == 12 {
            rust_plane = Some(
                reader
                    .open_bytes(0)
                    .unwrap_or_else(|err| panic!("failed to decode Nikon RAW series: {err}")),
            );
            break;
        }
    }
    let rust_plane = rust_plane.expect("D70 Nikon RAW series was not exposed");
    let rust_crc = crc32_ieee(&rust_plane);

    let oracle = java_nikon_reader_oracle(&path, &jar)
        .unwrap_or_else(|err| panic!("failed to run Java NikonReader oracle: {err}"));
    assert_eq!(oracle.width, 3040);
    assert_eq!(oracle.height, 2014);
    assert_eq!(oracle.bits_per_sample, 12);
    assert_eq!(rust_plane.len(), oracle.bytes);
    assert_eq!(rust_crc, oracle.crc32);
}

#[derive(Debug)]
struct NikonReaderOracle {
    width: u32,
    height: u32,
    bits_per_sample: u16,
    bytes: usize,
    crc32: u32,
}

fn java_nikon_reader_oracle(path: &Path, jar: &Path) -> std::io::Result<NikonReaderOracle> {
    let dir = std::env::temp_dir().join(format!(
        "bioformats-rs-nikon-reader-oracle-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    let source = dir.join("NikonReaderOracle.java");
    fs::write(&source, NIKON_READER_ORACLE_JAVA)?;

    let compile = Command::new("javac")
        .arg("-cp")
        .arg(jar)
        .arg(&source)
        .output()?;
    if !compile.status.success() {
        let message = String::from_utf8_lossy(&compile.stderr).into_owned();
        let _ = fs::remove_dir_all(&dir);
        return Err(std::io::Error::other(message));
    }

    let classpath = format!("{}:{}", jar.display(), dir.display());
    let output = Command::new("java")
        .arg("-cp")
        .arg(classpath)
        .arg("NikonReaderOracle")
        .arg(path)
        .output()?;
    let _ = fs::remove_dir_all(&dir);
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(std::io::Error::other(message));
    }

    parse_nikon_reader_oracle_output(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| std::io::Error::other("unparseable oracle output"))
}

fn parse_nikon_reader_oracle_output(output: &str) -> Option<NikonReaderOracle> {
    let line = output
        .lines()
        .find(|line| line.starts_with("nikon-reader "))?;
    let mut width = None;
    let mut height = None;
    let mut bits_per_sample = None;
    let mut bytes = None;
    let mut crc32 = None;
    for field in line.split_whitespace().skip(1) {
        let (key, value) = field.split_once('=')?;
        match key {
            "width" => width = value.parse().ok(),
            "height" => height = value.parse().ok(),
            "bps" => bits_per_sample = value.parse().ok(),
            "bytes" => bytes = value.parse().ok(),
            "crc32" => crc32 = u32::from_str_radix(value, 16).ok(),
            _ => {}
        }
    }
    Some(NikonReaderOracle {
        width: width?,
        height: height?,
        bits_per_sample: bits_per_sample?,
        bytes: bytes?,
        crc32: crc32?,
    })
}

const NIKON_READER_ORACLE_JAVA: &str = r#"
import java.util.zip.CRC32;

import loci.formats.FormatTools;
import loci.formats.ImageReader;

public class NikonReaderOracle {
  public static void main(String[] args) throws Exception {
    ImageReader reader = new ImageReader();
    try {
      reader.setId(args[0]);
      for (int s = 0; s < reader.getSeriesCount(); s++) {
        reader.setSeries(s);
        if (reader.getSizeX() == 3040 && reader.getSizeY() == 2014) {
          byte[] plane = reader.openBytes(0);
          CRC32 crc = new CRC32();
          crc.update(plane);
          System.out.println("nikon-reader width=" + reader.getSizeX() +
            " height=" + reader.getSizeY() + " bps=" + reader.getBitsPerPixel() +
            " bytes=" + plane.length + " crc32=" + Long.toHexString(crc.getValue()));
          return;
        }
      }
      throw new IllegalStateException("no 3040x2014 Nikon series");
    }
    finally {
      reader.close();
    }
  }
}
"#;

#[test]
fn external_nikon_nrw_candidate_opens_metadata_if_present() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external Nikon RAW fixture tests");
        return;
    };

    open_external_metadata_if_present(
        &root,
        "nikon-nrw/raw.pixls.us/data/Nikon/Coolpix%20P7000/RAW_NIKON_P7000.NRW",
    );
}

// ── Real-file parity regressions from the BX sweep over /big/henriksson/ome_images
// (Bio-Formats 9.0.0 values). Each test skips when the file is absent.

fn ome_images_file(relative: &str) -> Option<PathBuf> {
    let path = PathBuf::from("/big/henriksson/ome_images").join(relative);
    if path.exists() {
        Some(path)
    } else {
        eprintln!("skipping missing ome_images fixture {}", path.display());
        None
    }
}

#[test]
fn external_amira_header_with_latin1_bytes_opens_like_java() {
    let Some(path) = ome_images_file("AmiraMesh/zenodo-18337391/Electron_tomogram.am") else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    let meta = reader.metadata().clone();
    assert_eq!((meta.size_x, meta.size_y, meta.size_z), (1291, 1591, 116));
    assert!(!reader
        .open_bytes_region(115, 0, 0, 16, 16)
        .unwrap()
        .is_empty());
}

#[test]
fn external_nrrd_gzip_byte_skip_minus_one_reads_like_java() {
    let Some(path) = ome_images_file("NRRD/midas/01011-dwi.nhdr") else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    assert_eq!(reader.metadata().image_count, 85 * 59);
    let plane = reader.open_bytes(0).unwrap();
    // Java 9.0.0: CRC32 be52283f over the 144x144 16-bit first plane.
    assert_eq!(crc32_ieee(&plane), 0xbe52283f);
}

#[test]
fn external_dicom_wsi_series_follow_java_compare_order_and_have_ome_images() {
    let Some(path) = ome_images_file("DICOM/wsi/2023-04-28/PAWDLM-0BLLXP_A2_RAW/DCM_0") else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    let mut sizes = Vec::new();
    for s in 0..reader.series_count() {
        reader.set_series(s).unwrap();
        sizes.push((reader.metadata().size_x, reader.metadata().size_y));
    }
    // DicomFileInfo.compareTo: VOLUME levels largest first, then THUMBNAIL,
    // OVERVIEW and LABEL, whichever file was opened.
    assert_eq!(
        sizes,
        [
            (9959, 13840),
            (2489, 3460),
            (1244, 1730),
            (552, 768),
            (1600, 609),
            (807, 837)
        ]
    );
    let ome = reader.ome_metadata().unwrap();
    let names: Vec<_> = ome.images.iter().map(|i| i.name.as_deref()).collect();
    assert_eq!(
        names,
        [
            Some("VOLUME"),
            Some("VOLUME"),
            Some("VOLUME"),
            Some("THUMBNAIL"),
            Some("OVERVIEW"),
            Some("LABEL")
        ]
    );
    assert_eq!(ome.images[1].physical_size_x_unit.as_deref(), Some("mm"));
    assert!((ome.images[1].physical_size_x.unwrap() - 0.001010704459622).abs() < 1e-12);
}

#[test]
fn external_nd2_acq_times_follow_java_per_series_count() {
    let Some(path) = ome_images_file("ND2/jonas/multicolorTest.nd2") else {
        return;
    };
    let reader = ImageReader::open(&path).unwrap();
    let ome = reader.ome_metadata().unwrap();
    let dt: Vec<f64> = ome.images[0].planes[..6]
        .iter()
        .map(|p| p.delta_t.unwrap())
        .collect();
    // Java 9.0.0: split XYCZT, tsT holds Z*T stamps, so stampIndex = n / sizeC.
    let expected = [0.16411, 0.16411, 2.57375, 2.57375, 4.98202, 4.98202];
    for (got, want) in dt.iter().zip(expected) {
        assert!((got - want).abs() < 1e-3, "{dt:?}");
    }
}

#[test]
fn external_nd2_rgb_plane_coordinates_use_effective_channels() {
    let Some(path) = ome_images_file("ND2/aryeh/Time sequence 24.nd2") else {
        return;
    };
    let reader = ImageReader::open(&path).unwrap();
    let ome = reader.ome_metadata().unwrap();
    let zct: Vec<_> = ome.images[0].planes[..3]
        .iter()
        .map(|p| (p.the_z, p.the_c, p.the_t))
        .collect();
    assert_eq!(zct, [(0, 0, 0), (0, 0, 1), (0, 0, 2)]);
}

#[test]
fn external_wsi_sub_resolutions_are_thumbnail_series_like_java() {
    for (relative, expected) in [
        (
            "Hamamatsu-NDPI/openslide/CMU-1/CMU-1.ndpi",
            &[false, true, true, true, true][..],
        ),
        (
            "Leica-SCN/openslide/Leica-1/Leica-1.scn",
            &[false, false, true, false, false, false, false, true][..],
        ),
        ("Ventana/openslide/Ventana-1.bif", &[false, true, true][..]),
    ] {
        let Some(path) = ome_images_file(relative) else {
            continue;
        };
        let mut reader = ImageReader::open(&path).unwrap();
        for (s, &thumbnail) in expected.iter().enumerate() {
            reader.set_series(s).unwrap();
            assert_eq!(
                reader.metadata().thumbnail,
                thumbnail,
                "{relative} series {s}"
            );
        }
    }
}

#[test]
fn external_imaris_flattens_resolutions_like_java() {
    let Some(path) = ome_images_file("Imaris-IMS/bitplane/performance/performanceTestImage.ims")
    else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    let mut sizes = Vec::new();
    for s in 0..reader.series_count() {
        reader.set_series(s).unwrap();
        sizes.push((reader.metadata().size_x, reader.metadata().size_z));
    }
    assert_eq!(sizes, [(1024, 98), (512, 98), (256, 49), (128, 24)]);
    let ome = reader.ome_metadata().unwrap();
    assert_eq!(ome.images.len(), 4);
    assert_eq!(ome.images[0].physical_size_x, Some(0.143));
    assert_eq!(ome.images[0].physical_size_z, Some(0.364));
}

// ── BY: plain multi-series TIFF OME (Bio-Formats 9.0.0 ImageInfo -omexml).

#[test]
fn external_plain_tiff_multi_series_ome_matches_java() {
    let Some(path) = ome_images_file("TIFF/libtiff/dscf0013.tif") else {
        return;
    };
    let reader = ImageReader::open(&path).unwrap();
    assert_eq!(reader.series_count(), 2);
    let ome = reader.ome_metadata().unwrap();
    let names: Vec<_> = ome.images.iter().map(|i| i.name.as_deref()).collect();
    assert_eq!(names, [Some("dscf0013.tif #1"), Some("dscf0013.tif #2")]);
    let first = &ome.images[0];
    assert_eq!(
        first.acquisition_date.as_deref(),
        Some("2004-11-10T00:00:31")
    );
    assert_eq!(first.physical_size_x, Some(352.77777777777777));
    let second = &ome.images[1];
    let pixels = second.pixels.as_ref().unwrap();
    assert_eq!((pixels.size_x, pixels.size_y, pixels.size_c), (160, 120, 3));
    assert!(second.acquisition_date.is_none() && second.physical_size_x.is_none());
    // populatePixels(store, this, exif != null): a Plane for every series.
    assert_eq!((first.planes.len(), second.planes.len()), (1, 1));
}

#[test]
fn external_plain_tiff_4bit_and_1bit_pages_are_one_series_like_java() {
    let Some(path) = ome_images_file("TIFF/libtiff/text.tif") else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    assert_eq!(reader.series_count(), 1);
    assert_eq!(
        (reader.metadata().size_t, reader.metadata().image_count),
        (2, 2)
    );
    let ome = reader.ome_metadata().unwrap();
    assert_eq!(ome.images.len(), 1);
    assert_eq!(ome.images[0].name.as_deref(), Some("text.tif"));
    // The uncompressed 1-bit page; Java 9.0.0 reads 542808 bytes.
    assert_eq!(reader.open_bytes(1).unwrap().len(), 1512 * 359);
}

#[test]
fn external_nd2_truncated_raw_chunk_reads_past_chunk_like_java() {
    let Some(path) = ome_images_file("ND2/jonas/divisionByZero/290110.tranMgc005cr.nd2") else {
        return;
    };
    let mut reader = ImageReader::open(&path).unwrap();
    assert_eq!(reader.metadata().image_count, 195);
    // Each ImageDataSeq chunk holds 158504 bytes for a 162864-byte plane; Java
    // 9.0.0 readPlane()s on past the chunk end. CRC32 of Java's planes:
    assert_eq!(crc32_ieee(&reader.open_bytes(0).unwrap()), 0x4f46f089);
    assert_eq!(crc32_ieee(&reader.open_bytes(194).unwrap()), 0x0f4ca1c4);
}

#[test]
fn external_nd2_xml_channel_color_is_not_a_channel_color_like_java() {
    for relative in [
        "ND2/zenodo-10277961/MRAP1 KO DN_10X03.nd2",
        "ND2/zenodo-12734440/HE_002.nd2",
    ] {
        let Some(path) = ome_images_file(relative) else {
            continue;
        };
        let reader = ImageReader::open(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let channels = &ome.images[0].channels;
        let names: Vec<_> = channels.iter().map(|c| c.name.as_deref()).collect();
        assert_eq!(names, [Some("Blue"), Some("Green"), Some("Red")]);
        // Java 9.0.0 sets no Channel Color: the camera "Color" entries are
        // neither LV uiColor nor XML *ChannelColor.
        assert!(channels.iter().all(|c| c.color.is_none()), "{relative}");
    }
}

/// Java opens `*.tiff.gz` through `GZipHandle` (Location.getHandle) and
/// detects TiffDelegateReader on the decompressed stream. Bio-Formats 9.0.0:
/// one series, 1360x1024 uint16 little-endian, plane FNV-1a64 0x0379b25f034a21b2.
#[test]
fn external_operetta_tiff_gz_reads_through_gzip_handle_like_java() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external gzip fixture tests");
        return;
    };
    let path = fixture_path(
        &root,
        "perkinelmer-operetta/downloads.openmicroscopy.org/59548/96015bda-454a-4a19-929b-2212ce6b3a6b/r01c01-0991679013.tiff.gz",
    );
    if !path.exists() {
        eprintln!("skipping missing external fixture {}", path.display());
        return;
    }
    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
    assert_eq!(reader.series_count(), 1);
    let meta = reader.metadata().clone();
    assert_eq!((meta.size_x, meta.size_y), (1360, 1024));
    assert_eq!(
        (meta.size_z, meta.size_c, meta.size_t, meta.image_count),
        (1, 1, 1, 1)
    );
    assert_eq!(meta.pixel_type, PixelType::Uint16);
    assert!(meta.is_little_endian);
    assert!(!meta.is_rgb);
    assert!(!reader.is_thumbnail_series());
    let plane = reader.open_bytes(0).unwrap();
    assert_eq!(plane.len(), 2_785_280);
    assert_eq!(fnv1a64(&plane), 0x0379_b25f_034a_21b2);
    assert_eq!(
        reader.ome_metadata().unwrap().images[0].name.as_deref(),
        Some("r01c01-0991679013.tiff.gz")
    );
}

/// Java NikonReader (which also claims these DNG files) keeps
/// CoreMetadata.thumbnail false: IFD 0 is a reduced-resolution preview but
/// the merged full-resolution SubIFD becomes `ifds.get(0)`.
#[test]
fn external_nikon_reader_raw_series_is_not_thumbnail_like_java() {
    let Some(root) = external_root() else {
        eprintln!("set BIOFORMATS_RS_EXTERNAL_FIXTURES to run external Nikon RAW fixture tests");
        return;
    };
    // (path, sizeX, sizeY, little-endian, optional plane FNV-1a64 from 9.0.0)
    let fixtures: [(&str, u32, u32, bool, Option<u64>); 2] = [
        (
            "nikon-nef/raw.pixls.us/data/Nikon/D70/20170902_0047.NEF",
            3040,
            2014,
            false,
            None,
        ),
        (
            "dng/raw.pixls.us/data/Canon/Canon%20PowerShot%20A410/CANON_A410_CHDK_CRW_0741.DNG",
            2144,
            1560,
            true,
            Some(0x29b7_427e_31ed_47a6),
        ),
    ];
    for (relative, size_x, size_y, little, hash) in fixtures {
        let path = fixture_path(&root, relative);
        if !path.exists() {
            eprintln!("skipping missing external fixture {}", path.display());
            continue;
        }
        let mut reader = ImageReader::open(&path)
            .unwrap_or_else(|err| panic!("failed to open {}: {err}", path.display()));
        assert_eq!(reader.series_count(), 1, "{relative}");
        let meta = reader.metadata().clone();
        assert_eq!((meta.size_x, meta.size_y), (size_x, size_y), "{relative}");
        assert_eq!((meta.size_c, meta.image_count), (3, 1), "{relative}");
        assert_eq!(meta.pixel_type, PixelType::Uint16, "{relative}");
        assert!(meta.is_rgb && meta.is_interleaved, "{relative}");
        assert_eq!(meta.is_little_endian, little, "{relative}");
        assert!(!meta.thumbnail, "{relative}");
        assert!(!reader.is_thumbnail_series(), "{relative}");
        if let Some(hash) = hash {
            assert_eq!(fnv1a64(&reader.open_bytes(0).unwrap()), hash, "{relative}");
        }
    }
}
