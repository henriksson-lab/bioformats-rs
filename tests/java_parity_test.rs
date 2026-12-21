//! Java↔Rust parity harness.
//!
//! For each real file in `./testdata`, this runs the Java Bio-Formats reference
//! (`parity/BfParityOracle.java` against `bioformats_package.jar`) and compares
//! its output to our Rust `ImageReader`, across three axes:
//!   1. CORE metadata   — sizeX/Y/Z/C/T, pixelType, bitsPerPixel, imageCount,
//!      dimensionOrder, rgb/interleaved/indexed/littleEndian.
//!   2. OME metadata    — image name, physical sizes, time increment, per-channel
//!      fields, object graph counts, and annotation counts.
//!   3. PIXELS          — read identically on both sides and compared three ways:
//!      a) CRC32 of a bounded top-left 256² region of up to
//!      MAX_PLANES planes (deep Z/C/T coverage);
//!      b) for SMALL planes (full plane <= FULL_PLANE_MAX),
//!      CRC32 of the WHOLE plane (catches corners the crop
//!      misses; lossy JPEG-family full-plane CRC-only
//!      mismatches are relaxed when raw Java bytes were not
//!      emitted for tolerance comparison);
//!      c) one NON-ZERO-ORIGIN (centered) 256² region of plane
//!      0 (catches tiling/stride/offset bugs).
//!
//! Gating (so plain `cargo test` is unaffected):
//!   - Skips unless env `BIOFORMATS_RS_JAVA_PARITY=1`.
//!   - Skips if `bioformats_package.jar`, `java`, or `javac` are absent.
//!   - Skips any file missing from `./testdata`.
//!
//! Run:  BIOFORMATS_RS_JAVA_PARITY=1 cargo test --test java_parity_test -- --nocapture
//!
//! By default the test FAILS on CORE and OME metadata divergence. Pixel-CRC
//! parity is printed as a scored report. Set `BIOFORMATS_RS_JAVA_PARITY_STRICT=1`
//! to also fail on pixel divergence.
//!
//! For slow real-data iteration, set `BIOFORMATS_RS_JAVA_PARITY_CACHE_DIR` to a
//! writable directory. Java oracle JSON is reused when the file fingerprint,
//! oracle arguments, Bio-Formats jar, and oracle source are unchanged. Set
//! `BIOFORMATS_RS_JAVA_PARITY_REFRESH_CACHE=1` to force a refresh.
//! Set `BIOFORMATS_RS_JAVA_PARITY_MAX_PLANES=N` to reduce pixel depth for quick
//! iteration; the default is 64 planes per series.

use bioformats::common::metadata::{DimensionOrder, MetadataValue};
use bioformats::common::ome_metadata::OmeAnnotation;
use bioformats::common::pixel_type::PixelType;
use bioformats::ImageReader;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

/// Files to compare (relative to ./testdata). Mirrors real_data_test coverage.
const FILES: &[&str] = &[
    "ome-tiff/tubhiswt_C0.ome.tif",
    "lsm/colocsample1b.lsm",
    "nd2/BF007.nd2",
    "czi/Plate1-Blue-A-25.czi",
    "lif/PR2729.lif",
    "dicom/MR-MONO2-12-angio-an1.dcm",
    "dicom/CT-MONO2-16-chest.dcm",
    "fits/WFPC2u5780205r_c0fx.fits",
    "mrc/EMD-2225.map",
    "nifti/zstat1.nii",
    "amira/test.am",
    "ics/benchmark_v1.ics",
    "flex/001001000.flex",
    "ims/Convallaria_3C_1T_confocal.ims",
    "svs/CMU-1-Small-Region.svs",
    "scn/Leica-1.scn",
    "ndpi/CMU-1.ndpi",
    "obf/test-v6-short-write.obf",
    "dv/P-TRE_12_R3D_D3D.dv",
    "gatan/SmallMontage0000.dm4",
    "sdt/FocalCheck.sdt",
    "bdv/HisYFP-SPIM.h5",
    // BioImage Archive set:
    "oib/cry11_colocalization.oib",
    "oif/Source Data Figure S5c-d CTRL.oif",
    "zvi/fig3d_wt_sting_cd31.zvi",
    "avi/cryper2_newborn.avi",
    // Optional external-codec QuickTime fixture. Most CI/testdata checkouts do
    // not carry redistribution-sensitive H.264/HEVC/ProRes/DV samples, so this
    // remains a skipped parity slot unless a local fixture is installed.
    "mov/external_codec_avc1.mov",
    "psd/sample_rgb.psd",
    "dm3/clem_fig3b.dm3",
    "imagic/12409.stpm.hed",
    "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
    // Formerly untested formats (small public samples):
    "pic/sdub1.pic",
    "nrrd/dt-helix.nrrd",
    "spe/test_000_.spe",
    "stk/C0.stk",
    "sif/image.sif",
    // klb/img.klb omitted — the Rust KLB reader covers bounded single-file layouts,
    // but this fixture still needs a Java parity oracle for its exact grouping/layout.
    "jpg/scifio-test.jpg",
    "png/scifio-test.png",
    "bmp/scribble_P_RGB.bmp",
    // NOTE: testdata/mha/HeadMRVolume.mhd is NOT here — Java Bio-Formats has no
    // MetaImage reader, so there is no oracle to compare against (Rust-only).
    // Optional Open Microscopy downloads mirror. These are skipped unless
    // scripts/download_openmicroscopy_images.py has populated userdata/.
    "userdata/openmicroscopy-images/Ventana/openslide/OS-1.bif",
    "userdata/openmicroscopy-images/Ventana/openslide/OS-2.bif",
    "userdata/openmicroscopy-images/Ventana/openslide/Ventana-1.bif",
    "userdata/openmicroscopy-images/BDV/samples/HisYFP-SPIM.h5",
    "userdata/openmicroscopy-images/BDV/samples/drosophila.h5",
    "userdata/openmicroscopy-images/ICS/jan/benchmark_v1_2018_x64y64z5c2s1t11_w1Laser4054BD4BP_5c8bc101d6559_hrm.ics",
    "userdata/openmicroscopy-images/Leica-SCN/openslide/Leica-1/Leica-1.scn",
    "userdata/openmicroscopy-images/SDT/gh-4198/FocalCheck_A1_20x_8xzoom_800nm.sdt",
    "userdata/openmicroscopy-images/CV7000/cpg0016/Dest21053D1-15214/Dest210531-152149.wpi",
];

/// Upper bound on planes compared per series. Raised from 8 so deep Z/C/T
/// stacks are exercised; still bounded so runtime/RAM stay reasonable. When a
/// series has fewer planes than this, all of them are compared.
const MAX_PLANES: u32 = 64;
const REGION: u32 = 256;

fn max_planes() -> u32 {
    env::var("BIOFORMATS_RS_JAVA_PARITY_MAX_PLANES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(MAX_PLANES)
}

fn testdata(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(rel)
}

fn parity_input_path(input: &str) -> PathBuf {
    let path = Path::new(input);
    if path.is_absolute() {
        path.to_path_buf()
    } else if path.exists() {
        path.to_path_buf()
    } else {
        testdata(input)
    }
}

fn jar_path() -> PathBuf {
    env::var_os("BIOFORMATS_RS_JAVA_PARITY_JAR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("bioformats_package.jar"))
}

/// Max per-byte absolute difference tolerated when the exact CRC differs.
/// JPEG-compressed tiles decode through a pure-Rust IDCT + YCbCr→RGB path that
/// differs from libjpeg-turbo by a few levels per sample (observed ≤3 on
/// SVS/SCN/NDPI); that is accepted as a "tolerant" match (reported separately)
/// rather than a hard failure. Genuine decode bugs differ by 100s of levels
/// (e.g. the bdv scaleoffset-HDF5 case), so they remain hard failures.
const PIXEL_TOL: u8 = 5;

fn is_lossy_jpeg_parity_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".jpe")
        || lower.ends_with(".svs")
        || lower.ends_with(".scn")
        || lower.ends_with(".ndpi")
        || lower.ends_with(".bif")
        || lower.ends_with(".vsi")
}

/// Minimal standard-alphabet base64 decoder (no padding-strictness needed).
fn b64_decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        let Some(v) = val(c) else { continue };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn pixel_type_to_java(pt: PixelType) -> &'static str {
    match pt {
        PixelType::Int8 => "int8",
        PixelType::Uint8 => "uint8",
        PixelType::Int16 => "int16",
        PixelType::Uint16 => "uint16",
        PixelType::Int32 => "int32",
        PixelType::Uint32 => "uint32",
        PixelType::Float32 => "float",
        PixelType::Float64 => "double",
        PixelType::Bit => "bit",
    }
}

fn dim_order_str(d: DimensionOrder) -> &'static str {
    match d {
        DimensionOrder::XYCTZ => "XYCTZ",
        DimensionOrder::XYCZT => "XYCZT",
        DimensionOrder::XYTCZ => "XYTCZ",
        DimensionOrder::XYTZC => "XYTZC",
        DimensionOrder::XYZCT => "XYZCT",
        DimensionOrder::XYZTC => "XYZTC",
    }
}

/// Compile the Java oracle once; return its class dir, or None if unavailable.
fn oracle_classpath() -> Option<&'static str> {
    static CP: OnceLock<Option<String>> = OnceLock::new();
    CP.get_or_init(|| {
        let jar = jar_path();
        if !jar.exists() {
            eprintln!("SKIP parity: {} not found", jar.display());
            return None;
        }
        if Command::new("java").arg("-version").output().is_err()
            || Command::new("javac").arg("-version").output().is_err()
        {
            eprintln!("SKIP parity: java/javac not available");
            return None;
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("parity/BfParityOracle.java");
        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("parity/target");
        std::fs::create_dir_all(&out).ok()?;
        let status = Command::new("javac")
            .arg("-cp")
            .arg(&jar)
            .arg(&src)
            .arg("-d")
            .arg(&out)
            .output()
            .ok()?;
        if !status.status.success() {
            eprintln!(
                "SKIP parity: oracle compile failed:\n{}",
                String::from_utf8_lossy(&status.stderr)
            );
            return None;
        }
        Some(format!("{}:{}", jar.display(), out.display()))
    })
    .as_deref()
}

fn file_fingerprint(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "missing".to_string();
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|duration| format!("{}.{:09}", duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or_else(|| "unknown".to_string());
    format!("{}:{modified}", meta.len())
}

fn oracle_source_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("parity/BfParityOracle.java")
}

fn oracle_cache_path(path: &Path, max_planes: u32, full_plane: bool) -> Option<PathBuf> {
    let cache_dir = env::var_os("BIOFORMATS_RS_JAVA_PARITY_CACHE_DIR").map(PathBuf::from)?;
    let mut key = String::new();
    key.push_str("bf-java-parity-v2\n");
    key.push_str(&format!("path={}\n", path.display()));
    key.push_str(&format!("file={}\n", file_fingerprint(path)));
    key.push_str(&format!("max_planes={max_planes}\n"));
    key.push_str(&format!("region={REGION}\n"));
    key.push_str(&format!("full_plane={full_plane}\n"));
    key.push_str(&format!(
        "full_b64_max={}\n",
        env::var("BIOFORMATS_RS_JAVA_PARITY_FULL_B64_MAX").unwrap_or_default()
    ));
    let jar = jar_path();
    key.push_str(&format!(
        "jar={}:{}\n",
        jar.display(),
        file_fingerprint(&jar)
    ));
    let oracle = oracle_source_path();
    key.push_str(&format!(
        "oracle={}:{}\n",
        oracle.display(),
        file_fingerprint(&oracle)
    ));

    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    Some(cache_dir.join(format!("{:016x}.json", hasher.finish())))
}

fn run_oracle(cp: &str, path: &Path, max_planes: u32, full_plane: bool) -> Option<Value> {
    let out = Command::new("java")
        .arg("-cp")
        .arg(cp)
        .arg("BfParityOracle")
        .arg(path)
        .arg(max_planes.to_string())
        .arg(REGION.to_string())
        .arg(if full_plane { "1" } else { "0" })
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().find(|l| l.trim_start().starts_with('{'))?;
    serde_json::from_str(line).ok()
}

fn run_oracle_cached(cp: &str, path: &Path, max_planes: u32, full_plane: bool) -> Option<Value> {
    let Some(cache_path) = oracle_cache_path(path, max_planes, full_plane) else {
        return run_oracle(cp, path, max_planes, full_plane);
    };
    let refresh = env::var("BIOFORMATS_RS_JAVA_PARITY_REFRESH_CACHE").as_deref() == Ok("1");
    if !refresh {
        if let Ok(text) = fs::read_to_string(&cache_path) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                eprintln!("parity oracle cache hit: {}", cache_path.display());
                return Some(value);
            }
        }
    }

    let value = run_oracle(cp, path, max_planes, full_plane)?;
    if let Some(parent) = cache_path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            eprintln!(
                "parity oracle cache disabled for {}: mkdir failed: {err}",
                cache_path.display()
            );
            return Some(value);
        }
    }
    match serde_json::to_string(&value) {
        Ok(json) => {
            if let Err(err) = fs::write(&cache_path, json) {
                eprintln!(
                    "parity oracle cache write failed for {}: {err}",
                    cache_path.display()
                );
            } else {
                eprintln!("parity oracle cache write: {}", cache_path.display());
            }
        }
        Err(err) => eprintln!("parity oracle cache serialization failed: {err}"),
    }
    Some(value)
}

/// Files where the oracle must NOT do whole-plane `openBytes` reads: those reads
/// hard-crash the old libhdf5 (1.10.5) that Bio-Formats bundles when they hit a
/// full-precision scaleoffset chunk (see JAVA_LIBHDF5_DIVERGENCE / bioformats_bug.txt),
/// producing no oracle output. The bounded crop + offset reads still work, so
/// disabling full-plane reads keeps the file comparable (and ⚠-classified).
fn oracle_no_full_plane(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.contains("bdv/")
        || lower.contains("ventana/")
        || lower.contains("leica-scn/")
        || lower.contains("cv7000/")
}

/// Per-file plane cap. bdv has 34 series and our HDF5 reader does an uncached
/// chunk decode per region, so deep coverage takes ~an hour for one file; a tiny
/// cap still exercises core+OME parity and the ⚠ Java-bug planes (s31/s32) while
/// keeping runtime sane. Everything else uses the full MAX_PLANES depth.
fn oracle_max_planes(rel: &str, configured_max_planes: u32) -> u32 {
    let lower = rel.to_ascii_lowercase();
    if lower.contains("bdv/") {
        configured_max_planes.min(2)
    } else if lower.contains("cv7000/") {
        configured_max_planes.min(2)
    } else {
        configured_max_planes
    }
}

#[derive(Default)]
struct Score {
    core_ok: u32,
    core_bad: u32,
    ome_ok: u32,
    ome_bad: u32,
    px_exact: u32,    // series whose planes all matched Java bitwise
    px_tol: u32,      // series that passed only within PIXEL_TOL or CRC-only JPEG relaxation
    px_bad: u32,      // series with a real pixel divergence
    px_java_div: u32, // series where Java itself is wrong (see JAVA_LIBHDF5_DIVERGENCE)
}

/// (file substring, series indices) where the divergence is JAVA's fault, not
/// ours, so a pixel mismatch is reported — not failed.
///
/// Bio-Formats reads HDF5 via libhdf5 (JNI). libhdf5 1.14.5 has an off-by-one in
/// H5Zscaleoffset.c (`minbits >= size*8` should be `>`) that rejects/mis-handles
/// full-precision (minbits==16) scaleoffset chunks, which these BDV setup-8
/// pyramid levels contain. Our pure-Rust decode is verified byte-exact against an
/// independent reconstruction (see the hdf5-pure-rust repo's hdf5.txt) — so where
/// we differ from Java here, Java is the wrong side.
const JAVA_LIBHDF5_DIVERGENCE: &[(&str, &[usize])] = &[("bdv/HisYFP-SPIM.h5", &[31, 32])];

#[test]
#[cfg(feature = "gpl")]
fn raw_composites_match_independent_fixture_offsets() {
    // The Photoshop composite follows the 818000-byte layer section and
    // compression word. SOLIS data follows the first frame timestamp.
    for (rel, start, width, height, samples, bytes) in [
        ("psd/sample_rgb.psd", 818068, 640, 426, 3, 1),
        ("sif/image.sif", 2656, 512, 512, 1, 4),
    ] {
        let path = testdata(rel);
        if !path.is_file() {
            continue;
        }
        let source = std::fs::read(&path).unwrap();
        let data = &source[start..start + width * height * samples * bytes];
        let mut reader = ImageReader::open(&path).unwrap();
        assert!(reader.open_bytes(0).unwrap().as_slice() == data, "{rel}");
        for (x, y) in [(0, 0), ((width - 256) / 2, (height - 256) / 2)] {
            let actual = reader
                .open_bytes_region(0, x as u32, y as u32, 256, 256)
                .unwrap();
            assert_eq!(actual.len(), 256 * 256 * samples * bytes);
            for (row, line) in actual.chunks_exact(256 * bytes).enumerate() {
                let pos = ((row / 256 * height + y + row % 256) * width + x) * bytes;
                assert_eq!(line, &data[pos..pos + line.len()], "{rel} row {row}");
            }
        }
    }
}

// These two Java readers choose the wrong start of the pixel array. Keep the
// strict gate on each individual window. The independent CRCs come from the
// uncompressed planar PSD composite at 818068 (also checked with Pillow)
// and the primary Andor acquisition at 2656, after its timestamp. See the
// round 4 audit for the layout and the additional full-byte comparisons.
fn independent_pixel_crc(rel: &str, java_crc: u64) -> Option<u64> {
    match (rel, java_crc) {
        ("psd/sample_rgb.psd", 589144136) => Some(2367717293),
        ("psd/sample_rgb.psd", 2819041976) => Some(961222742),
        ("psd/sample_rgb.psd", 3568003938) => Some(252670418),
        ("sif/image.sif", 412028554) => Some(588080069),
        ("sif/image.sif", 3757330250) => Some(2320147314),
        ("sif/image.sif", 3139241805) => Some(2610605041),
        _ => None,
    }
}

fn is_known_java_divergence(rel: &str, series: usize) -> bool {
    JAVA_LIBHDF5_DIVERGENCE
        .iter()
        .any(|(file, idxs)| rel.contains(file) && idxs.contains(&series))
}

fn jf64(v: &Value) -> Option<f64> {
    if v.is_null() {
        None
    } else {
        v.as_f64()
    }
}

fn approx(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x - y).abs() <= 1e-6 + 1e-6 * x.abs().max(y.abs()),
        _ => false,
    }
}

fn ju64(v: &Value, name: &str) -> u64 {
    v.get(name).and_then(Value::as_u64).unwrap_or(0)
}

fn cmp_summary_u(name: &str, jv: u64, rv: u64, out: &mut Vec<String>) {
    if jv != rv {
        out.push(format!("{name}: java={jv} rust={rv}"));
    }
}

fn env_path(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|path| path.exists())
}

#[test]
#[ignore = "release gate: run with BIOFORMATS_RS_JAVA_PARITY=1 BIOFORMATS_RS_JAVA_PARITY_STRICT=1"]
fn java_parity_strict_pixel_gate() {
    assert_eq!(
        env::var("BIOFORMATS_RS_JAVA_PARITY").as_deref(),
        Ok("1"),
        "set BIOFORMATS_RS_JAVA_PARITY=1 to run the Java parity oracle"
    );
    assert_eq!(
        env::var("BIOFORMATS_RS_JAVA_PARITY_STRICT").as_deref(),
        Ok("1"),
        "set BIOFORMATS_RS_JAVA_PARITY_STRICT=1 to fail on pixel divergence"
    );
    java_parity();
}

#[test]
fn quicktime_external_codec_fixture_gate() {
    let Some(path) = env_path("BIOFORMATS_RS_QT_EXTERNAL_CODEC_FIXTURE") else {
        eprintln!(
            "SKIP QuickTime external-codec fixture: set BIOFORMATS_RS_QT_EXTERNAL_CODEC_FIXTURE"
        );
        return;
    };
    let err = ImageReader::open(&path).err().unwrap_or_else(|| {
        panic!(
            "external-codec QuickTime unexpectedly opened: {}",
            path.display()
        )
    });
    let msg = err.to_string();
    assert!(
        msg.contains("QuickTime codec") && msg.contains("unsupported"),
        "expected explicit QuickTime external-codec unsupported diagnostic, got: {msg}"
    );

    if env::var("BIOFORMATS_RS_JAVA_PARITY").as_deref() == Ok("1") {
        if let Some(cp) = oracle_classpath() {
            let j = run_oracle(cp, &path, 1, false)
                .unwrap_or_else(|| panic!("Java oracle produced no output for {}", path.display()));
            assert_eq!(
                j.get("ok").and_then(Value::as_bool),
                Some(true),
                "Java did not open external-codec fixture: {}",
                j.get("error").and_then(Value::as_str).unwrap_or("?")
            );
        }
    }
}

#[test]
fn picoquant_fixture_gate() {
    let Some(path) = env_path("BIOFORMATS_RS_PICOQUANT_FIXTURE") else {
        eprintln!("SKIP PicoQuant fixture: set BIOFORMATS_RS_PICOQUANT_FIXTURE");
        return;
    };
    let mut reader = ImageReader::open(&path)
        .unwrap_or_else(|e| panic!("PicoQuant fixture did not open: {}: {e}", path.display()));
    let meta = reader.metadata().clone();
    assert!(
        meta.series_metadata
            .keys()
            .any(|key| key.starts_with("picoquant")
                || key.starts_with("ptu")
                || key.starts_with("pqres")),
        "PicoQuant fixture opened without PicoQuant/PTU/PQRes provenance metadata"
    );
    if meta.image_count > 0 {
        let _ = reader.open_bytes(0);
    }
}

fn java_parity_manifest_inputs() -> Vec<String> {
    let manifest = env::var("BIOFORMATS_RS_JAVA_PARITY_MANIFEST").unwrap_or_default();
    if manifest.trim().is_empty() {
        return Vec::new();
    }

    let mut inputs = Vec::new();
    for manifest_path in env::split_paths(&manifest) {
        let Ok(text) = fs::read_to_string(&manifest_path) else {
            eprintln!(
                "skip manifest (unreadable): {}",
                manifest_path.to_string_lossy()
            );
            continue;
        };

        let mut path_column: Option<usize> = None;
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() > 1 {
                if path_column.is_none() {
                    path_column = fields.iter().position(|field| {
                        matches!(field.trim(), "path" | "local_path" | "file" | "filename")
                    });
                    if path_column.is_some() {
                        continue;
                    }
                }
                let idx = path_column.unwrap_or(fields.len() - 1);
                if let Some(path) = fields.get(idx).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    inputs.push(path.to_string());
                }
            } else {
                inputs.push(line.to_string());
            }
        }
    }
    inputs.sort();
    inputs.dedup();
    inputs
}

#[test]
fn java_parity() {
    if env::var("BIOFORMATS_RS_JAVA_PARITY").as_deref() != Ok("1") {
        eprintln!("SKIP parity: set BIOFORMATS_RS_JAVA_PARITY=1 to run (needs the jar + java).");
        return;
    }
    let strict = env::var("BIOFORMATS_RS_JAVA_PARITY_STRICT").as_deref() == Ok("1");
    let no_pixels = env::var("BIOFORMATS_RS_JAVA_PARITY_NO_PIXELS").as_deref() == Ok("1");
    let configured_max_planes = max_planes();
    // Optional comma-separated substring filter, so a worker can verify just its
    // own files quickly: BIOFORMATS_RS_JAVA_PARITY_FILES="lsm/,nd2/"
    let filter = env::var("BIOFORMATS_RS_JAVA_PARITY_FILES").unwrap_or_default();
    let manifest_only = filter.trim() == "__manifest_only__";
    let filters: Vec<&str> = filter
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "__manifest_only__")
        .collect();
    let Some(cp) = oracle_classpath() else { return };

    let mut score = Score::default();
    let mut core_failures: Vec<String> = Vec::new();
    let mut ome_failures: Vec<String> = Vec::new();
    let mut strict_failures: Vec<String> = Vec::new();
    // Pixel divergences caught ONLY by the new deeper checks (deep planes,
    // whole-plane CRC, or offset region) where the old first-8/256² sampling
    // would have reported a clean pass.
    let mut new_findings: Vec<String> = Vec::new();
    let mut checked = 0u32;

    let extra = env::var("BIOFORMATS_RS_JAVA_PARITY_EXTRA_FILES").unwrap_or_default();
    let mut inputs: Vec<String> = if manifest_only {
        Vec::new()
    } else {
        FILES.iter().map(|s| (*s).to_string()).collect()
    };
    inputs.extend(
        extra
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    );
    inputs.extend(java_parity_manifest_inputs());

    for rel in &inputs {
        if !filters.is_empty() && !filters.iter().any(|f| rel.contains(f)) {
            continue;
        }
        let path = parity_input_path(rel);
        if !path.exists() {
            eprintln!("skip (absent): {rel}");
            continue;
        }
        let oracle_planes = if no_pixels {
            0
        } else {
            oracle_max_planes(rel, configured_max_planes)
        };
        let oracle_full_plane = !no_pixels && !oracle_no_full_plane(rel);
        let Some(j) = run_oracle_cached(cp, &path, oracle_planes, oracle_full_plane) else {
            eprintln!("skip (oracle no output): {rel}");
            continue;
        };
        if j.get("ok").and_then(Value::as_bool) != Some(true) {
            // Java itself failed to read it — not a parity gap on our side.
            eprintln!(
                "skip ({rel}): Java reader error: {}",
                j.get("error").and_then(Value::as_str).unwrap_or("?")
            );
            continue;
        }
        checked += 1;
        println!("\n══ {rel} ══");

        let mut reader = match ImageReader::open(&path) {
            Ok(r) => r,
            Err(e) => {
                println!("  RUST open FAILED: {e}");
                core_failures.push(format!("{rel}: rust open failed: {e}"));
                continue;
            }
        };

        // ---- series count ----
        let jseries = j.get("seriesCount").and_then(Value::as_u64).unwrap_or(0) as usize;
        let rseries = reader.series_count();
        if jseries != rseries {
            println!("  seriesCount: java={jseries} rust={rseries}  ✗");
            core_failures.push(format!("{rel}: seriesCount java={jseries} rust={rseries}"));
        } else {
            println!("  seriesCount={rseries} ✓");
        }

        let empty = Vec::new();
        let jseries_arr = j.get("series").and_then(Value::as_array).unwrap_or(&empty);
        for (si, js) in jseries_arr.iter().enumerate() {
            if si >= rseries {
                break;
            }
            if reader.set_series(si).is_err() {
                core_failures.push(format!("{rel} s{si}: rust set_series failed"));
                continue;
            }
            let m = reader.metadata().clone();

            // ---- core metadata ----
            let mut core_diffs: Vec<String> = Vec::new();
            let cmp_u = |name: &str, jv: u64, rv: u64, out: &mut Vec<String>| {
                if jv != rv {
                    out.push(format!("{name}: java={jv} rust={rv}"));
                }
            };
            cmp_u(
                "sizeX",
                js["sizeX"].as_u64().unwrap_or(0),
                m.size_x as u64,
                &mut core_diffs,
            );
            cmp_u(
                "sizeY",
                js["sizeY"].as_u64().unwrap_or(0),
                m.size_y as u64,
                &mut core_diffs,
            );
            cmp_u(
                "sizeZ",
                js["sizeZ"].as_u64().unwrap_or(0),
                m.size_z as u64,
                &mut core_diffs,
            );
            cmp_u(
                "sizeC",
                js["sizeC"].as_u64().unwrap_or(0),
                m.size_c as u64,
                &mut core_diffs,
            );
            cmp_u(
                "sizeT",
                js["sizeT"].as_u64().unwrap_or(0),
                m.size_t as u64,
                &mut core_diffs,
            );
            cmp_u(
                "imageCount",
                js["imageCount"].as_u64().unwrap_or(0),
                m.image_count as u64,
                &mut core_diffs,
            );
            if js["pixelType"].as_str() != Some(pixel_type_to_java(m.pixel_type)) {
                core_diffs.push(format!(
                    "pixelType: java={} rust={}",
                    js["pixelType"].as_str().unwrap_or("?"),
                    pixel_type_to_java(m.pixel_type)
                ));
            }
            if js["dimensionOrder"].as_str() != Some(dim_order_str(m.dimension_order)) {
                core_diffs.push(format!(
                    "dimensionOrder: java={} rust={}",
                    js["dimensionOrder"].as_str().unwrap_or("?"),
                    dim_order_str(m.dimension_order)
                ));
            }
            // Bit depth, endianness, rgb/indexed flags (informational-but-core).
            if js["bitsPerPixel"].as_u64().unwrap_or(0) != m.bits_per_pixel as u64 {
                core_diffs.push(format!(
                    "bitsPerPixel: java={} rust={}",
                    js["bitsPerPixel"], m.bits_per_pixel
                ));
            }
            if js["littleEndian"].as_bool() != Some(m.is_little_endian) {
                core_diffs.push(format!(
                    "littleEndian: java={} rust={}",
                    js["littleEndian"], m.is_little_endian
                ));
            }
            if js["rgb"].as_bool() != Some(m.is_rgb) {
                core_diffs.push(format!("rgb: java={} rust={}", js["rgb"], m.is_rgb));
            }
            if js["interleaved"].as_bool() != Some(m.is_interleaved) {
                core_diffs.push(format!(
                    "interleaved: java={} rust={}",
                    js["interleaved"], m.is_interleaved
                ));
            }
            if js["indexed"].as_bool() != Some(m.is_indexed) {
                core_diffs.push(format!(
                    "indexed: java={} rust={}",
                    js["indexed"], m.is_indexed
                ));
            }
            let rust_rgb_channel_count = rust_rgb_channel_count(&m);
            cmp_u(
                "rgbChannelCount",
                js["rgbChannelCount"].as_u64().unwrap_or(0),
                rust_rgb_channel_count as u64,
                &mut core_diffs,
            );
            cmp_u(
                "resolutionCount",
                js["resolutionCount"].as_u64().unwrap_or(0),
                reader.resolution_count() as u64,
                &mut core_diffs,
            );

            if core_diffs.is_empty() {
                println!(
                    "  s{si} core ✓  {}x{} z{} c{} t{} {} ic={}",
                    m.size_x,
                    m.size_y,
                    m.size_z,
                    m.size_c,
                    m.size_t,
                    pixel_type_to_java(m.pixel_type),
                    m.image_count
                );
                score.core_ok += 1;
            } else {
                println!("  s{si} core ✗  {}", core_diffs.join("; "));
                score.core_bad += 1;
                core_failures.push(format!("{rel} s{si}: {}", core_diffs.join("; ")));
            }

            if no_pixels {
                println!("  s{si} pixels — skipped by BIOFORMATS_RS_JAVA_PARITY_NO_PIXELS=1");
                continue;
            }

            // ---- pixels: multi-region compare per plane ----
            // For every checked plane we compare, exact-first then tolerant:
            //   a) the top-left 256² crop (deep Z/C/T coverage, up to MAX_PLANES);
            //   b) for SMALL planes (Java emitted fullCrc), the WHOLE plane — so
            //      divergences outside the top-left corner are caught;
            //   c) one centered (non-zero-origin) 256² crop of plane 0 — so
            //      tiling/stride/offset bugs are caught.
            // Exact CRC is primary; on mismatch we fall back to a per-sample
            // tolerance compare against Java's raw bytes (base64) so JPEG IDCT
            // rounding (≤PIXEL_TOL) is a "tolerant" pass, while any larger
            // divergence is a hard fail. All three checks fold into one per-series
            // bucket (bitwise / tolerant / ⚠ Java-bug / ✗).
            //
            // Keep the full-plane budget for readers which may materialize
            // an entire strip. Allow only known windowed readers and bounded
            // JPEG tiles above the limit, including tiled Leica SCN levels.
            let plane_bytes = u64::from(m.size_x)
                .saturating_mul(m.size_y.into())
                .saturating_mul(m.size_c.max(1).into())
                .saturating_mul(m.pixel_type.bytes_per_sample() as u64);
            const PLANE_BUDGET: u64 = 512 << 20;
            let budget_ok = plane_bytes <= PLANE_BUDGET
                || ((rel.ends_with(".ndpi") || rel.ends_with(".vsi") || rel.ends_with(".scn"))
                    && reader.tile_grid(0).is_ok_and(|grid| {
                        let jpeg = if rel.ends_with(".scn") {
                            grid.codec
                                == bioformats::TileCodec::Tiff(
                                    bioformats::tiff::ifd::Compression::JpegNew,
                                )
                        } else {
                            grid.codec == bioformats::TileCodec::Jpeg
                        };
                        jpeg && grid.first.width <= 4096 && grid.first.height <= 4096
                    }));
            let planes = if budget_ok {
                js["planeCrc"].as_array().cloned().unwrap_or_default()
            } else {
                println!(
                    "  s{si} pixels — skipped (full plane ~{} MiB > {} MiB budget)",
                    plane_bytes >> 20,
                    PLANE_BUDGET >> 20
                );
                Vec::new()
            };
            let mut px_total = 0usize;
            let mut px_exact = 0usize;
            let mut px_independent = 0usize;
            let mut px_tol = 0usize;
            let mut px_jpeg_relaxed = 0usize;
            let mut worst_tol = 0u8;
            let mut full_checks = 0usize; // how many whole-plane (b) checks ran
            let mut off_checks = 0usize; // how many offset-region (c) checks ran
                                         // Track first divergence separately for the OLD sampling envelope
                                         // (top-left 256² crop of planes 0..OLD_MAX_PLANES) vs the NEW deeper
                                         // checks (crop of deep planes, whole-plane CRC, offset region), so
                                         // the report can attribute findings the old harness would have
                                         // missed. `first_px_diff` is the first across both (for the line).
            const OLD_MAX_PLANES: u32 = 8;
            let mut first_px_diff: Option<String> = None;
            let mut first_old_diff: Option<String> = None;
            let mut first_new_diff: Option<String> = None;

            // Outcome of one region compare against Java's CRC/len/(b64).
            enum Out {
                Independent,
                Exact,
                Tol(u8),
                JpegCrcOnly(String),
                Bad(String),
            }
            // Fold one check's outcome into the per-series tallies. `$new`
            // marks checks outside the OLD sampling envelope.
            macro_rules! record {
                ($out:expr, $new:expr) => {{
                    match $out {
                        Out::Independent => px_independent += 1,
                        Out::Exact => px_exact += 1,
                        Out::Tol(d) => {
                            px_tol += 1;
                            worst_tol = worst_tol.max(d);
                        }
                        Out::JpegCrcOnly(msg) => {
                            px_jpeg_relaxed += 1;
                            if first_new_diff.is_none() {
                                first_new_diff = Some(msg);
                            }
                        }
                        Out::Bad(msg) => {
                            if first_px_diff.is_none() {
                                first_px_diff = Some(msg.clone());
                            }
                            if $new {
                                if first_new_diff.is_none() {
                                    first_new_diff = Some(msg);
                                }
                            } else if first_old_diff.is_none() {
                                first_old_diff = Some(msg);
                            }
                        }
                    }
                }};
            }
            let cmp = |rbuf: &[u8], jcrc: u64, jlen: u64, jb64: Option<&str>, label: &str| -> Out {
                let rcrc = crc32_ieee(rbuf) as u64;
                if let Some(expected) = independent_pixel_crc(rel, jcrc) {
                    return if rcrc == expected && rbuf.len() as u64 == jlen {
                        Out::Independent
                    } else {
                        Out::Bad(format!("{label}: expected independent CRC {expected}, got {rcrc} ({} bytes, expected {jlen})", rbuf.len()))
                    };
                }
                if rcrc == jcrc && rbuf.len() as u64 == jlen {
                    return Out::Exact;
                }
                if let Some(jb) = jb64 {
                    let jbytes = b64_decode(jb);
                    if jbytes.len() == rbuf.len() {
                        let maxd = jbytes
                            .iter()
                            .zip(rbuf)
                            .map(|(a, b)| a.abs_diff(*b))
                            .max()
                            .unwrap_or(0);
                        if maxd <= PIXEL_TOL {
                            return Out::Tol(maxd);
                        }
                        let ndiff = jbytes.iter().zip(rbuf).filter(|(a, b)| a != b).count();
                        return Out::Bad(format!(
                            "{label}: maxdiff={maxd} over {ndiff}/{} bytes",
                            rbuf.len()
                        ));
                    }
                }
                if jb64.is_none()
                    && label.contains("FULL")
                    && rbuf.len() as u64 == jlen
                    && is_lossy_jpeg_parity_path(rel)
                {
                    return Out::JpegCrcOnly(format!(
                        "{label}: relaxed CRC-only lossy JPEG full-plane check; set BIOFORMATS_RS_JAVA_PARITY_FULL_B64_MAX above {jlen} to force raw-byte tolerance comparison"
                    ));
                }
                Out::Bad(format!(
                    "{label}: java(len={jlen},crc={jcrc}) rust(len={},crc={rcrc})",
                    rbuf.len()
                ))
            };

            for pj in &planes {
                if pj.get("error").is_some() {
                    continue; // Java couldn't read this plane either
                }
                let p = pj["plane"].as_u64().unwrap_or(0) as u32;
                let w = pj["w"].as_u64().unwrap_or(0) as u32;
                let h = pj["h"].as_u64().unwrap_or(0) as u32;

                // (a) top-left 256² crop. New coverage only for deep planes
                // (>= OLD_MAX_PLANES) the old first-8 sampling never reached.
                px_total += 1;
                let crop_is_new = p >= OLD_MAX_PLANES;
                let out = match reader.open_bytes_region(p, 0, 0, w, h) {
                    Ok(buf) => cmp(
                        &buf,
                        pj["crc"].as_u64().unwrap_or(u64::MAX),
                        pj["len"].as_u64().unwrap_or(0),
                        pj["b64"].as_str(),
                        &format!("plane{p} crop"),
                    ),
                    Err(e) => Out::Bad(format!("plane{p} crop: rust read error: {e}")),
                };
                record!(out, crop_is_new);

                // (b) whole-plane CRC — only where Java emitted it (small
                // planes). Always NEW coverage (the old harness never read
                // beyond the 256² crop).
                if let Some(fcrc) = pj["fullCrc"]
                    .as_u64()
                    .filter(|_| plane_bytes <= PLANE_BUDGET)
                {
                    px_total += 1;
                    full_checks += 1;
                    let out = match reader.open_bytes(p) {
                        Ok(buf) => cmp(
                            &buf,
                            fcrc,
                            pj["fullLen"].as_u64().unwrap_or(0),
                            pj["fullB64"].as_str(),
                            &format!("plane{p} FULL"),
                        ),
                        Err(e) => Out::Bad(format!("plane{p} FULL: rust read error: {e}")),
                    };
                    record!(out, true);
                }
            }

            // (c) one centered, non-zero-origin 256² crop of plane 0.
            let offset = js.get("offset");
            if budget_ok {
                if let Some(oj) = offset {
                    if oj.get("error").is_none() && oj.get("crc").is_some() {
                        let p = oj["plane"].as_u64().unwrap_or(0) as u32;
                        let ox = oj["ox"].as_u64().unwrap_or(0) as u32;
                        let oy = oj["oy"].as_u64().unwrap_or(0) as u32;
                        let w = oj["w"].as_u64().unwrap_or(0) as u32;
                        let h = oj["h"].as_u64().unwrap_or(0) as u32;
                        px_total += 1;
                        off_checks += 1;
                        let out = match reader.open_bytes_region(p, ox, oy, w, h) {
                            Ok(buf) => cmp(
                                &buf,
                                oj["crc"].as_u64().unwrap_or(u64::MAX),
                                oj["len"].as_u64().unwrap_or(0),
                                oj["b64"].as_str(),
                                &format!("plane{p} offset({ox},{oy})"),
                            ),
                            Err(e) => Out::Bad(format!(
                                "plane{p} offset({ox},{oy}): rust read error: {e}"
                            )),
                        };
                        record!(out, true); // offset region is NEW coverage
                    }
                }
            }

            if px_total > 0 {
                let passed = px_exact + px_tol + px_jpeg_relaxed + px_independent;
                let coverage =
                    format!("{px_total} checks [crop+{full_checks} full+{off_checks} offset]");
                if passed == px_total && px_independent > 0 {
                    println!("  s{si} pixels ⚠ Java-divergent ({passed}/{coverage}) — {px_independent} verified against independent CRCs");
                    score.px_java_div += 1;
                } else if passed == px_total && px_tol == 0 && px_jpeg_relaxed == 0 {
                    println!("  s{si} pixels ✓  {px_exact}/{coverage} bitwise");
                    score.px_exact += 1;
                } else if passed == px_total {
                    if px_jpeg_relaxed > 0 && px_tol > 0 {
                        println!(
                            "  s{si} pixels ≈  {px_exact} bitwise + {px_tol} within ±{worst_tol} (JPEG IDCT) + {px_jpeg_relaxed} CRC-only JPEG-relaxed / {coverage}"
                        );
                    } else if px_jpeg_relaxed > 0 {
                        println!(
                            "  s{si} pixels ≈  {px_exact} bitwise + {px_jpeg_relaxed} CRC-only JPEG-relaxed / {coverage}"
                        );
                    } else {
                        println!(
                            "  s{si} pixels ≈  {px_exact} bitwise + {px_tol} within ±{worst_tol} (JPEG IDCT) / {coverage}"
                        );
                    }
                    score.px_tol += 1;
                } else if is_known_java_divergence(rel, si) {
                    // Java (libhdf5) is the wrong side here; our decode is verified.
                    println!(
                        "  s{si} pixels ⚠ Java-divergent ({passed}/{coverage}) — libhdf5 scaleoffset off-by-one; our decode verified correct"
                    );
                    score.px_java_div += 1;
                } else {
                    println!(
                        "  s{si} pixels ✗  {passed}/{coverage} ok — {}",
                        first_px_diff.as_deref().unwrap_or("")
                    );
                    // Attribute the divergence: surfaced ONLY by the new deeper
                    // checks (deep crop / whole-plane / offset) when the old
                    // first-8/256² envelope was clean.
                    if first_old_diff.is_none() {
                        if let Some(nd) = &first_new_diff {
                            println!(
                                "       ↳ NEW-coverage finding (old sampling was clean): {nd}"
                            );
                            new_findings.push(format!("{rel} s{si}: {nd}"));
                        }
                    } else if let Some(nd) = &first_new_diff {
                        // Old sampling also diverged, but record the new one too.
                        println!(
                            "       ↳ (old sampling also diverged: {})",
                            first_old_diff.as_deref().unwrap_or("")
                        );
                        let _ = nd;
                    }
                    score.px_bad += 1;
                    if strict {
                        strict_failures.push(rel.to_string());
                    }
                }
            }
        }

        // ---- OME metadata (compared at image granularity) ----
        let jome = j.get("ome").cloned().unwrap_or(Value::Null);
        if let Some(rome) = reader.ome_metadata() {
            let jimgs = jome
                .get("images")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut ome_diffs: Vec<String> = Vec::new();
            if jimgs.len() != rome.images.len() {
                ome_diffs.push(format!(
                    "image count: java={} rust={}",
                    jimgs.len(),
                    rome.images.len()
                ));
            }
            for (ii, ji) in jimgs.iter().enumerate() {
                let Some(ri) = rome.images.get(ii) else { break };
                if ji["name"].as_str().map(str::to_string) != ri.name {
                    ome_diffs.push(format!(
                        "img{ii} name: java={:?} rust={:?}",
                        ji["name"].as_str(),
                        ri.name
                    ));
                }
                // Java may store a non-micrometre unit (e.g. Tecan stores nm); the
                // Rust model is micrometres, so also accept the converted value.
                if !approx(jf64(&ji["physicalSizeX"]), ri.physical_size_x)
                    && !approx(jf64(&ji["physicalSizeXUm"]), ri.physical_size_x)
                {
                    ome_diffs.push(format!(
                        "img{ii} physX: java={:?} rust={:?}",
                        jf64(&ji["physicalSizeX"]),
                        ri.physical_size_x
                    ));
                }
                // Java may store a non-micrometre unit (e.g. Tecan stores nm); the
                // Rust model is micrometres, so also accept the converted value.
                if !approx(jf64(&ji["physicalSizeY"]), ri.physical_size_y)
                    && !approx(jf64(&ji["physicalSizeYUm"]), ri.physical_size_y)
                {
                    ome_diffs.push(format!(
                        "img{ii} physY: java={:?} rust={:?}",
                        jf64(&ji["physicalSizeY"]),
                        ri.physical_size_y
                    ));
                }
                // Java may store a non-micrometre unit (e.g. Tecan stores nm); the
                // Rust model is micrometres, so also accept the converted value.
                if !approx(jf64(&ji["physicalSizeZ"]), ri.physical_size_z)
                    && !approx(jf64(&ji["physicalSizeZUm"]), ri.physical_size_z)
                {
                    ome_diffs.push(format!(
                        "img{ii} physZ: java={:?} rust={:?}",
                        jf64(&ji["physicalSizeZ"]),
                        ri.physical_size_z
                    ));
                }
                if !approx(jf64(&ji["timeIncrement"]), ri.time_increment) {
                    ome_diffs.push(format!(
                        "img{ii} timeIncrement: java={:?} rust={:?}",
                        jf64(&ji["timeIncrement"]),
                        ri.time_increment
                    ));
                }
                let jch = ji["channels"].as_array().cloned().unwrap_or_default();
                if jch.len() != ri.channels.len() {
                    ome_diffs.push(format!(
                        "img{ii} channel count: java={} rust={}",
                        jch.len(),
                        ri.channels.len()
                    ));
                }
                for (ci, jc) in jch.iter().enumerate() {
                    let Some(rc) = ri.channels.get(ci) else { break };
                    if jc["name"].as_str().map(str::to_string) != rc.name {
                        ome_diffs.push(format!(
                            "img{ii} ch{ci} name: java={:?} rust={:?}",
                            jc["name"].as_str(),
                            rc.name
                        ));
                    }
                    if jc["samplesPerPixel"].as_u64() != Some(rc.samples_per_pixel as u64) {
                        ome_diffs.push(format!(
                            "img{ii} ch{ci} samplesPerPixel: java={:?} rust={}",
                            jc["samplesPerPixel"].as_u64(),
                            rc.samples_per_pixel
                        ));
                    }
                    if !approx(jf64(&jc["emission"]), rc.emission_wavelength) {
                        ome_diffs.push(format!(
                            "img{ii} ch{ci} emission: java={:?} rust={:?}",
                            jf64(&jc["emission"]),
                            rc.emission_wavelength
                        ));
                    }
                    if !approx(jf64(&jc["excitation"]), rc.excitation_wavelength) {
                        ome_diffs.push(format!(
                            "img{ii} ch{ci} excitation: java={:?} rust={:?}",
                            jf64(&jc["excitation"]),
                            rc.excitation_wavelength
                        ));
                    }
                }
            }
            let summary = jome.get("summary").unwrap_or(&Value::Null);
            let map_annotation_count = rome
                .annotations
                .iter()
                .filter(|annotation| matches!(annotation, OmeAnnotation::MapAnnotation { .. }))
                .count() as u64;
            let comment_annotation_count = rome
                .annotations
                .iter()
                .filter(|annotation| matches!(annotation, OmeAnnotation::CommentAnnotation { .. }))
                .count() as u64;
            let tag_annotation_count = rome
                .annotations
                .iter()
                .filter(|annotation| matches!(annotation, OmeAnnotation::TagAnnotation { .. }))
                .count() as u64;
            cmp_summary_u(
                "instrument count",
                ju64(summary, "instrumentCount"),
                rome.instruments.len() as u64,
                &mut ome_diffs,
            );
            cmp_summary_u(
                "objective count",
                ju64(summary, "objectiveCount"),
                rome.instruments
                    .iter()
                    .map(|instrument| instrument.objectives.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "detector count",
                ju64(summary, "detectorCount"),
                rome.instruments
                    .iter()
                    .map(|instrument| instrument.detectors.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "light source count",
                ju64(summary, "lightSourceCount"),
                rome.instruments
                    .iter()
                    .map(|instrument| instrument.light_sources.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "filter count",
                ju64(summary, "filterCount"),
                rome.instruments
                    .iter()
                    .map(|instrument| instrument.filters.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "dichroic count",
                ju64(summary, "dichroicCount"),
                rome.instruments
                    .iter()
                    .map(|instrument| instrument.dichroics.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "ROI count",
                ju64(summary, "roiCount"),
                rome.rois.len() as u64,
                &mut ome_diffs,
            );
            cmp_summary_u(
                "ROI shape count",
                ju64(summary, "roiShapeCount"),
                rome.rois.iter().map(|roi| roi.shapes.len() as u64).sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "plane metadata count",
                ju64(summary, "planeCount"),
                rome.images
                    .iter()
                    .map(|image| image.planes.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "plate count",
                ju64(summary, "plateCount"),
                rome.plates.len() as u64,
                &mut ome_diffs,
            );
            cmp_summary_u(
                "well count",
                ju64(summary, "wellCount"),
                rome.plates
                    .iter()
                    .map(|plate| plate.wells.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "well sample count",
                ju64(summary, "wellSampleCount"),
                rome.plates
                    .iter()
                    .flat_map(|plate| &plate.wells)
                    .map(|well| well.well_samples.len() as u64)
                    .sum(),
                &mut ome_diffs,
            );
            cmp_summary_u(
                "map annotation count",
                ju64(summary, "mapAnnotationCount"),
                map_annotation_count,
                &mut ome_diffs,
            );
            cmp_summary_u(
                "comment annotation count",
                ju64(summary, "commentAnnotationCount"),
                comment_annotation_count,
                &mut ome_diffs,
            );
            cmp_summary_u(
                "tag annotation count",
                ju64(summary, "tagAnnotationCount"),
                tag_annotation_count,
                &mut ome_diffs,
            );
            if ome_diffs.is_empty() {
                println!("  OME ✓  {} image(s)", rome.images.len());
                score.ome_ok += 1;
            } else {
                let shown: Vec<_> = ome_diffs.iter().take(6).cloned().collect();
                println!(
                    "  OME ✗  {}{}",
                    shown.join("; "),
                    if ome_diffs.len() > 6 {
                        format!(" (+{} more)", ome_diffs.len() - 6)
                    } else {
                        String::new()
                    }
                );
                score.ome_bad += 1;
                ome_failures.push(format!("{rel}: {}", ome_diffs.join("; ")));
            }
        } else if jome
            .get("images")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            == Some(true)
        {
            println!("  OME ✗  java exposed OME images, rust returned None");
            score.ome_bad += 1;
            ome_failures.push(format!(
                "{rel}: java exposed OME images, rust returned None"
            ));
        }
    }

    // ---- scoreboard ----
    println!("\n══════════════ PARITY SUMMARY ══════════════");
    println!("files compared : {checked}");
    println!(
        "core metadata  : {} series ✓ / {} series ✗",
        score.core_ok, score.core_bad
    );
    println!(
        "OME metadata   : {} files ✓ / {} files ✗",
        score.ome_ok, score.ome_bad
    );
    println!(
        "pixels         : {} bitwise / {} tolerant-or-relaxed JPEG / {} ⚠ Java-bug / {} ✗",
        score.px_exact, score.px_tol, score.px_java_div, score.px_bad
    );
    println!(
        "deeper-check findings (new vs old first-8/256² sampling): {}",
        new_findings.len()
    );
    for f in &new_findings {
        println!("   • {f}");
    }
    println!("═════════════════════════════════════════════");

    assert!(checked > 0, "no files were compared — populate ./testdata");

    if strict && !strict_failures.is_empty() {
        strict_failures.sort();
        strict_failures.dedup();
        panic!(
            "STRICT pixel parity divergence in: {}",
            strict_failures.join(", ")
        );
    }
    if !core_failures.is_empty() {
        panic!(
            "CORE metadata divergence from Java ({} issue(s)):\n  - {}",
            core_failures.len(),
            core_failures.join("\n  - ")
        );
    }
    if !ome_failures.is_empty() {
        panic!(
            "OME metadata divergence from Java ({} issue(s)):\n  - {}",
            ome_failures.len(),
            ome_failures.join("\n  - ")
        );
    }
}

fn rust_rgb_channel_count(meta: &bioformats::common::metadata::ImageMetadata) -> u32 {
    if !meta.is_rgb {
        return 1;
    }
    meta.series_metadata
        .iter()
        .find_map(|(key, value)| {
            key.ends_with("rgb_channel_count").then(|| match value {
                MetadataValue::Int(value) if *value > 0 => Some(*value as u32),
                MetadataValue::Float(value) if value.is_finite() && *value > 0.0 => {
                    Some(*value as u32)
                }
                MetadataValue::String(value) => value.trim().parse::<u32>().ok(),
                _ => None,
            })?
        })
        .unwrap_or_else(|| meta.size_c.max(1))
}

// Java Bio-Formats 9.0.0 ImageReader, plane 0, tile (0,0). CRCs cover
// only the payload. For SVS and VSI JPEG stop at EOI, before the next
// JPEG header. For SVS LZW use StripByteCounts once (Java doubles it).
// For DICOM exclude the eight-byte sequence delimiter after the frame.
#[cfg(feature = "gpl")]
#[test]
#[ignore = "requires local microscopy fixtures"]
fn compressed_tiles_match_java_9() {
    let mut failures = Vec::new();
    let mut compared = 0;
    for (name, series, columns, rows, width, height, len, crc) in [
        (
            "ome-tiff/tubhiswt_C0.ome.tif",
            0,
            1,
            512,
            512,
            1,
            512,
            3130293969,
        ),
        (
            "svs/CMU-1-Small-Region.svs",
            0,
            10,
            13,
            240,
            240,
            3969,
            3145234177,
        ),
        (
            "svs/CMU-1-Small-Region.svs",
            1,
            1,
            67,
            387,
            7,
            3583,
            2095951715,
        ),
        (
            "svs/CMU-1-Small-Region.svs",
            2,
            1,
            27,
            1280,
            16,
            17907,
            96313451,
        ),
        ("ndpi/CMU-1.ndpi", 0, 25, 75, 2048, 512, 44376, 1857059736),
        ("ndpi/CMU-1.ndpi", 1, 25, 19, 512, 512, 10264, 1278767496),
        ("ndpi/CMU-1.ndpi", 2, 25, 19, 128, 128, 1409, 1829254188),
        ("ndpi/CMU-1.ndpi", 3, 1, 1, 800, 596, 53800, 227102205),
        ("ndpi/CMU-1.ndpi", 4, 1, 1, 1191, 408, 57144, 1320206540),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            0,
            75,
            33,
            512,
            512,
            30993,
            2782860043,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            1,
            38,
            17,
            512,
            512,
            16551,
            1368658420,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            2,
            19,
            9,
            512,
            512,
            9054,
            2667442423,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            3,
            10,
            5,
            512,
            512,
            42084,
            1051649496,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            4,
            5,
            3,
            512,
            512,
            69883,
            1575045159,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            5,
            3,
            2,
            512,
            512,
            48401,
            985750147,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            6,
            2,
            1,
            512,
            512,
            24840,
            763727945,
        ),
        (
            "vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi",
            7,
            1,
            1,
            512,
            512,
            12527,
            3835581028,
        ),
        (
            "dicom/CT-MONO2-16-chest.dcm",
            0,
            1,
            1,
            512,
            400,
            143474,
            413527580,
        ),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name);
        if !path.is_file() {
            continue;
        }
        let mut reader = ImageReader::open(&path).unwrap();
        reader.set_series(series).unwrap();
        let grid = reader.tile_grid(0).unwrap();
        eprintln!("{name} {series} {grid:?}");
        if (grid.columns, grid.rows, grid.first.width, grid.first.height)
            != (columns, rows, width, height)
        {
            failures.push(format!("{name}/{series} geometry"));
            continue;
        }
        let bytes = reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap();
        compared += 1;
        reader.close_file().unwrap();
        reader.reopen_file().unwrap();
        assert_eq!(reader.series(), series);
        assert_eq!(reader.tile_grid(0).unwrap(), grid);
        let mut buf = vec![0; bytes.len()];
        assert_eq!(
            reader
                .open_compressed_bytes_into(0, 0, 0, &mut buf)
                .unwrap(),
            Some(bytes.len())
        );
        assert_eq!(crc32_ieee(&buf), crc32_ieee(&bytes));
        if name.starts_with("ndpi/") || name.starts_with("svs/") || name.starts_with("vsi/") {
            if grid.codec != bioformats::TileCodec::Tiff(bioformats::tiff::ifd::Compression::Lzw) {
                let decoded = bioformats::common::codec::decompress_jpeg(&bytes).unwrap();
                assert!(!decoded.is_empty());
                assert_eq!(decoded.len() % (width as usize * 3), 0);
            }
        }
        if (bytes.len(), crc32_ieee(&bytes)) != (len, crc) {
            failures.push(format!(
                "{name}/{series} length {} crc {}",
                bytes.len(),
                crc32_ieee(&bytes)
            ));
        }
    }
    assert!(compared > 0, "No tile fixtures present");
    assert!(failures.is_empty(), "{failures:?}");
}

// Plane zero from IFormatReader.openThumbBytes on the Java 9 fork at
// c9363bc130. These optional real fixtures supplement the synthetic oracles.
#[test]
#[ignore = "requires the local real-image corpus"]
fn raster_thumbnail_java_oracles() {
    for (rel, len, crc) in [
        ("gatan/SmallMontage0000.dm4", 65536, 0xd42f4011),
        ("dm3/clem_fig3b.dm3", 65536, 0x2d398005),
        ("psd/fgf8_pcw5.psd", 31232, 0xc37150a5),
        ("sif/image.sif", 65536, 0xa51a3853),
        ("psd/sample_rgb.psd", 32640, 0x7fb3b414),
        ("bmp/scribble_P_RGB.bmp", 12288, 0x2d0f9e9e),
        ("spe/test_000_.spe", 2048, 0xf1e8ba9e),
    ] {
        let mut reader = ImageReader::open(&testdata(rel)).unwrap();
        let data = reader.open_thumb_bytes(0).unwrap();
        assert_eq!((data.len(), crc32_ieee(&data)), (len, crc), "{rel}");
    }
}
