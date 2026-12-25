//! MetaMorph STK format reader (cell biology / live-cell imaging).
//!
//! STK files are TIFF files with Universal Imaging Corporation (UIC) proprietary
//! tags that describe the Z-stack and time-lapse structure:
//!   UIC1Tag = 33628 — per-plane metadata (z-distance, wavelength, etc.)
//!   UIC2Tag = 33629 — z-distances
//!   UIC3Tag = 33630 — wavelengths
//!   UIC4Tag = 33631 — string metadata
//!
//! The number of planes is encoded in UIC1Tag's rational numerator.

use crate::common::io::InputFile as File;
use std::collections::HashMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use crate::common::date_tools;
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;
use crate::tiff::ifd::Ifd;
use crate::tiff::ifd::IfdValue;
use crate::tiff::parser::TiffParser;
use crate::tiff::TiffReader;

#[allow(dead_code)]
const UIC1_TAG: u16 = 33628;
#[allow(dead_code)]
const UIC2_TAG: u16 = 33629;
#[allow(dead_code)]
const UIC3_TAG: u16 = 33630;
#[allow(dead_code)]
const UIC4_TAG: u16 = 33631;

/// Adapter for Java's random-access `in` stream over the UIC tables: the UIC
/// parsers below index absolute file offsets, so this returns a buffer the size
/// of the file in which every byte outside the image data is loaded. The image
/// data (every IFD's strips/tiles, plus the planes a single-IFD STK stores
/// contiguously after the first plane's strips) is never read; that part of the
/// zero-initialised allocation is never touched, so it is not backed by memory.
/// Java only ever seeks to the UIC tables and never reads the pixel data here.
fn read_uic_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    use crate::tiff::ifd::tag;
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path)?;
    let len = file.len()?;
    let mut pixels: Vec<(u64, u64)> = Vec::new();
    if let Ok(mut parser) = TiffParser::new(BufReader::new(File::open(path)?)) {
        if let Ok(ifds) = parser.read_ifds() {
            let ifd_count = ifds.len();
            for (i, ifd) in ifds.iter().enumerate() {
                let (offsets, counts) = if ifd.get(tag::TILE_OFFSETS).is_some() {
                    (
                        ifd.get_vec_u64(tag::TILE_OFFSETS),
                        ifd.get_vec_u64(tag::TILE_BYTE_COUNTS),
                    )
                } else {
                    (
                        ifd.get_vec_u64(tag::STRIP_OFFSETS),
                        ifd.get_vec_u64(tag::STRIP_BYTE_COUNTS),
                    )
                };
                for (o, c) in offsets.iter().zip(counts.iter()) {
                    pixels.push((*o, o.saturating_add(*c)));
                }
                // Single-IFD STK: planes 1.. follow plane 0 contiguously
                // (Java initStandardMetadata rebuilds their strip offsets as
                // `oldOffsets[q] + i * image`).
                let uic2_planes = match ifd.get(UIC2_TAG) {
                    Some(IfdValue::Rational(v)) => v.len() as u64,
                    Some(IfdValue::Long(v)) => v.len() as u64,
                    _ => 0,
                };
                if i == 0
                    && ifd_count == 1
                    && uic2_planes > 1
                    && ifd.get_u32(tag::COMPRESSION).unwrap_or(1) == 1
                {
                    if let Some(&first) = offsets.first() {
                        let height = u64::from(ifd.get_u32(tag::IMAGE_LENGTH).unwrap_or(0));
                        let rows_per_strip =
                            u64::from(ifd.get_u32(tag::ROWS_PER_STRIP).unwrap_or(0)).max(1);
                        let strips_per_image = height.div_ceil(rows_per_strip).max(1) as usize;
                        let plane: u64 = counts.iter().take(strips_per_image).sum();
                        pixels.push((
                            first,
                            first.saturating_add(plane.saturating_mul(uic2_planes)),
                        ));
                    }
                }
            }
        }
    }
    let size = usize::try_from(len)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "file too large"))?;
    let mut data = vec![0u8; size];
    pixels.retain(|(start, end)| start < end && *start < len);
    pixels.sort_unstable();
    let mut pos = 0u64;
    for (start, end) in pixels.into_iter().chain(std::iter::once((len, len))) {
        if start > pos {
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut data[pos as usize..start as usize])?;
        }
        pos = pos.max(end.min(len));
    }
    Ok(data)
}

/// Read the plane count (`mmPlanes`) from the UIC TIFF entries.
///
/// Java `MetamorphReader.java:1337-1342`: `mmPlanes = uic4tagEntry.getValueCount()`
/// (the UIC4 TIFF entry's value *count*), falling back to `ifds.size()`. The
/// previous implementation incorrectly used UIC1Tag's first rational numerator,
/// but UIC1 is a list of (fieldID, value) pairs, so that numerator is a metadata
/// field-ID, not a plane count.
///
/// Here we return the UIC4 entry's `count`, falling back to UIC2's `count`.
/// The final `ifds.size()` fallback is applied by the caller.
fn read_uic_plane_count(data: &[u8]) -> Result<Option<u32>> {
    // Prefer the UIC4 TIFF entry's value count (Java mmPlanes source).
    if let Some((_, _, count)) = read_tag_value_offset(data, UIC4_TAG) {
        if count > 0 {
            return Ok(Some(count));
        }
    }
    // Fall back to the UIC2 entry's value count.
    if let Some((_, _, count)) = read_tag_value_offset(data, UIC2_TAG) {
        if count > 0 {
            return Ok(Some(count));
        }
    }
    Ok(None)
}

/// Dimension info derived from the UIC tags, mirroring Java MetamorphReader.
struct UicDims {
    /// Total plane count (UIC2 length / mmPlanes).
    image_count: u32,
    size_z: u32,
    size_c: u32,
}

/// Read the raw value/offset field of a given IFD tag by walking the IFD
/// entries directly. Needed for UIC2, whose on-disk layout (6 longs per plane)
/// does not match the declared TIFF count, so the generic IFD parser cannot
/// read it correctly.
fn read_tag_value_offset(data: &[u8], tag: u16) -> Option<(bool, u64, u32)> {
    if data.len() < 8 {
        return None;
    }
    let le = match &data[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let rd_u16 = |off: usize| -> u16 {
        if le {
            u16::from_le_bytes([data[off], data[off + 1]])
        } else {
            u16::from_be_bytes([data[off], data[off + 1]])
        }
    };
    let rd_u32 = |off: usize| -> u32 {
        if le {
            u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        } else {
            u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        }
    };
    // Only classic TIFF (magic 42) is handled here; STK is always classic.
    if rd_u16(2) != 42 {
        return None;
    }
    let ifd_offset = rd_u32(4) as usize;
    if ifd_offset + 2 > data.len() {
        return None;
    }
    let n_entries = rd_u16(ifd_offset) as usize;
    let mut pos = ifd_offset + 2;
    for _ in 0..n_entries {
        if pos + 12 > data.len() {
            break;
        }
        let entry_tag = rd_u16(pos);
        let count = rd_u32(pos + 4);
        let value_or_offset = rd_u32(pos + 8) as u64;
        if entry_tag == tag {
            return Some((le, value_or_offset, count));
        }
        pos += 12;
    }
    None
}

/// Parse UIC2 (z-distances + timestamps) and UIC3 (wavelengths) to recover the
/// Z/C/T structure of a single-file STK, following Java MetamorphReader logic.
fn read_uic_dims(data: &[u8], ifd: &Ifd, mm_planes: u32, uic_size_z: u32) -> Option<UicDims> {
    // UIC2: 24 bytes per plane: z-distance (rational, 8B), date (4B), time (4B),
    // mod-date (4B), mod-time (4B). Count non-zero z-distances -> sizeZ.
    let (_le, uic2_offset, _count) = read_tag_value_offset(data, UIC2_TAG)?;
    // Java MetamorphReader.java:1316 seeds sizeZ = 1 before parseUIC2Tags
    // (line 1740) increments it once per non-zero z-distance; parseUIC4Tags and
    // parseUIC1Tags may replace it. `uic_size_z` is that value (read_metamorph_data).
    let mut image_count = mm_planes.max(1);
    {
        let mut z_planes = 0u32;
        let mut off = uic2_offset as usize;
        for _ in 0..mm_planes {
            if off + 8 > data.len() {
                break;
            }
            z_planes += 1;
            off += 24;
        }
        if z_planes > 0 {
            image_count = z_planes;
        }
    }
    let mut size_z = uic_size_z;
    if size_z == 0 {
        size_z = 1;
    }

    // UIC3: one wavelength rational per plane. sizeC = number of unique values
    // (when the TIFF reports a single channel).
    let mut size_c = 1u32;
    if let Some(IfdValue::Rational(waves)) = ifd.get(UIC3_TAG) {
        let mut unique: Vec<f64> = Vec::new();
        for (n, d) in waves {
            let v = if *d != 0 {
                *n as f64 / *d as f64
            } else {
                f64::MAX // Java TiffRational.doubleValue() for a zero denominator
            };
            if !unique.iter().any(|u| (*u - v).abs() < f64::EPSILON) {
                unique.push(v);
            }
        }
        if !unique.is_empty() {
            size_c = unique.len() as u32;
            // Java: if sizeC < imageCount && sizeC > (imageCount - sizeC) &&
            //       imageCount % sizeC != 0 -> sizeC = imageCount.
            if size_c < image_count
                && size_c > image_count.saturating_sub(size_c)
                && image_count % size_c != 0
            {
                size_c = image_count;
            }
        }
    }

    Some(UicDims {
        image_count,
        size_z,
        size_c,
    })
}

/// Read a signed 4-byte int at `off` with the given endianness.
fn rd_i32_at(data: &[u8], off: usize, le: bool) -> Option<i32> {
    if off + 4 > data.len() {
        return None;
    }
    Some(if le {
        i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    } else {
        i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    })
}

/// Read a TIFF rational (num/den i32 pair) at `off`. Returns `Double.MAX_VALUE`
/// when the denominator is zero, matching Java `TiffRational.doubleValue`.
fn read_rational_at(data: &[u8], off: usize, le: bool) -> Option<f64> {
    let num = rd_i32_at(data, off, le)?;
    let den = rd_i32_at(data, off + 4, le)?;
    Some(if den != 0 {
        num as f64 / den as f64
    } else {
        f64::MAX // Java TiffRational.doubleValue() for a zero denominator
    })
}

/// Java `FormatTools.getPhysicalSize*`: a physical size is only emitted when it
/// is strictly positive.
fn physical_size(value: f64) -> Option<f64> {
    if value > 0.0 {
        Some(value)
    } else {
        None
    }
}

/// Parse the UIC1 X/Y calibration rationals (field IDs 4/5) and the first UIC2
/// z-distance, returning the physical pixel sizes in µm. Mirrors Java
/// MetamorphReader's XCalibration/YCalibration handling and `stepSize =
/// zDistances[0]`.
fn read_metamorph_physical_sizes(path: &Path) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Ok(data) = read_uic_bytes(path) else {
        return (None, None, None);
    };
    let mut phys_x = None;
    let mut phys_y = None;
    if let Some((le, uic1_offset, count)) = read_tag_value_offset(&data, UIC1_TAG) {
        let mut off = uic1_offset as usize;
        for _ in 0..count {
            let (Some(id), Some(val_or_offset)) =
                (rd_i32_at(&data, off, le), rd_i32_at(&data, off + 4, le))
            else {
                break;
            };
            let val_off = val_or_offset as u32 as usize;
            match id {
                4 => phys_x = read_rational_at(&data, val_off, le).and_then(physical_size),
                5 => phys_y = read_rational_at(&data, val_off, le).and_then(physical_size),
                _ => {}
            }
            off += 8;
        }
    }
    // physicalSizeZ comes from the first UIC2 z-distance (Java stepSize).
    let phys_z = read_tag_value_offset(&data, UIC2_TAG)
        .and_then(|(le, uic2_offset, _)| read_rational_at(&data, uic2_offset as usize, le))
        .and_then(physical_size);
    (phys_x, phys_y, phys_z)
}

/// Per-file data fields extracted from the UIC1/UIC2/UIC4 proprietary tables,
/// mirroring the instance fields Java `MetamorphReader` carries. These describe
/// the acquisition (camera/stage/timing) for a single STK file.
#[derive(Default, Clone)]
struct MetamorphData {
    /// Display name (UIC1 field 7; Java `imageName`).
    image_name: Option<String>,
    /// Acquisition date/time string (UIC1 field 17 `LastSavedTime`; Java
    /// `imageCreationDate`).
    image_creation_date: Option<String>,
    /// Camera binning, e.g. `"2x2"` (UIC1 field 46 `CameraBin`; Java `binning`).
    binning: Option<String>,
    /// Per-plane stage X positions in reference-frame units (UIC1/UIC4 field 28;
    /// Java `stageX`).
    stage_x: Vec<f64>,
    /// Per-plane stage Y positions (UIC1/UIC4 field 28; Java `stageY`).
    stage_y: Vec<f64>,
    /// Per-plane absolute Z positions accumulated into stage Z (UIC1 field 40 /
    /// UIC4 field 40 `AbsoluteZ`; Java `zDistances`/`zStart` feed planePositionZ).
    /// We store the raw per-plane absolute-Z list here.
    absolute_z: Vec<f64>,
    /// Per-plane stage labels (UIC4 field 37 `readStageLabels`; Java
    /// `stageLabels`).
    stage_labels: Vec<String>,
    /// Per-plane z-distances (UIC2; Java `zDistances`).
    z_distances: Vec<f64>,
    /// Per-plane creation timestamps in ms since epoch (UIC2; Java
    /// `internalStamps`).
    internal_stamps: Vec<i64>,
    /// Emission wavelengths from UIC3 (Java `emWavelength` / `wave`).
    em_wavelength: Vec<f64>,
    /// Z step size, `zDistances[0]` (Java `stepSize`).
    step_size: Option<f64>,
    /// Whether UIC field 28 (stage positions) was present (Java
    /// `hasStagePositions`).
    has_stage_positions: bool,
    /// Whether UIC field 40 (absolute Z) was present (Java `hasAbsoluteZ`).
    has_absolute_z: bool,
    /// First absolute-Z value when valid (Java `tempZ`).
    temp_z: f64,
    /// Whether the first plane's absolute-Z is valid (Java `validZ`).
    valid_z: bool,
    /// Whether UIC field 41 (absolute-Z valid flags) was present (Java
    /// `hasAbsoluteZValid`).
    has_absolute_z_valid: bool,
    /// Plane-position Z origin (Java `zStart`).
    z_start: f64,
    /// Channel names from UIC1 PlaneProperty `_IllumSetting_` entries (Java
    /// `readPlaneData` adds them to `waveNames`).
    wave_names: Vec<String>,
    /// UIC1 PlaneProperty (key, value) pairs, in file order (Java
    /// `readPlaneData` global "Channel #<n> <key>" entries).
    plane_properties: Vec<(String, MetadataValue)>,
    /// Exposure time in seconds from the "Exposure" comment line (Java
    /// `exposureTime`).
    exposure_time: Option<f64>,
    /// Detector gain from the "Gain" comment line (Java `gain`).
    gain: Option<f64>,
    /// `core.sizeZ` as Java's UIC parsers leave it: 1, plus one per non-zero
    /// UIC2 z-distance, set to `mmPlanes` when every absolute Z is distinct
    /// (`readRationals`), reset to 1 by a zero UIC1 AbsoluteZValid entry.
    size_z: u32,
}

/// Read a UIC1/UIC4 stage-position table (`mmPlanes` pairs of rationals) at
/// `off`, returning (stageX, stageY). Mirrors Java `readStagePositions`.
fn read_stage_positions(data: &[u8], off: usize, le: bool, mm_planes: u32) -> (Vec<f64>, Vec<f64>) {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut o = off;
    for _ in 0..mm_planes {
        let (Some(x), Some(y)) = (
            read_rational_at(data, o, le),
            read_rational_at(data, o + 8, le),
        ) else {
            break;
        };
        xs.push(x);
        ys.push(y);
        o += 16;
    }
    (xs, ys)
}

/// Read a UIC absolute-Z rational table (`mmPlanes` rationals) at `off`,
/// returning the per-plane values. Mirrors Java `readRationals(["..absoluteZ"])`.
fn read_absolute_z(data: &[u8], off: usize, le: bool, mm_planes: u32) -> Vec<f64> {
    let mut out = Vec::new();
    let mut o = off;
    for _ in 0..mm_planes {
        let Some(v) = read_rational_at(data, o, le) else {
            break;
        };
        out.push(v);
        o += 8;
    }
    out
}

/// Read the UIC4 stage-label table (`mmPlanes` length-prefixed C-strings) at
/// `off`. Mirrors Java `readStageLabels` / `readCString`.
fn read_stage_labels(data: &[u8], off: usize, le: bool, mm_planes: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut o = off;
    for _ in 0..mm_planes {
        let Some(len) = rd_i32_at(data, o, le) else {
            break;
        };
        o += 4;
        if len < 0 {
            break;
        }
        let len = len as usize;
        if o + len > data.len() {
            break;
        }
        let bytes = &data[o..o + len];
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        out.push(String::from_utf8_lossy(&bytes[..end]).into_owned());
        o += len;
    }
    out
}

/// Read a length-prefixed string at `off` (Java `in.readInt(); in.readString`).
fn read_len_prefixed_string(data: &[u8], off: usize, le: bool) -> Option<String> {
    let n = rd_i32_at(data, off, le)?;
    if n < 0 {
        return None;
    }
    let n = n as usize;
    let start = off + 4;
    if start + n > data.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&data[start..start + n]).into_owned())
}

/// Read a Julian date + ms-of-day pair at `off` and format `dd/mm/yyyy hh:mm:ss:SSS`
/// (Java UIC1 field 16/17 handling: `decodeDate + " " + decodeTime`).
fn read_uic1_datetime(data: &[u8], off: usize, le: bool) -> Option<String> {
    let date_raw = rd_i32_at(data, off, le)?;
    let time_raw = rd_i32_at(data, off + 4, le)?;
    Some(format!(
        "{} {}",
        decode_date(date_raw),
        decode_time(time_raw)
    ))
}

/// Parse the UIC4 binary id-list table (Java `parseUIC4Tags`), extracting the
/// stage positions (id 28), absolute Z (id 40) and stage labels (id 37). The
/// table is a sequence of 16-bit ids terminated by id 0; each known id is
/// followed by `mmPlanes` records, unknown ids by a single 4-byte value.
fn parse_uic4_data_fields(
    data: &[u8],
    off: usize,
    le: bool,
    mm_planes: u32,
    out: &mut MetamorphData,
) {
    let rd_i16 = |o: usize| -> Option<i16> {
        if o + 2 > data.len() {
            return None;
        }
        Some(if le {
            i16::from_le_bytes([data[o], data[o + 1]])
        } else {
            i16::from_be_bytes([data[o], data[o + 1]])
        })
    };
    let mut o = off;
    loop {
        let Some(id) = rd_i16(o) else { break };
        o += 2;
        if id == 0 {
            break;
        }
        match id {
            28 => {
                let (xs, ys) = read_stage_positions(data, o, le, mm_planes);
                let n = xs.len();
                if !xs.is_empty() {
                    out.stage_x = xs;
                    out.stage_y = ys;
                    out.has_stage_positions = true;
                }
                o += n * 16;
            }
            29 => {
                // cameraX/Y chip offsets: 2 rationals per plane (skip values).
                o += mm_planes as usize * 16;
            }
            37 => {
                let labels = read_stage_labels(data, o, le, mm_planes);
                // Advance past the table: re-walk to compute byte length.
                let mut adv = 0usize;
                for _ in 0..labels.len() {
                    if let Some(len) = rd_i32_at(data, o + adv, le) {
                        adv += 4 + len.max(0) as usize;
                    }
                }
                o += adv;
                if !labels.is_empty() {
                    out.stage_labels = labels;
                }
            }
            40 => {
                let zs = read_absolute_z(data, o, le, mm_planes);
                let n = zs.len();
                // Java readRationals: sizeZ = mmPlanes when every value differs.
                let mut unique: Vec<u64> = zs.iter().map(|z| z.to_bits()).collect();
                unique.sort_unstable();
                unique.dedup();
                if unique.len() == mm_planes as usize {
                    out.size_z = mm_planes;
                }
                if let Some(first) = zs.first() {
                    out.temp_z = *first;
                }
                out.has_absolute_z = true;
                if !zs.is_empty() {
                    out.absolute_z = zs;
                }
                o += n * 8;
            }
            41 => {
                // absoluteZValid: one int per plane.
                if let Some(v) = rd_i32_at(data, o, le) {
                    out.valid_z = v == 1;
                }
                out.has_absolute_z_valid = true;
                o += mm_planes as usize * 4;
            }
            46 => {
                o += mm_planes as usize * 8;
            }
            _ => {
                o += 4;
            }
        }
        if o >= data.len() {
            break;
        }
    }
    if out.valid_z {
        // zStart = tempZ (Java parseUIC4Tags tail).
        out.z_start = out.temp_z;
    }
}

/// Parse the UIC1 `(id, valueOrOffset)` table (Java `parseUIC1Tags`), extracting
/// the data fields Java keeps as instance variables: image name (7), image
/// creation date (17), binning (46), stage positions (28), absolute Z (40).
fn parse_uic1_data_fields(
    data: &[u8],
    off: usize,
    le: bool,
    count: u32,
    mm_planes: u32,
    out: &mut MetamorphData,
) {
    let mut o = off;
    // Java parseUIC1Tags resets tempZ/validZ before the table.
    out.temp_z = 0.0;
    out.valid_z = false;
    for _ in 0..count {
        let (Some(id), Some(val)) = (rd_i32_at(data, o, le), rd_i32_at(data, o + 4, le)) else {
            break;
        };
        let val_off = (val as u32) as usize;
        match id {
            7 => {
                if val_off < data.len() {
                    if let Some(name) = read_len_prefixed_string(data, val_off, le) {
                        out.image_name = Some(name);
                    }
                }
            }
            17 => {
                if val_off < data.len() {
                    out.image_creation_date = read_uic1_datetime(data, val_off, le);
                }
            }
            28 => {
                if val_off < data.len() && !out.has_stage_positions {
                    let (xs, ys) = read_stage_positions(data, val_off, le, mm_planes);
                    if !xs.is_empty() {
                        out.stage_x = xs;
                        out.stage_y = ys;
                        out.has_stage_positions = true;
                    }
                }
            }
            40 => {
                if val != 0 && val_off < data.len() && !out.has_absolute_z {
                    let zs = read_absolute_z(data, val_off, le, mm_planes);
                    // Java readRationals: sizeZ = mmPlanes when every value differs.
                    let mut unique: Vec<u64> = zs.iter().map(|z| z.to_bits()).collect();
                    unique.sort_unstable();
                    unique.dedup();
                    if unique.len() == mm_planes as usize {
                        out.size_z = mm_planes;
                    }
                    if let Some(first) = zs.first() {
                        out.temp_z = *first;
                    }
                    if !zs.is_empty() {
                        out.absolute_z = zs;
                    }
                }
            }
            41 => {
                if val != 0 && val_off < data.len() {
                    if !out.has_absolute_z_valid {
                        if let Some(v) = rd_i32_at(data, val_off, le) {
                            out.valid_z = v == 1;
                        }
                    }
                } else if val == 0 && out.size_z < mm_planes {
                    out.size_z = 1;
                }
            }
            46 => {
                if val_off + 8 <= data.len() {
                    if let (Some(xb), Some(yb)) = (
                        rd_i32_at(data, val_off, le),
                        rd_i32_at(data, val_off + 4, le),
                    ) {
                        out.binning = Some(format!("{xb}x{yb}"));
                    }
                }
            }
            49 => {
                // Java readPlaneData: one PlaneProperty (key, typed value).
                let mut p = val_off + 4;
                let Some(&key_length) = data.get(p) else {
                    o += 8;
                    continue;
                };
                p += 1;
                let key_length = key_length as usize;
                if p < data.len() && key_length < data.len() - p {
                    let key = String::from_utf8_lossy(&data[p..p + key_length]).into_owned();
                    p += key_length + 4;
                    match data.get(p) {
                        Some(1) => {
                            if let Some(v) = read_rational_at(data, p + 1, le) {
                                out.plane_properties.push((key, MetadataValue::Float(v)));
                            }
                        }
                        Some(2) => {
                            p += 1;
                            let read_string = |p: usize| -> Option<(String, usize)> {
                                let n = *data.get(p)? as usize;
                                let bytes = data.get(p + 1..p + 1 + n)?;
                                Some((String::from_utf8_lossy(bytes).into_owned(), n))
                            };
                            let mut value = read_string(p);
                            if let Some((_, 0)) = value {
                                value = read_string(p + 1 + 4);
                            }
                            if let Some((value, _)) = value {
                                if key == "_IllumSetting_" {
                                    out.wave_names.push(value.clone());
                                }
                                out.plane_properties
                                    .push((key, MetadataValue::String(value)));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        o += 8;
    }
    if out.valid_z {
        out.z_start = out.temp_z;
    }
}

/// Parse all per-file UIC data fields (UIC1 + UIC4 + UIC2/UIC3) into a
/// [`MetamorphData`], mirroring Java `initStandardMetadata`'s
/// `parseUIC2Tags`/`parseUIC4Tags`/`parseUIC1Tags` sequence.
fn read_metamorph_data(data: &[u8], ifd: &Ifd, mm_planes: u32) -> MetamorphData {
    let mut out = MetamorphData::default();
    // Java initStandardMetadata: `ms0.sizeZ = 1` before the UIC parsers.
    out.size_z = 1;

    // UIC2: z-distances + internal timestamps (Java parseUIC2Tags).
    if let Some((le, uic2_offset, _)) = read_tag_value_offset(data, UIC2_TAG) {
        let mut o = uic2_offset as usize;
        for _ in 0..mm_planes {
            let (Some(num), Some(den)) = (rd_i32_at(data, o, le), rd_i32_at(data, o + 4, le))
            else {
                break;
            };
            let z = if den != 0 {
                num as f64 / den as f64
            } else {
                f64::MAX // Java TiffRational.doubleValue() for a zero denominator
            };
            out.z_distances.push(z);
            if z != 0.0 {
                out.size_z += 1;
            }
            // creation date (4B) + time (4B) -> ms timestamp.
            if let (Some(d_raw), Some(t_raw)) =
                (rd_i32_at(data, o + 8, le), rd_i32_at(data, o + 12, le))
            {
                // Java: DateTools.getTime(cDate + " " + cTime, LONG_DATE_FORMAT, ":").
                out.internal_stamps.push(date_tools::get_time(
                    &format!("{} {}", decode_date(d_raw), decode_time(t_raw)),
                    MetamorphReader::LONG_DATE_FORMAT,
                    Some(":"),
                ));
            }
            o += 24;
        }
    }
    if let Some(first) = out.z_distances.first() {
        out.step_size = Some(*first);
    }

    // UIC3: emission wavelengths (Java `emWavelength`/`wave`).
    if let Some(IfdValue::Rational(waves)) = ifd.get(UIC3_TAG) {
        for (n, d) in waves {
            let v = if *d != 0 {
                *n as f64 / *d as f64
            } else {
                f64::MAX // Java TiffRational.doubleValue() for a zero denominator
            };
            out.em_wavelength.push(v);
        }
    }

    // UIC4 binary table (stage positions, absolute Z, stage labels).
    if let Some((le, uic4_offset, _)) = read_tag_value_offset(data, UIC4_TAG) {
        parse_uic4_data_fields(data, uic4_offset as usize, le, mm_planes, &mut out);
    }

    // UIC1 (id, value) table (image name/date, binning, stage positions, abs Z).
    if let Some((le, uic1_offset, count)) = read_tag_value_offset(data, UIC1_TAG) {
        parse_uic1_data_fields(data, uic1_offset as usize, le, count, mm_planes, &mut out);
    }

    out
}

/// Emit the parsed [`MetamorphData`] both as Java's named series-metadata keys
/// (`Name`, `binning`, `stageX[..]`, `stageY[..]`, `stageLabel[..]`, …) and as
/// the generic OME keys the [`crate::common::ome_metadata::OmeMetadata`] builder
/// consumes, mirroring where Java's `MetadataStore` calls surface each datum:
///   stage X/Y/Z  → plane positions (setPlanePositionX/Y/Z)
///   exposure     → plane exposure  (setPlaneExposureTime)
///   binning/gain → DetectorSettings (setDetectorSettingsBinning/Gain)
///   emWavelength → channel emission (setChannelEmissionWavelength)
fn emit_metamorph_data_metadata(
    mm: &MetamorphData,
    mm_planes: u32,
    image_count: u32,
    size_c: u32,
    out: &mut HashMap<String, MetadataValue>,
) {
    if let Some(name) = &mm.image_name {
        out.insert("Name".into(), MetadataValue::String(name.clone()));
    }
    if let Some(date) = &mm.image_creation_date {
        out.insert(
            "imageCreationDate".into(),
            MetadataValue::String(date.clone()),
        );
    }
    if let Some(binning) = &mm.binning {
        out.insert("binning".into(), MetadataValue::String(binning.clone()));
    }

    // Stage X/Y per plane (Java readStagePositions addSeriesMeta + planePositionX/Y).
    for (i, x) in mm.stage_x.iter().enumerate() {
        let label = int_format_max(i as u32, mm_planes);
        out.insert(format!("stageX[{label}]"), MetadataValue::Float(*x));
        if (i as u32) < image_count {
            out.insert(format!("plane.{i}.position_x"), MetadataValue::Float(*x));
        }
    }
    for (i, y) in mm.stage_y.iter().enumerate() {
        let label = int_format_max(i as u32, mm_planes);
        out.insert(format!("stageY[{label}]"), MetadataValue::Float(*y));
        if (i as u32) < image_count {
            out.insert(format!("plane.{i}.position_y"), MetadataValue::Float(*y));
        }
    }

    // Stage Z: Java accumulates zDistances into planePositionZ from zStart, but
    // when absolute-Z is present it provides per-plane Z directly. Mirror Java's
    // zDistances accumulation: distance starts at zStart (validZ ? tempZ : 0),
    // then adds zDistances[p] (or zDistances[0] when 0) for p>0.
    if !mm.z_distances.is_empty() {
        let mut distance = mm.z_start;
        for p in 0..image_count.min(mm.z_distances.len() as u32) {
            let pi = p as usize;
            if p > 0 {
                let d = mm.z_distances[pi];
                distance += if d != 0.0 { d } else { mm.z_distances[0] };
            }
            out.insert(
                format!("plane.{p}.position_z"),
                MetadataValue::Float(distance),
            );
        }
    }
    // Java never uses the absolute Z table for plane positions (only the
    // accumulated UIC2 z-distances above, or an XML comment z-position).

    // Java readPlaneData: "Channel #<index> <key>" with the first free index.
    for (key, value) in &mm.plane_properties {
        let mut index = 0;
        while out.contains_key(&format!("Channel #{index} {key}")) {
            index += 1;
        }
        out.insert(format!("Channel #{index} {key}"), value.clone());
    }
    // Java initFile: setChannelName(waveNames.get(c).trim()) (single file:
    // waveIndex == c).
    for c in 0..size_c as usize {
        if let Some(name) = mm.wave_names.get(c) {
            out.insert(
                format!("channel.{c}.name"),
                MetadataValue::String(name.trim().to_string()),
            );
        }
    }

    // Plane DeltaT / ExposureTime (Java initFile per-plane loop, single file):
    // deltaT is relative to the first UIC2 creation stamp (0 without stamps),
    // and every plane gets the comment's exposure time.
    for p in 0..image_count as usize {
        let delta_t = if p < mm.internal_stamps.len() {
            (mm.internal_stamps[p] - mm.internal_stamps[0]) as f64 / 1000.0
        } else {
            0.0
        };
        out.insert(format!("plane.{p}.delta_t"), MetadataValue::Float(delta_t));
        if let Some(exposure) = mm.exposure_time {
            out.insert(
                format!("plane.{p}.exposure_time"),
                MetadataValue::Float(exposure),
            );
        }
    }

    // Stage labels (Java readStageLabels addSeriesMeta "stageLabel[..]").
    for (i, label) in mm.stage_labels.iter().enumerate() {
        let key = int_format_max(i as u32, mm_planes);
        out.insert(
            format!("stageLabel[{key}]"),
            MetadataValue::String(label.clone()),
        );
    }

    // Emission wavelengths → per-channel emission (Java setChannelEmissionWavelength,
    // gated on >= 1 like Java's `(int) wave[waveIndex] >= 1`).
    for c in 0..size_c {
        if let Some(w) = mm.em_wavelength.get(c as usize) {
            if *w >= 1.0 {
                out.insert(
                    format!("channel.{c}.emission_wavelength"),
                    MetadataValue::Float(*w),
                );
            }
        }
    }

    // Binning → DetectorSettings per channel (Java setDetectorSettingsBinning).
    if let Some(binning) = &mm.binning {
        for c in 0..size_c {
            out.insert(
                format!("channel.{c}.detector_settings_binning"),
                MetadataValue::String(binning.clone()),
            );
        }
    }

    // Step size (Java stepSize = zDistances[0]; surfaced as physicalSizeZ via the
    // existing read_metamorph_physical_sizes path — record the raw value too).
    if let Some(step) = mm.step_size {
        out.insert("stepSize".into(), MetadataValue::Float(step));
    }
}

// ── Per-plane UIC metadata (UIC1/UIC2/UIC3), ported from Java MetamorphReader ──

/// Java `getWellCoords`: the first `\b([a-z])(\d+)` match (case-insensitive)
/// of the label (after a ':' and before a ','), as (row, column).
fn get_well_coords(label: &str) -> Option<(u32, u32)> {
    let mut label = label;
    if let Some(comma) = label.find(',') {
        label = &label[..comma];
    }
    if let Some(colon) = label.find(':') {
        label = &label[colon + 1..];
    }
    let chars: Vec<char> = label.chars().collect();
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    for i in 0..chars.len() {
        if !chars[i].is_ascii_alphabetic() || (i > 0 && is_word(chars[i - 1])) {
            continue;
        }
        let digits: String = chars[i + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        let row = chars[i].to_ascii_uppercase() as i64 - 'A' as i64;
        let column = digits.parse::<i64>().ok()? - 1;
        return Some((u32::try_from(row).ok()?, u32::try_from(column).ok()?));
    }
    None
}

/// Convert a Julian date int into a `dd/mm/yyyy` string (Java `decodeDate`).
fn decode_date(julian: i32) -> String {
    let z = julian as i64 + 1;
    let a = if z < 2_299_161 {
        z
    } else {
        let alpha = ((z as f64 - 1_867_216.25) / 36_524.25) as i64;
        z + 1 + alpha - alpha / 4
    };
    let b = if a > 1_721_423 { a + 1524 } else { a + 1158 };
    let c = ((b as f64 - 122.1) / 365.25) as i64;
    let d = (365.25 * c as f64) as i64;
    let e = ((b - d) as f64 / 30.6001) as i64;
    let day = b - d - (30.6001 * e as f64) as i64;
    let month = if (e as f64) < 13.5 { e - 1 } else { e - 13 };
    let year = if (month as f64) > 2.5 {
        c - 4716
    } else {
        c - 4715
    };
    format!("{:02}/{:02}/{}", day, month, year)
}

/// Convert a milliseconds-of-day int into `hh:mm:ss:SSS` (Java `decodeTime`).
fn decode_time(millis: i32) -> String {
    let millis = millis.max(0);
    let total_secs = millis / 1000;
    let ms = millis % 1000;
    let h = (total_secs / 3600) % 24;
    let m = (total_secs / 60) % 60;
    let s = total_secs % 60;
    format!("{:02}:{:02}:{:02}:{:03}", h, m, s, ms)
}

/// Format `i` with leading zeros to the width of `max`'s digit count.
fn int_format_max(i: u32, max: u32) -> String {
    let width = max.to_string().len();
    format!("{:0width$}", i, width = width)
}

/// Parse per-plane UIC2 (z-distance, creation date/time) and UIC3 (wavelength)
/// tables into a metadata map, mirroring Java `parseUIC2Tags` / UIC3 handling.
fn parse_uic_per_plane_metadata(
    data: &[u8],
    ifd: &Ifd,
    mm_planes: u32,
) -> HashMap<String, MetadataValue> {
    let mut out = HashMap::new();
    if mm_planes == 0 {
        return out;
    }

    if let Some((le, uic2_offset, _count)) = read_tag_value_offset(data, UIC2_TAG) {
        let rd_i32 = |o: usize| -> Option<i32> {
            if o + 4 > data.len() {
                return None;
            }
            Some(if le {
                i32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
            } else {
                i32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
            })
        };
        let mut off = uic2_offset as usize;
        for i in 0..mm_planes {
            // z-distance rational (8 bytes)
            let (Some(num), Some(den)) = (rd_i32(off), rd_i32(off + 4)) else {
                break;
            };
            let label = int_format_max(i, mm_planes);
            let z = if den != 0 {
                num as f64 / den as f64
            } else {
                f64::MAX // Java TiffRational.doubleValue() for a zero denominator
            };
            out.insert(format!("zDistance[{label}]"), MetadataValue::Float(z));
            // creation date (4B) and time (4B)
            if let (Some(date_raw), Some(time_raw)) = (rd_i32(off + 8), rd_i32(off + 12)) {
                out.insert(
                    format!("creationDate[{label}]"),
                    MetadataValue::String(decode_date(date_raw)),
                );
                out.insert(
                    format!("creationTime[{label}]"),
                    MetadataValue::String(decode_time(time_raw)),
                );
            }
            // modification date/time (8B) skipped, as in Java.
            off += 24;
        }
    }

    // UIC3: one wavelength rational per plane.
    if let Some(IfdValue::Rational(waves)) = ifd.get(UIC3_TAG) {
        for (i, (n, d)) in waves.iter().enumerate() {
            let v = if *d != 0 {
                *n as f64 / *d as f64
            } else {
                f64::MAX // Java TiffRational.doubleValue() for a zero denominator
            };
            let label = int_format_max(i as u32, mm_planes);
            out.insert(format!("Wavelength [{label}]"), MetadataValue::Float(v));
        }
    }

    out
}

fn read_metamorph_original_metadata(path: &Path) -> Result<HashMap<String, MetadataValue>> {
    let f = File::open(path).map_err(BioFormatsError::Io)?;
    let buf = BufReader::new(f);
    let mut parser = TiffParser::new(buf)?;
    let (ifd, _) = parser.read_ifd(parser.first_ifd_offset)?;
    Ok(parse_uic4_metadata(&ifd))
}

fn parse_uic4_metadata(ifd: &Ifd) -> HashMap<String, MetadataValue> {
    let mut out = HashMap::new();
    let Some(raw) = ifd.get(UIC4_TAG).and_then(ifd_value_text) else {
        return out;
    };
    let raw = raw.trim_matches(char::from(0)).trim().to_string();
    if raw.is_empty() {
        return out;
    }

    out.insert(
        "metamorph.uic4.raw".into(),
        MetadataValue::String(raw.clone()),
    );
    for entry in raw
        .split(['\0', '\r', '\n', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((key, value)) = entry.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if !key.is_empty() {
                out.insert(
                    format!("metamorph.uic4.{key}"),
                    MetadataValue::String(value.to_string()),
                );
            }
        }
    }
    out
}

fn ifd_value_text(value: &IfdValue) -> Option<String> {
    match value {
        IfdValue::Ascii(s) => Some(s.clone()),
        IfdValue::Byte(v) | IfdValue::Undefined(v) => Some(String::from_utf8_lossy(v).into_owned()),
        _ => None,
    }
}

// ── Reader ────────────────────────────────────────────────────────────────────

pub struct MetamorphReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    inner: TiffReader,
    /// `.nd`-driven multi-file series grid: `stks[series][file]` holds the
    /// resolved STK/TIFF path for each constituent file, mirroring Java
    /// `MetamorphReader.stks`. `None` when reading a standalone STK.
    stks: Option<Vec<Vec<Option<PathBuf>>>>,
    /// Per-series core metadata (parallel to `stks`).
    metas: Vec<ImageMetadata>,
    /// Currently selected series.
    series: usize,
    /// The companion `.nd` file path, if any (Java `ndFilename`).
    nd_filename: Option<PathBuf>,
    /// Whether `set_id` may search for a sibling `.nd` file (Java
    /// `canLookForND`). Constituent STK readers created for an `.nd` grid set
    /// this to false to avoid re-resolving the `.nd` (Java setCanLookForND).
    can_look_for_nd: bool,
    /// Whether the `.nd` series is a "Both lasers"/DUAL bizarre multichannel
    /// acquisition (Java `bizarreMultichannelAcquisition`).
    bizarre_multichannel: bool,
    /// OME image name for a standalone STK (Java `makeImageName`, which is the
    /// empty string for a single-file STK). `None` for `.nd` series.
    image_name: Option<String>,
    /// Stage names from a companion `.nd` file, raw (Java `stageNames`).
    nd_stage_names: Vec<String>,
    /// Wave names from a companion `.nd` file (Java `waveNames`).
    nd_wave_names: Vec<String>,
    /// Java `firstSeriesChannels` for an `.nd` grid.
    first_series_channels: Vec<bool>,
    /// `.nd` StartTime value (Java `creationTime`).
    nd_creation_time: Option<String>,
    /// `.nd` ZStepSize (Java `stepSize` before the UIC2 z-distances).
    nd_step_size: Option<f64>,
    /// Stage X/Y of each series' first file (Java `perSeriesStageX/Y`).
    per_series_stage: Vec<(Vec<f64>, Vec<f64>)>,
    /// Java `seriesToIFD`: one series per plane of an HCS STK whose UIC4
    /// stage labels name distinct wells.
    series_to_ifd: bool,
    /// Java `stageLabels` when the dataset is HCS (`isHCS`), else empty.
    stage_labels: Vec<String>,
    /// Well (row, column) per series when the dataset is HCS.
    wells: Vec<(u32, u32)>,
    /// Plate (rows, columns) when the dataset is HCS.
    plate_size: (u32, u32),
    /// Physical pixel sizes (µm) from the UIC1 X/Y calibration rationals and
    /// the first UIC2 z-distance (Java XCalibration/YCalibration/stepSize).
    phys_x: Option<f64>,
    phys_y: Option<f64>,
    phys_z: Option<f64>,
    /// Per-file acquisition data parsed from the UIC1/UIC2/UIC4 tables of the
    /// selected (first) STK, mirroring Java `MetamorphReader`'s data fields
    /// (stage X/Y/Z, binning, image name/date, emission wavelengths, …).
    data: MetamorphData,
    /// Constituent readers for the `.nd` grid, parallel to `stks` (Java
    /// `stkReaders`). Kept open between `open_bytes` calls like Java, so each
    /// constituent file is initialised once rather than once per plane.
    stk_readers: Vec<Vec<Option<Box<MetamorphReader>>>>,
    /// Number of constituent readers currently open (Java `openFiles`).
    open_files: usize,
}

impl MetamorphReader {
    /// Java `MetamorphReader.SHORT_DATE_FORMAT`.
    const SHORT_DATE_FORMAT: &'static str = "yyyyMMdd HH:mm:ss";
    /// Java `MetamorphReader.LONG_DATE_FORMAT`.
    const LONG_DATE_FORMAT: &'static str = "dd/MM/yyyy HH:mm:ss";

    pub fn new() -> Self {
        MetamorphReader {
            path: None,
            meta: None,
            inner: TiffReader::new(),
            stks: None,
            metas: Vec::new(),
            series: 0,
            nd_filename: None,
            can_look_for_nd: true,
            bizarre_multichannel: false,
            image_name: None,
            nd_stage_names: Vec::new(),
            nd_wave_names: Vec::new(),
            first_series_channels: Vec::new(),
            nd_creation_time: None,
            nd_step_size: None,
            per_series_stage: Vec::new(),
            series_to_ifd: false,
            stage_labels: Vec::new(),
            wells: Vec::new(),
            plate_size: (0, 0),
            phys_x: None,
            phys_y: None,
            phys_z: None,
            data: MetamorphData::default(),
            stk_readers: Vec::new(),
            open_files: 0,
        }
    }
}

// ── .nd companion file parsing (multi-STK series) ──────────────────────────────

const NDINFOFILE_VER1: &str = "Version 1.0";
const NDINFOFILE_VER2: &str = "Version 2.0";

/// Parsed contents of a MetaMorph `.nd` info file, mirroring the key/value
/// pairs Java's `initFile` extracts.
#[derive(Default)]
struct NdInfo {
    version: String,
    z_steps: Option<i32>,          // NZSteps
    n_wavelengths: Option<i32>,    // NWavelengths
    n_time_points: Option<i32>,    // NTimePoints
    do_timelapse: bool,            // DoTimelapse
    do_z_series: bool,             // DoZSeries (globalDoZ)
    do_wave: bool,                 // DoWave
    n_stage_positions: i32,        // NStagePositions
    stage_names: Vec<String>,      // Stage<n>
    use_wave_names: bool,          // WaveInFileName
    wave_names: Vec<String>,       // WaveName<n>
    wave_do_z: Vec<bool>,          // WaveDoZ<n>
    bizarre_multichannel: bool,    // "Both lasers" / "DUAL" wave name
    creation_time: Option<String>, // StartTime<n>
    z_step_size: Option<f64>,      // ZStepSize
}

/// Read a `.nd` file as windows-1252 (each byte maps directly to a char),
/// matching `DataTools.readFile(.., "windows-1252")`.
fn read_nd_text(path: &Path) -> Result<String> {
    let bytes = crate::common::io::read(path)?;
    Ok(bytes.iter().map(|&b| b as char).collect())
}

/// Parse the key/value pairs of an `.nd` file. The `.nd` format quotes keys as
/// `"Key", value`; values may span multiple lines until the next comma.
fn parse_nd(text: &str) -> NdInfo {
    let mut info = NdInfo {
        version: NDINFOFILE_VER1.to_string(),
        do_z_series: true,
        use_wave_names: true,
        ..Default::default()
    };

    // Java accumulates a multi-line value until the next line containing a comma
    // (or "EndFile"), then dispatches on the *previous* key.
    let mut current_value = String::new();
    let mut key = String::new();
    let mut global_do_z = true;

    for line in text.split('\n') {
        let comma = line.find(',').map(|i| i as i64).unwrap_or(-1);
        if comma <= 0 && !line.contains("EndFile") {
            current_value.push('\n');
            current_value.push_str(line);
            continue;
        }

        let value = current_value.clone();
        match key.as_str() {
            "NDInfoFile" => info.version = value.clone(),
            "NZSteps" => info.z_steps = value.trim().parse().ok(),
            "DoTimelapse" => info.do_timelapse = parse_bool(&value),
            "NWavelengths" => info.n_wavelengths = value.trim().parse().ok(),
            "NTimePoints" => info.n_time_points = value.trim().parse().ok(),
            k if k.starts_with("WaveDoZ") => info.wave_do_z.push(parse_bool(&value)),
            k if k.starts_with("WaveName") => {
                // Strip the surrounding quotes (value is like `"FITC"`).
                let trimmed = value.trim();
                let wave_name = if trimmed.len() >= 2 {
                    trimmed[1..trimmed.len() - 1].to_string()
                } else {
                    trimmed.to_string()
                };
                if wave_name == "Both lasers" || wave_name.starts_with("DUAL") {
                    info.bizarre_multichannel = true;
                }
                info.wave_names.push(wave_name);
            }
            "NStagePositions" => info.n_stage_positions = value.trim().parse().unwrap_or(0),
            // Java keeps the raw value, including its quotes.
            k if k.starts_with("Stage") => info.stage_names.push(value.clone()),
            k if k.starts_with("StartTime") => info.creation_time = Some(value.clone()),
            "ZStepSize" => info.z_step_size = value.replace(',', ".").trim().parse().ok(),
            "WaveInFileName" => info.use_wave_names = parse_bool(&value),
            "DoZSeries" => {
                global_do_z = parse_bool(&value);
                info.do_z_series = global_do_z;
            }
            "DoWave" => info.do_wave = parse_bool(&value),
            _ => {}
        }

        // The key for the *next* value is between the leading quote and the comma:
        // Java: key = line.substring(1, comma - 1).trim().
        if comma >= 1 {
            let c = comma as usize;
            key = line
                .get(1..c.saturating_sub(1))
                .unwrap_or("")
                .trim()
                .to_string();
        } else {
            key = String::new();
        }
        current_value.clear();
        if comma >= 0 {
            let c = comma as usize;
            current_value.push_str(line.get(c + 1..).unwrap_or("").trim());
        }
    }

    if !global_do_z {
        for z in info.wave_do_z.iter_mut() {
            *z = false;
        }
    }
    info
}

fn parse_bool(s: &str) -> bool {
    s.trim().eq_ignore_ascii_case("true")
}

/// The suffix Java appends to STK names for a given wave/format version.
fn nd_format_suffix(
    version: &str,
    has_z_for_wave: bool,
    any_z: bool,
    global_do_z: bool,
) -> &'static str {
    if version == NDINFOFILE_VER1 {
        if (any_z && has_z_for_wave) || global_do_z {
            ".STK"
        } else {
            ".TIF"
        }
    } else if version == NDINFOFILE_VER2 {
        ".TIF"
    } else {
        ".STK"
    }
}

/// Sanitize a wavelength name for use in a filename (Java translates
/// `_ / \ ( )` to `-`).
fn sanitize_wave_name(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '_' | '/' | '\\' | '(' | ')' => '-',
            other => other,
        })
        .collect()
}

/// Resolve an STK/TIFF file referenced by the `.nd` grid, trying extension
/// fallbacks (`.STK` → `.TIF` → `.tif` → `.stk`) like Java `getRealSTKFile`.
fn resolve_real_stk(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.exists() {
        return Some(direct);
    }
    let candidates = if name.contains('%') {
        vec![name.replace('%', "-"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    for cand in candidates {
        let p = dir.join(&cand);
        if p.exists() {
            return Some(p);
        }
        let stem = match cand.rfind('.') {
            Some(i) => &cand[..i],
            None => &cand,
        };
        for ext in [".TIF", ".tif", ".stk", ".STK"] {
            let alt = dir.join(format!("{stem}{ext}"));
            if alt.exists() {
                return Some(alt);
            }
        }
    }
    None
}

/// Locate a sibling `.nd` file for the given STK path (Java initFile's
/// canLookForND branch, simplified): match on the shared prefix up to the first
/// underscore, validating that trailing chars look like `_w`/`_t`/`_s`.
fn find_nd_file(stk: &Path) -> Option<PathBuf> {
    let dir = stk.parent()?;
    let stk_name = stk.file_name()?.to_str()?;
    let stk_prefix = match stk_name.find('_') {
        Some(i) => &stk_name[..i + 1],
        None => stk_name,
    };
    let mut best: Option<(usize, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()) {
        let fname = entry.file_name();
        let fname = match fname.to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        let lower = fname.to_ascii_lowercase();
        if !(lower.ends_with(".nd") || lower.ends_with(".scan")) {
            continue;
        }
        let prefix = match fname.rfind('.') {
            Some(i) => &fname[..i],
            None => &fname,
        };
        let prefix = match prefix.find('_') {
            Some(i) => &prefix[..i + 1],
            None => prefix,
        };
        if stk_name.starts_with(prefix) || prefix == stk_prefix {
            let mut count = 0;
            for (a, b) in fname.chars().zip(stk_name.chars()) {
                if a == b {
                    count += 1;
                } else {
                    break;
                }
            }
            let extra = stk_name[count.min(stk_name.len())..].to_ascii_lowercase();
            let extra_bytes = extra.as_bytes();
            let mut valid = true;
            for i in 0..extra_bytes.len().saturating_sub(1) {
                if extra_bytes[i] == b'_' {
                    let ch = extra_bytes[i + 1];
                    if ch != b'w' && ch != b't' && ch != b's' {
                        valid = false;
                        break;
                    }
                }
            }
            if valid && best.as_ref().map(|(c, _)| count > *c).unwrap_or(true) {
                best = Some((count, entry.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// The `stks[series][file]` grid plus the derived base dimensions.
struct NdGrid {
    stks: Vec<Vec<Option<PathBuf>>>,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    bizarre_multichannel: bool,
    /// Number of stage positions (`NStagePositions`; Java `nstages`).
    nstages: i32,
    /// Stage count clamped to >= 1 (Java `stagesCount`).
    stages_count: i32,
    /// Z-step count (`NZSteps`; Java `zc`).
    zc: i32,
    /// Per-wavelength "do Z" flags (Java `hasZ`).
    wave_do_z: Vec<bool>,
    /// Channels that belong to the first series of each pair (Java
    /// `firstSeriesChannels`).
    first_series_channels: Vec<bool>,
}

/// Build the `stks[series][file]` grid from a parsed `.nd` file, porting Java
/// `initFile`'s series/file enumeration.
#[allow(clippy::too_many_lines)]
fn build_nd_grid(nd_path: &Path, info: &NdInfo, base: (u32, u32, u32)) -> NdGrid {
    let dir = nd_path.parent().unwrap_or_else(|| Path::new("."));
    let prefix = nd_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    // Java MetamorphReader.java:500 seeds zc/cc/tc from the base single-STK
    // getSizeZ()/getSizeC()/getSizeT(), then (587-592) overrides each only when
    // the .nd declares NZSteps/NWavelengths/NTimePoints (with the doTimelapse
    // special case for tc).
    let (base_z, base_c, base_t) = base;
    let zc = info.z_steps.unwrap_or(base_z as i32).max(1);
    let mut cc = info.n_wavelengths.unwrap_or(base_c as i32);
    let mut tc = match info.n_time_points {
        Some(t) => t,
        None if !info.do_timelapse => 1,
        None => base_t as i32,
    };

    if cc == 0 {
        cc = 1;
    }
    if cc == 1 && info.bizarre_multichannel {
        cc = 2;
    }
    if tc == 0 {
        tc = 1;
    }

    let nstages = info.n_stage_positions;
    let mut num_files = cc * tc;
    if nstages > 0 {
        num_files *= nstages;
    }

    let stages_count = if nstages == 0 { 1 } else { nstages };
    let mut series_count = stages_count;

    // Detect channels with differing Z behaviour -> series doubling.
    let has_z = &info.wave_do_z;
    let mut different_zs = false;
    for i in 0..cc as usize {
        let has_z1 = i < has_z.len() && has_z[i];
        let has_z2 = i != 0 && (i - 1) < has_z.len() && has_z[i - 1];
        if i > 0 && has_z1 != has_z2 && info.do_z_series {
            if !different_zs {
                series_count *= 2;
            }
            different_zs = true;
        }
    }

    let mut first_series_channels = vec![true; cc.max(0) as usize];
    let mut channels_in_first_series = cc;
    if different_zs {
        channels_in_first_series = 0;
        for i in 0..cc as usize {
            let z0 = has_z.first().copied().unwrap_or(false);
            if (!z0 && i == 0) || (z0 && i < has_z.len() && has_z[i]) {
                channels_in_first_series += 1;
            } else {
                first_series_channels[i] = false;
            }
        }
    }

    // Allocate the grid.
    let series_count = series_count.max(1) as usize;
    let mut stks: Vec<Vec<Option<PathBuf>>> = vec![Vec::new(); series_count];
    if series_count == 1 {
        stks[0] = vec![None; num_files.max(0) as usize];
    } else if different_zs {
        for i in 0..stages_count as usize {
            stks[i * 2] = vec![None; (channels_in_first_series * tc).max(0) as usize];
            stks[i * 2 + 1] = vec![None; ((cc - channels_in_first_series) * tc).max(0) as usize];
        }
    } else {
        let per = num_files as usize / series_count;
        for s in stks.iter_mut() {
            *s = vec![None; per];
        }
    }

    let any_z = has_z.iter().any(|&z| z);
    let global_do_z = info.do_z_series;
    let mut pt = vec![0usize; series_count];

    for i in 0..tc {
        for s in 0..stages_count {
            for j in 0..cc {
                let valid_z = (j as usize) >= has_z.len() || has_z[j as usize];
                let mut series_ndx = (s as usize) * (series_count / stages_count.max(1) as usize);

                if (series_count != 1 && (!valid_z || (!has_z.is_empty() && !has_z[0])))
                    || (nstages == 0 && ((!valid_z && cc > 1) || series_count > 1))
                {
                    if any_z
                        && j > 0
                        && series_ndx < series_count - 1
                        && (!valid_z || !has_z.first().copied().unwrap_or(false))
                    {
                        series_ndx += 1;
                    }
                }

                if series_ndx >= stks.len()
                    || series_ndx >= pt.len()
                    || pt[series_ndx] >= stks[series_ndx].len()
                {
                    continue;
                }

                let mut name = prefix.clone();
                let has_z_for_wave = (j as usize) < has_z.len() && has_z[j as usize];
                let suffix = nd_format_suffix(&info.version, has_z_for_wave, any_z, global_do_z);

                if (j as usize) < info.wave_names.len() && info.do_wave {
                    name.push_str(&format!("_w{}", j + 1));
                    if info.use_wave_names {
                        name.push_str(&sanitize_wave_name(&info.wave_names[j as usize]));
                    }
                }
                if nstages > 0 {
                    name.push_str(&format!("_s{}", s + 1));
                }
                if tc > 1 || info.do_timelapse {
                    name.push_str(&format!("_t{}{}", i + 1, suffix));
                } else {
                    name.push_str(suffix);
                }

                stks[series_ndx][pt[series_ndx]] = resolve_real_stk(dir, &name);
                pt[series_ndx] += 1;
            }
        }
    }

    let size_z = if !has_z.is_empty() && !has_z[0] {
        1
    } else {
        zc
    };
    NdGrid {
        stks,
        size_z: size_z.max(1) as u32,
        size_c: cc.max(1) as u32,
        size_t: tc.max(1) as u32,
        bizarre_multichannel: info.bizarre_multichannel,
        nstages,
        stages_count,
        zc,
        wave_do_z: has_z.clone(),
        first_series_channels,
    }
}

impl MetamorphReader {
    fn plane_byte_count(meta: &ImageMetadata, w: u32, h: u32) -> Result<usize> {
        let samples = if meta.is_rgb {
            meta.size_c.max(1) as usize
        } else {
            1
        };
        (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(samples))
            .and_then(|px| px.checked_mul(meta.pixel_type.bytes_per_sample()))
            .ok_or_else(|| {
                BioFormatsError::InvalidData("MetaMorph STK plane byte count overflow".into())
            })
    }

    /// Read a plane directly from the concatenated STK strip data. Used when the
    /// inner TIFF reader exposes a single IFD that actually contains all planes
    /// (Java rebuilds per-plane strip offsets; here we assume contiguous,
    /// uncompressed planes after the first strip offset).
    fn read_concatenated_plane(&self, plane_index: u32) -> Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let bps = meta.pixel_type.bytes_per_sample();
        // RGB STK planes store all samples interleaved (chunky) within the
        // plane, so the on-disk stride spans every sample (Java reconstructs one
        // multi-sample IFD per plane). Account for that here, otherwise the
        // per-plane offset for plane > 0 lands a third of the way into the plane.
        let samples = if meta.is_rgb {
            meta.size_c.max(1) as usize
        } else {
            1
        };
        let pixel_count = (meta.size_x as usize)
            .checked_mul(meta.size_y as usize)
            .ok_or_else(|| {
                BioFormatsError::InvalidData("MetaMorph STK plane byte count overflow".into())
            })?;
        let plane_bytes = Self::plane_byte_count(meta, meta.size_x, meta.size_y)?;

        // Find the first strip offset of the first IFD.
        let f = File::open(path).map_err(BioFormatsError::Io)?;
        let buf = BufReader::new(f);
        let mut parser = TiffParser::new(buf)?;
        let (ifd, _) = parser.read_ifd(parser.first_ifd_offset)?;
        let base_offset = match ifd.get(crate::tiff::ifd::tag::STRIP_OFFSETS) {
            Some(IfdValue::Long(v)) if !v.is_empty() => v[0] as u64,
            Some(IfdValue::Short(v)) if !v.is_empty() => v[0] as u64,
            _ => {
                return Err(BioFormatsError::Format(
                    "MetaMorph STK: missing strip offsets for concatenated plane".into(),
                ))
            }
        };
        let offset = (plane_index as u64)
            .checked_mul(plane_bytes as u64)
            .and_then(|delta| base_offset.checked_add(delta))
            .ok_or_else(|| {
                BioFormatsError::InvalidData("MetaMorph STK plane offset overflow".into())
            })?;

        let mut file = File::open(path).map_err(BioFormatsError::Io)?;
        let len = file.len()?;
        let end = offset.checked_add(plane_bytes as u64).ok_or_else(|| {
            BioFormatsError::InvalidData("MetaMorph STK plane end offset overflow".into())
        })?;
        if end > len {
            return Err(BioFormatsError::InvalidData(format!(
                "MetaMorph STK plane {plane_index} is truncated: need bytes {offset}..{end}, file length {len}"
            )));
        }
        let mut out = vec![0u8; plane_bytes];
        file.seek(SeekFrom::Start(offset))
            .map_err(BioFormatsError::Io)?;
        file.read_exact(&mut out).map_err(BioFormatsError::Io)?;
        // On-disk RGB data is chunky (RGBRGB…); Bio-Formats exposes STK planes
        // de-interleaved (isInterleaved() == false), i.e. planar RRR…GGG…BBB.
        if samples > 1 {
            let mut planar = vec![0u8; plane_bytes];
            for c in 0..samples {
                for px in 0..pixel_count {
                    let dst = (c * pixel_count + px) * bps;
                    let src = (px * samples + c) * bps;
                    planar[dst..dst + bps].copy_from_slice(&out[src..src + bps]);
                }
            }
            return Ok(planar);
        }
        Ok(out)
    }

    /// Crop a region from a full planar plane (RRR…GGG…BBB), keeping the planar
    /// layout. Each sample sub-plane is cropped independently and concatenated.
    fn crop_planar_plane(
        meta: &ImageMetadata,
        full: &[u8],
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let samples = if meta.is_rgb {
            meta.size_c.max(1) as usize
        } else {
            1
        };
        if samples <= 1 {
            return crop_full_plane("MetaMorph STK", full, meta, 1, x, y, w, h);
        }
        let bps = meta.pixel_type.bytes_per_sample();
        let sub_len = (meta.size_x as usize) * (meta.size_y as usize) * bps;
        let mut out = Vec::with_capacity(samples * (w as usize) * (h as usize) * bps);
        for c in 0..samples {
            let start = c * sub_len;
            let sub = full.get(start..start + sub_len).ok_or_else(|| {
                BioFormatsError::InvalidData("MetaMorph STK plane too short".into())
            })?;
            out.extend(crop_full_plane("MetaMorph STK", sub, meta, 1, x, y, w, h)?);
        }
        Ok(out)
    }
}

impl Default for MetamorphReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for MetamorphReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                let e = e.to_ascii_lowercase();
                e == "stk" || e == "nd" || e == "scan" || e == "tif" || e == "tiff"
            })
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
        // STK is a TIFF; we rely on extension detection
        false
    }

    fn set_metadata_options(&mut self, options: crate::common::metadata::MetadataOptions) {
        self.inner.set_metadata_options(options);
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        // Determine whether we were given an .nd/.scan companion or an STK.
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let is_nd_entry = matches!(ext.as_deref(), Some("nd") | Some("scan"));

        // Resolve the .nd file and the STK file to initialize the inner reader.
        let (nd_file, stk_path): (Option<PathBuf>, PathBuf) = if is_nd_entry {
            // Given an .nd file: find an associated STK in the same directory
            // (Java: scan the directory for `<prefix>` + `` / `_w` / `_s` / `_t`).
            let stk = find_first_stk_for_nd(path).ok_or_else(|| {
                BioFormatsError::Format(format!(
                    "MetaMorph: no STK file found alongside {}",
                    path.display()
                ))
            })?;
            (Some(path.to_path_buf()), stk)
        } else if self.can_look_for_nd {
            // Given an STK: look for a sibling .nd file (Java initFile:430,
            // gated on canLookForND).
            (find_nd_file(path), path.to_path_buf())
        } else {
            // Constituent STK reader: never re-resolve the .nd.
            (None, path.to_path_buf())
        };

        // Build single-STK base metadata from the (first) STK file.
        let (base_meta, _mm_planes) = self.init_single_stk(&stk_path)?;

        // If a companion .nd describes a multi-file group, assemble the series.
        if let Some(nd) = nd_file {
            if let Ok(text) = read_nd_text(&nd) {
                let info = parse_nd(&text);
                let grid = build_nd_grid(
                    &nd,
                    &info,
                    (base_meta.size_z, base_meta.size_c, base_meta.size_t),
                );
                if grid.stks.iter().any(|s| s.iter().any(|f| f.is_some())) {
                    self.build_series_from_grid(nd, base_meta.clone(), grid, &info)?;
                }
            }
        }

        if self.stks.is_none() {
            // Single-file STK path: one series.
            // OME image name for a standalone STK is the empty string (Java
            // makeImageName returns "" with no stage names / channel grid).
            self.image_name = Some(String::new());
            let (px, py, pz) = read_metamorph_physical_sizes(&stk_path);
            self.phys_x = px;
            self.phys_y = py;
            self.phys_z = pz;
            self.metas = vec![base_meta.clone()];
            self.series = 0;
            self.nd_filename = None;
            self.meta = Some(base_meta);
        }
        self.path = Some(stk_path);

        // Java initFile "check stage labels for plate data": stage labels (this
        // file's UIC4 labels, else the .nd stage names) that each name a
        // distinct well make the dataset HCS.
        let stage_labels = if self.data.stage_labels.is_empty() {
            self.nd_stage_names.clone()
        } else {
            self.data.stage_labels.clone()
        };
        let mut wells: Vec<(u32, u32)> = Vec::new();
        let mut is_hcs = !stage_labels.is_empty()
            && self
                .stks
                .as_ref()
                .is_none_or(|stks| stage_labels.len() == stks.len());
        if is_hcs {
            for label in &stage_labels {
                match get_well_coords(label) {
                    Some(coords) if !wells.contains(&coords) => wells.push(coords),
                    _ => {
                        is_hcs = false;
                        break;
                    }
                }
            }
        }
        let rows = wells.iter().map(|w| w.0 + 1).max().unwrap_or(0);
        let cols = wells.iter().map(|w| w.1 + 1).max().unwrap_or(0);
        if is_hcs && rows > 0 && cols > 0 && self.metas.len() != wells.len() {
            // One single-plane series per well; series s is plane s.
            let mut c = self.metas[0].clone();
            c.size_z = 1;
            c.size_t = 1;
            c.image_count = 1;
            self.metas = (0..wells.len())
                .map(|s| {
                    let mut to_add = c.clone();
                    if s > 0 {
                        to_add.series_metadata.clear();
                    }
                    to_add
                })
                .collect();
            self.meta = Some(c);
            self.series_to_ifd = true;
        }
        if is_hcs && rows > 0 && cols > 0 {
            self.stage_labels = stage_labels;
            self.wells = wells;
            self.plate_size = (rows, cols);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.stks = None;
        self.metas.clear();
        self.series = 0;
        self.nd_filename = None;
        self.bizarre_multichannel = false;
        self.image_name = None;
        self.nd_stage_names.clear();
        self.nd_wave_names.clear();
        self.first_series_channels.clear();
        self.nd_creation_time = None;
        self.nd_step_size = None;
        self.per_series_stage.clear();
        self.series_to_ifd = false;
        self.stage_labels.clear();
        self.wells.clear();
        self.plate_size = (0, 0);
        self.phys_x = None;
        self.phys_y = None;
        self.phys_z = None;
        self.data = MetamorphData::default();
        self.stk_readers.clear();
        self.open_files = 0;
        let _ = self.inner.close();
        Ok(())
    }

    fn series_count(&self) -> usize {
        self.metas.len()
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.metas.is_empty() {
            return Err(BioFormatsError::NotInitialized);
        }
        if s >= self.metas.len() {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        self.series = s;
        if let Some(m) = self.metas.get(s) {
            self.meta = Some(m.clone());
        }
        Ok(())
    }

    fn series(&self) -> usize {
        self.series
    }

    fn metadata(&self) -> &ImageMetadata {
        self.metas
            .get(self.series)
            .or(self.meta.as_ref())
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let count = self
            .metas
            .get(self.series)
            .map(|m| m.image_count)
            .or_else(|| self.meta.as_ref().map(|m| m.image_count))
            .unwrap_or(0);
        if plane_index >= count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        // Multi-file .nd series: read from the constituent STK grid.
        if let Some(bytes) = self.open_grid_plane(plane_index)? {
            return Ok(bytes);
        }
        // Java seriesToIFD: series s of an HCS STK is plane s of the file.
        let (plane_index, count) = if self.series_to_ifd {
            (self.series as u32, self.metas.len() as u32)
        } else {
            (plane_index, count)
        };
        let inner_count = self.inner.metadata().image_count;
        // Planes map 1:1 to the inner TIFF reader only when it exposes a
        // distinct IFD for every plane (true multi-IFD STK). When the STK packs
        // all planes as strips in a single IFD, read every plane (including
        // plane 0) from the concatenated strip data so RGB de-interleaving and
        // per-plane stride stay consistent across planes.
        if inner_count >= count {
            return self.inner.open_bytes(plane_index);
        }
        self.read_concatenated_plane(plane_index)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let count = self
            .metas
            .get(self.series)
            .map(|m| m.image_count)
            .or_else(|| self.meta.as_ref().map(|m| m.image_count))
            .unwrap_or(0);
        if plane_index >= count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        // For .nd series, crop the full grid plane.
        if self.stks.is_some() {
            let full = self.open_bytes(plane_index)?;
            let meta = self.metas.get(self.series).unwrap();
            return crop_full_plane("MetaMorph STK", &full, meta, 1, x, y, w, h);
        }
        // Java seriesToIFD: series s of an HCS STK is plane s of the file.
        let (plane_index, count) = if self.series_to_ifd {
            (self.series as u32, self.metas.len() as u32)
        } else {
            (plane_index, count)
        };
        let inner_count = self.inner.metadata().image_count;
        if inner_count >= count {
            return self.inner.open_bytes_region(plane_index, x, y, w, h);
        }
        // Crop from the concatenated-strip plane (planar RGB layout).
        let full = self.read_concatenated_plane(plane_index)?;
        let meta = self.meta.as_ref().unwrap();
        Self::crop_planar_plane(meta, &full, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self
            .metas
            .get(self.series)
            .or(self.meta.as_ref())
            .ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.metadata();
        if std::ptr::eq(meta, crate::common::reader::uninitialized_metadata()) {
            return None;
        }
        // Java initFile's MetadataStore loop. The single-file HCS split
        // (seriesToIFD, one series per well) keeps its own projection below.
        if self.stks.is_some() || self.wells.is_empty() {
            use crate::common::ome_metadata::{
                create_lsid, OmeLightSource, OmeObjective, OmePlane,
            };
            let stks = self.stks.as_ref();
            // Java waveNames: the .nd WaveName list, else readPlaneData's
            // `_IllumSetting_` values.
            let wave_names = if stks.is_some() {
                &self.nd_wave_names
            } else {
                &self.data.wave_names
            };
            use crate::formats::gpl::metamorph_handler::{
                parse_xml, sanitize_xml, MetamorphHandler,
            };
            // Java initFile, from `MetadataStore store = makeFilterMetadata()`.
            let instrument_id = create_lsid("Instrument", &[0]);
            let detector_id = create_lsid("Detector", &[0, 0]);
            let mut ome = crate::common::ome_metadata::OmeMetadata::default();
            ome.instruments
                .push(crate::common::ome_metadata::OmeInstrument {
                    id: Some(instrument_id),
                    detectors: vec![crate::common::ome_metadata::OmeDetector {
                        id: Some(detector_id.clone()),
                        detector_type: Some("Other".to_string()),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            let series_count = self.metas.len();

            let is_hcs = !self.wells.is_empty();
            let stage_labels = &self.stage_labels;

            // Java reader fields that the series loop reads and updates.
            let mut size_x = self.phys_x;
            let mut size_y = self.phys_y;
            let mut step_size = self.nd_step_size.unwrap_or(0.0);
            let mut binning = self.data.binning.clone();
            let mut gain = self.data.gain;
            let mut wave: Option<Vec<f64>> =
                (!self.data.em_wavelength.is_empty()).then(|| self.data.em_wavelength.clone());
            let exposure_time = self.data.exposure_time;
            let mut next_objective = 0usize;
            let mut handler = MetamorphHandler::new();

            for (i, series_meta) in self.metas.iter().enumerate() {
                // do not reparse the same XML for every well
                if i == 0 || !is_hcs {
                    handler =
                        MetamorphHandler::with_metadata(Some(series_meta.series_metadata.clone()));
                }

                let mut comment = self.get_first_comment(i);
                if i == 0 || !is_hcs {
                    if let Some(c) = comment.as_deref().filter(|c| c.starts_with("<MetaData>")) {
                        parse_xml(&sanitize_xml(c), &mut handler);
                    }
                }

                let mut image_ome =
                    crate::common::ome_metadata::OmeMetadata::from_image_metadata(series_meta);
                let Some(image) = image_ome.images.first_mut() else {
                    continue;
                };
                let series_index = i;
                // Java makeImageName(i).trim().
                let mut name = String::new();
                let stage_names = &self.nd_stage_names;
                if !stage_names.is_empty() && series_count >= stage_names.len() {
                    let stage_position = series_index / (series_count / stage_names.len());
                    if let Some(stage) = stage_names.get(stage_position) {
                        name = format!("Stage{} {}", stage_position + 1, stage);
                    }
                }
                let mut image_name = None;
                if stage_names.is_empty() || stage_names.len() != series_count {
                    if !name.is_empty() {
                        name.push_str("; ");
                    }
                    for (c, first) in self.first_series_channels.iter().enumerate() {
                        if *first == (series_index % 2 == 0) && c < self.nd_wave_names.len() {
                            name.push_str(&self.nd_wave_names[c]);
                            name.push('/');
                        }
                    }
                    if !name.is_empty() {
                        name.pop();
                        image_name = Some(name.clone());
                    }
                }
                let image_name = image_name.unwrap_or_else(|| {
                    if name.is_empty() && is_hcs {
                        stage_labels[series_index].clone()
                    } else {
                        name
                    }
                });
                image.name = Some(image_name.trim().to_string());

                // BaseTiffReader's DateTime, replaced by the .nd StartTime
                // (store.setImageAcquisitionDate(.., 0)), is on image 0 only.
                image.acquisition_date = if i == 0 {
                    self.nd_creation_time
                        .as_deref()
                        .and_then(|t| {
                            date_tools::format_date(t, Self::SHORT_DATE_FORMAT, Some("."))
                        })
                        .or_else(|| image.acquisition_date.take())
                } else {
                    None
                };
                image.instrument_ref = Some(0);
                image.description = Some(String::new());

                image.imaging_environment_temperature = Some(handler.temperature);

                if size_x.is_none() {
                    size_x = Some(handler.pixel_size_x);
                }
                if size_y.is_none() {
                    size_y = Some(handler.pixel_size_y);
                }
                image.physical_size_x = size_x.and_then(physical_size);
                image.physical_size_y = size_y.and_then(physical_size);
                if !self.data.z_distances.is_empty() {
                    step_size = self.data.z_distances[0];
                } else {
                    let mut unique_z: Vec<f64> = Vec::new();
                    for idx in 0..self.inner.ifd_count() {
                        let mut z_plane_handler = MetamorphHandler::new();
                        let z_comment = self
                            .inner
                            .ifd(idx)
                            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION));
                        if let Some(z_comment) = z_comment.filter(|c| c.starts_with("<MetaData>")) {
                            parse_xml(&sanitize_xml(z_comment), &mut z_plane_handler);
                        }
                        for z in z_plane_handler.z_positions {
                            if !unique_z.contains(&z) {
                                unique_z.push(z);
                            }
                        }
                    }
                    if unique_z.len() > 1 && unique_z.len() == series_meta.size_z as usize {
                        // BigDecimal divide with MathContext(10, HALF_UP).
                        let z_range = (unique_z[unique_z.len() - 1] - unique_z[0]).abs();
                        let z = z_range / (series_meta.size_z - 1) as f64;
                        step_size = format!("{z:.9e}").parse().unwrap_or(z);
                    }
                }
                image.physical_size_z = physical_size(step_size);

                if handler.lens_na != 0.0 || handler.lens_ri != 0.0 {
                    let objective_id = create_lsid("Objective", &[0, next_objective]);
                    ome.instruments[0].objectives.push(OmeObjective {
                        id: Some(objective_id),
                        lens_na: (handler.lens_na != 0.0).then_some(handler.lens_na),
                        ..Default::default()
                    });
                    image.objective_ref = Some(next_objective);
                    if handler.lens_ri != 0.0 {
                        image.objective_settings_refractive_index = Some(handler.lens_ri);
                    }
                    next_objective += 1;
                }

                // Java initFile channel loop (waveIndex selection).
                let stage_names = &self.nd_stage_names;
                let effective_c = image.channels.len();
                let mut wave_index = 0usize;
                for c in 0..effective_c {
                    if stage_names.len() == series_count {
                        wave_index = c;
                    } else {
                        let s = i % 2;
                        while wave_index < self.first_series_channels.len()
                            && self.first_series_channels[wave_index] == (s == 1)
                        {
                            wave_index += 1;
                        }
                    }

                    let channel = &mut image.channels[c];
                    if let Some(name) = wave_names.get(wave_index) {
                        channel.name = Some(name.trim().to_string());
                    }
                    if handler.binning.is_some() {
                        binning = handler.binning.clone();
                    }
                    channel.detector_settings_binning =
                        binning.as_deref().map(|b| get_binning(b).to_string());
                    if handler.read_out_rate != 0.0 {
                        channel.detector_settings_read_out_rate = Some(handler.read_out_rate);
                        channel.detector_settings_read_out_rate_unit = Some("Hz".to_string());
                    }
                    if gain.is_none() {
                        gain = handler.gain;
                    }
                    channel.detector_settings_gain = gain;
                    channel.detector_ref = Some(detector_id.clone());

                    if wave.is_none() {
                        wave = Some(handler.wavelengths.iter().map(|&w| w as f64).collect());
                    }
                    if let Some(&w) = wave.as_ref().and_then(|wave| wave.get(wave_index)) {
                        if w as i32 >= 1 {
                            // link LightSource to Image
                            let laser_index = ome.instruments[0].light_sources.len();
                            let light_source_id = create_lsid("LightSource", &[0, laser_index]);
                            ome.instruments[0].light_sources.push(OmeLightSource {
                                id: Some(light_source_id.clone()),
                                light_source_type: Some("Laser".to_string()),
                                laser_type: Some("Other".to_string()),
                                laser_medium: Some("Other".to_string()),
                                ..Default::default()
                            });
                            channel.light_source_settings_id = Some(light_source_id);
                            channel.light_source_settings_wavelength = physical_size(w);
                            channel.emission_wavelength = physical_size(w);
                        } else {
                            channel.emission_wavelength = None;
                        }
                    } else {
                        channel.emission_wavelength = None;
                    }
                    wave_index += 1;
                }

                let mut timestamps = handler.timestamps.clone();
                let mut start_date = 0i64;
                if !timestamps.is_empty() {
                    start_date =
                        date_tools::get_time(&timestamps[0], Self::SHORT_DATE_FORMAT, Some("."));
                }

                let position_x = handler.position_x;
                let position_y = handler.position_y;
                // Java mutates the handler's own exposure list.
                if handler.exposures.is_empty() {
                    for _ in 0..series_meta.image_count {
                        handler.exposures.push(exposure_time);
                    }
                } else if handler.exposures.len() == 1 && handler.exposures.len() < effective_c {
                    for c in 1..effective_c {
                        let mut channel_handler = MetamorphHandler::new();
                        let channel_comment = self.get_comment(i, c);
                        if let Some(cc) = channel_comment
                            .as_deref()
                            .filter(|c| c.starts_with("<MetaData>"))
                        {
                            parse_xml(&sanitize_xml(cc), &mut channel_handler);
                        }
                        handler
                            .exposures
                            .push(channel_handler.exposures.first().copied().flatten());
                    }
                }
                let exposure_times = handler.exposures.clone();

                let mut last_file: Option<usize> = None;
                let mut last_ifds: Vec<Ifd> = Vec::new();
                let mut distance = self.data.z_start;
                let (stage_x, stage_y) = self.per_series_stage.get(i).cloned().unwrap_or_default();
                let size_z = series_meta.size_z.max(1) as usize;
                let effective_c = effective_c.max(1);
                let stamps = &self.data.internal_stamps;
                let z_distances = &self.data.z_distances;

                image.planes.clear();
                for p in 0..series_meta.image_count as usize {
                    // getZCTCoords(p) for XYZCT
                    let coords = [
                        p % size_z,
                        (p / size_z) % effective_c,
                        p / (size_z * effective_c),
                    ];
                    let mut delta_t = 0f64;
                    let mut exp_time = exposure_time;
                    let mut xml_z_position: Option<f64> = None;

                    // getIndex(0, c, t) / getSizeZ()
                    let file_index = coords[1] + coords[2] * effective_c;
                    let mut file = match stks {
                        Some(stks) => stks
                            .get(i)
                            .and_then(|f| f.get(file_index))
                            .cloned()
                            .flatten(),
                        None => self.path.clone(),
                    };
                    if let Some(f) = file.as_ref() {
                        if Some(file_index) != last_file {
                            let ifds = File::open(f)
                                .ok()
                                .and_then(|fh| TiffParser::new(BufReader::new(fh)).ok())
                                .and_then(|mut tp| tp.read_ifds().ok())
                                .unwrap_or_default();
                            if !ifds.is_empty() {
                                last_file = Some(file_index);
                                last_ifds = ifds;
                            } else {
                                file = None;
                            }
                        }
                    }
                    if file.is_some() {
                        let last_ifd = &last_ifds[p % last_ifds.len()];
                        if let Some(entry) =
                            last_ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION)
                        {
                            comment = Some(entry.to_string());
                        }
                        if let Some(c) = comment.as_mut() {
                            *c = c.trim().to_string();
                        }
                        if let Some(c) = comment.as_deref().filter(|c| c.starts_with("<MetaData>"))
                        {
                            timestamps = Vec::new();
                            for line in c.split('\n') {
                                let line = line.trim();
                                if !line.starts_with("<prop") {
                                    continue;
                                }
                                let Some(first_quote) = line.find('"').map(|q| q + 1) else {
                                    continue;
                                };
                                let Some(last_quote) = line.rfind('"') else {
                                    continue;
                                };
                                let Some(key_end) =
                                    line[first_quote..].find('"').map(|q| q + first_quote)
                                else {
                                    continue;
                                };
                                let key = &line[first_quote..key_end];
                                let value_start =
                                    line[..last_quote].rfind('"').map(|q| q + 1).unwrap_or(0);
                                let value = &line[value_start..last_quote];
                                if key == "z-position" {
                                    xml_z_position = value.trim().parse::<f64>().ok();
                                } else if key == "acquisition-time-local" {
                                    timestamps.push(value.to_string());
                                }
                            }
                        }
                    }

                    let mut index = 0usize;
                    if !timestamps.is_empty() {
                        if coords[2] < timestamps.len() {
                            index = coords[2];
                        }
                        let ms = date_tools::get_time(
                            &timestamps[index],
                            Self::SHORT_DATE_FORMAT,
                            Some("."),
                        );
                        delta_t = (ms - start_date) as f64 / 1000.0;
                    } else if p < stamps.len() {
                        let delta = stamps[p] - stamps[0];
                        delta_t = delta as f64 / 1000.0;
                        if coords[2] < exposure_times.len() {
                            index = coords[2];
                        }
                    }
                    if index == 0 && p > 0 && !exposure_times.is_empty() {
                        index = coords[1] % exposure_times.len();
                    }
                    if index < exposure_times.len() {
                        exp_time = exposure_times[index];
                    }

                    let plane_position_x = if !stage_x.is_empty() {
                        Some(*stage_x.get(p).unwrap_or(&stage_x[0]))
                    } else if p < self.data.stage_x.len() {
                        Some(self.data.stage_x[p])
                    } else {
                        position_x
                    };
                    let plane_position_y = if !stage_y.is_empty() {
                        Some(*stage_y.get(p).unwrap_or(&stage_y[0]))
                    } else if p < self.data.stage_y.len() {
                        Some(self.data.stage_y[p])
                    } else {
                        position_y
                    };
                    let plane_position_z = if p < z_distances.len() {
                        if p > 0 {
                            if z_distances[p] != 0.0 {
                                distance += z_distances[p];
                            } else {
                                distance += z_distances[0];
                            }
                        }
                        Some(distance)
                    } else {
                        xml_z_position
                    };
                    image.planes.push(OmePlane {
                        the_z: coords[0] as u32,
                        the_c: coords[1] as u32,
                        the_t: coords[2] as u32,
                        delta_t: Some(delta_t),
                        exposure_time: exp_time,
                        position_x: plane_position_x,
                        position_y: plane_position_y,
                        position_z: plane_position_z,
                        // MetamorphReader.java:1291/1295/1828-1829,
                        // MetamorphHandler.java:252/258: every plane
                        // position is in REFERENCEFRAME.
                        position_x_unit: plane_position_x.map(|_| "reference frame".into()),
                        position_y_unit: plane_position_y.map(|_| "reference frame".into()),
                        position_z_unit: plane_position_z.map(|_| "reference frame".into()),
                    });
                }
                ome.images.extend(image_ome.images);
            }
            if is_hcs {
                ome.plates.push(crate::common::ome_metadata::OmePlate {
                    id: Some(create_lsid("Plate", &[0])),
                    name: None,
                    rows: self.plate_size.0,
                    columns: self.plate_size.1,
                    row_naming_convention: Some("letter".to_string()),
                    column_naming_convention: Some("number".to_string()),
                    wells: self
                        .wells
                        .iter()
                        .enumerate()
                        .map(
                            |(series_index, (row, column))| crate::common::ome_metadata::OmeWell {
                                id: Some(create_lsid("Well", &[0, series_index])),
                                row: *row,
                                column: *column,
                                well_samples: vec![crate::common::ome_metadata::OmeWellSample {
                                    id: Some(create_lsid("WellSample", &[0, series_index, 0])),
                                    index: series_index as u32,
                                    image_ref: Some(series_index),
                                    position_x: None,
                                    position_y: None,
                                    ..Default::default()
                                }],
                            },
                        )
                        .collect(),
                    ..Default::default()
                });
            }
            return Some(ome);
        }
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        let detector_id = crate::common::ome_metadata::create_lsid("Detector", &[0, 0]);
        ome.instruments
            .push(crate::common::ome_metadata::OmeInstrument {
                id: Some(crate::common::ome_metadata::create_lsid("Instrument", &[0])),
                detectors: vec![crate::common::ome_metadata::OmeDetector {
                    id: Some(detector_id.clone()),
                    detector_type: Some("Other".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            });
        if let Some(image) = ome.images.first_mut() {
            // Java sets the image name (makeImageName, "" for a standalone STK)
            // and the physical pixel sizes from the UIC calibration tags.
            if let Some(name) = &self.image_name {
                image.name = Some(name.clone());
            }
            if let Some(v) = self.phys_x {
                image.physical_size_x = Some(v);
            }
            if let Some(v) = self.phys_y {
                image.physical_size_y = Some(v);
            }
            if let Some(v) = self.phys_z {
                image.physical_size_z = Some(v);
            }
            image.instrument_ref = Some(0);
            // Java sets DetectorSettings binning (and gain) per channel from the
            // UIC1 CameraBin field / comment Gain (store.setDetectorSettingsBinning
            // / setDetectorSettingsGain). The generic OME builder only surfaces
            // channel name/wavelengths from series_metadata, so apply binning/gain
            // here directly.
            for ch in image.channels.iter_mut() {
                if ch.detector_ref.is_none() {
                    ch.detector_ref = Some(detector_id.clone());
                }
                if ch.detector_settings_binning.is_none() {
                    if let Some(binning) = &self.data.binning {
                        ch.detector_settings_binning = Some(binning.clone());
                    }
                }
                if ch.detector_settings_gain.is_none() {
                    ch.detector_settings_gain = self.data.gain;
                }
            }
            // MetamorphReader.java:1291/1295/1828-1829, MetamorphHandler.java:252/258:
            // every plane position is new Length(.., UNITS.REFERENCEFRAME)
            for plane in &mut image.planes {
                plane.position_x_unit = plane.position_x.map(|_| "reference frame".to_string());
                plane.position_y_unit = plane.position_y.map(|_| "reference frame".to_string());
                plane.position_z_unit = plane.position_z.map(|_| "reference frame".to_string());
            }
        }
        if !self.wells.is_empty() {
            // Java isHCS: image i is named by stageLabels[i] and sits in well i.
            if self.series_to_ifd {
                let first = ome.images[0].clone();
                ome.images = (0..self.metas.len())
                    .map(|s| {
                        let mut image = first.clone();
                        let position_x = self.data.stage_x.get(s).copied();
                        let position_y = self.data.stage_y.get(s).copied();
                        let position_z =
                            (!self.data.z_distances.is_empty()).then_some(self.data.z_start);
                        image.planes = vec![crate::common::ome_metadata::OmePlane {
                            delta_t: Some(0.0),
                            exposure_time: self.data.exposure_time,
                            position_x,
                            position_y,
                            position_z,
                            position_x_unit: position_x.map(|_| "reference frame".into()),
                            position_y_unit: position_y.map(|_| "reference frame".into()),
                            position_z_unit: position_z.map(|_| "reference frame".into()),
                            ..Default::default()
                        }];
                        if s > 0 {
                            image.acquisition_date = None;
                        }
                        image
                    })
                    .collect();
            }
            for (s, image) in ome.images.iter_mut().enumerate() {
                image.name = self.stage_labels.get(s).cloned();
            }
            ome.plates.push(crate::common::ome_metadata::OmePlate {
                id: Some(crate::common::ome_metadata::create_lsid("Plate", &[0])),
                name: None,
                rows: self.plate_size.0,
                columns: self.plate_size.1,
                row_naming_convention: Some("letter".to_string()),
                column_naming_convention: Some("number".to_string()),
                wells: self
                    .wells
                    .iter()
                    .enumerate()
                    .map(|(s, (row, column))| crate::common::ome_metadata::OmeWell {
                        id: Some(crate::common::ome_metadata::create_lsid("Well", &[0, s])),
                        row: *row,
                        column: *column,
                        well_samples: vec![crate::common::ome_metadata::OmeWellSample {
                            id: Some(crate::common::ome_metadata::create_lsid(
                                "WellSample",
                                &[0, s, 0],
                            )),
                            index: s as u32,
                            image_ref: Some(s),
                            position_x: None,
                            position_y: None,
                            ..Default::default()
                        }],
                    })
                    .collect(),
                ..Default::default()
            });
        }
        Some(ome)
    }
}

/// Find the first STK/TIFF file in the `.nd` file's directory whose name starts
/// with the `.nd` prefix and continues with `` / `_w` / `_s` / `_t` (Java
/// initFile's `.nd` entry branch).
fn find_first_stk_for_nd(nd_path: &Path) -> Option<PathBuf> {
    let dir = nd_path.parent()?;
    let stem = nd_path.file_stem().and_then(|s| s.to_str())?;
    let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = match p.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => return false,
            };
            let lower = name.to_ascii_lowercase();
            if !(lower.ends_with(".stk") || lower.ends_with(".tif") || lower.ends_with(".tiff")) {
                return false;
            }
            if !name.starts_with(stem) {
                return false;
            }
            let rest = &name[stem.len()..];
            let middle = match rest.rfind('.') {
                Some(i) => &rest[..i],
                None => rest,
            };
            middle.is_empty()
                || middle.starts_with("_w")
                || middle.starts_with("_s")
                || middle.starts_with("_t")
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

impl MetamorphReader {
    /// Java `MetamorphReader.getFirstComment(int i)`.
    fn get_first_comment(&self, i: usize) -> Option<String> {
        self.get_comment(i, 0)
    }

    /// Java `MetamorphReader.getComment(int i, int no)`: the first IFD's
    /// comment of `stks[i][no]`, else of this reader's first IFD.
    fn get_comment(&self, i: usize, no: usize) -> Option<String> {
        if let Some(file) = self
            .stks
            .as_ref()
            .and_then(|stks| stks.get(i))
            .and_then(|row| row.get(no))
            .and_then(Option::as_ref)
        {
            return File::open(file)
                .ok()
                .and_then(|f| TiffParser::new(BufReader::new(f)).ok())
                .and_then(|mut tp| {
                    let offset = tp.first_ifd_offset;
                    tp.read_ifd(offset).ok()
                })
                .and_then(|(ifd, _)| {
                    ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION)
                        .map(str::to_string)
                });
        }
        self.inner
            .ifd(0)
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
            .map(str::to_string)
    }
}

/// Adapter for `MetadataTools.getBinning` (ome-xml `BinningEnumHandler`):
/// `1x1`, `2x2`, `4x4`, `8x8` (case-insensitive, whitespace ignored); anything
/// else is `Other`.
fn get_binning(value: &str) -> &'static str {
    let value: String = value
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    match value.as_str() {
        "1x1" => "1x1",
        "2x2" => "2x2",
        "4x4" => "4x4",
        "8x8" => "8x8",
        _ => "Other",
    }
}

impl MetamorphReader {
    /// Build per-series core metadata + the `stks` grid from a parsed `.nd`
    /// grid, cloning the single-STK base metadata for sizing (Java initFile's
    /// `newCore` block).
    fn build_series_from_grid(
        &mut self,
        nd: PathBuf,
        base_meta: ImageMetadata,
        grid: NdGrid,
        info: &NdInfo,
    ) -> Result<()> {
        // Determine X/Y (and pixel type) from the first valid STK in the grid.
        let first = grid
            .stks
            .iter()
            .flat_map(|s| s.iter())
            .flatten()
            .next()
            .cloned();
        let mut probe_meta = base_meta.clone();
        if let Some(f) = &first {
            let (m, _) = self.init_single_stk(f)?;
            probe_meta = m;
            let (px, py, pz) = read_metamorph_physical_sizes(f);
            self.phys_x = px;
            self.phys_y = py;
            self.phys_z = pz;
        }

        let mut size_x = probe_meta.size_x;
        if grid.bizarre_multichannel {
            size_x /= 2;
        }
        let size_z = grid.size_z;
        let size_c = grid.size_c;
        let size_t = grid.size_t;
        let rgb_mult = if probe_meta.is_rgb { 3 } else { 1 };
        // Java MetamorphReader.java:751-754 computes imageCount = sizeZ*sizeC*sizeT
        // *before* `if (isRGB) sizeC *= 3` — RGB samples are interleaved within a
        // single plane, so they must not be folded into the plane count.
        let image_count = size_z * size_c * size_t;

        let series_count = grid.stks.len().max(1);
        let mut metas: Vec<ImageMetadata> = Vec::with_capacity(series_count);
        for s in 0..series_count {
            let mut sm = probe_meta.series_metadata.clone();
            sm.insert(
                "format".into(),
                MetadataValue::String("MetaMorph STK".into()),
            );
            sm.insert(
                "ndFilename".into(),
                MetadataValue::String(nd.to_string_lossy().into_owned()),
            );
            sm.insert("series".into(), MetadataValue::Int(s as i64));
            metas.push(ImageMetadata {
                size_x,
                size_z,
                size_c: size_c * rgb_mult,
                size_t,
                image_count,
                dimension_order: DimensionOrder::XYZCT,
                is_interleaved: false,
                series_metadata: sm,
                ..probe_meta.clone()
            });
        }

        // Java MetamorphReader.java:776-789 — the differing-Z doubling case
        // (`stks.length > nstages`) gives each series-pair its own sizeC/sizeZ
        // derived from the actual file counts, then recomputes imageCount.
        if series_count as i32 > grid.nstages && grid.stks.len() > 1 {
            // hasZ.size() > 1 && hasZ.get(1) && base sizeZ == 1 ? zc : 1
            let midx_size_z = if grid.wave_do_z.len() > 1 && grid.wave_do_z[1] && grid.size_z == 1 {
                grid.zc.max(1) as u32
            } else {
                1u32
            };
            for j in 0..grid.stages_count.max(1) as usize {
                let pidx = j * 2;
                let idx = j * 2 + 1;
                if idx >= metas.len() {
                    break;
                }
                let p_files = grid.stks[pidx].len() as u32;
                let m_files = grid.stks[idx].len() as u32;
                let p_size_t = metas[pidx].size_t.max(1);
                let m_size_t = metas[idx].size_t.max(1);

                let p_size_c = (p_files / p_size_t).max(1);
                metas[pidx].size_c = p_size_c;
                metas[pidx].image_count = p_size_c * p_size_t * metas[pidx].size_z.max(1);

                let m_size_c = (m_files / m_size_t).max(1);
                metas[idx].size_c = m_size_c;
                metas[idx].size_z = midx_size_z;
                metas[idx].image_count = m_size_c * m_size_t * midx_size_z;
            }
        }

        self.bizarre_multichannel = grid.bizarre_multichannel;
        self.stk_readers = grid
            .stks
            .iter()
            .map(|row| (0..row.len()).map(|_| None).collect())
            .collect();
        self.open_files = 0;
        self.stks = Some(grid.stks);
        self.metas = metas;
        self.nd_stage_names = info.stage_names.clone();
        self.nd_wave_names = info.wave_names.clone();
        self.first_series_channels = grid.first_series_channels.clone();
        self.nd_creation_time = info.creation_time.clone();
        self.nd_step_size = info.z_step_size;
        // Java initFile: perSeriesStageX/Y[i] = stage positions of stks[i][0].
        self.per_series_stage = self
            .stks
            .iter()
            .flatten()
            .map(|row| {
                let Some(Some(file)) = row.first() else {
                    return (Vec::new(), Vec::new());
                };
                let Ok(data) = read_uic_bytes(file) else {
                    return (Vec::new(), Vec::new());
                };
                let ifd = File::open(file).ok().and_then(|f| {
                    TiffParser::new(BufReader::new(f))
                        .ok()
                        .and_then(|mut p| p.read_ifd(p.first_ifd_offset).ok())
                });
                let Some((ifd, _)) = ifd else {
                    return (Vec::new(), Vec::new());
                };
                let planes = read_uic_plane_count(&data).ok().flatten().unwrap_or(1);
                let mm = read_metamorph_data(&data, &ifd, planes);
                (mm.stage_x, mm.stage_y)
            })
            .collect();
        self.series = 0;
        self.nd_filename = Some(nd);
        self.meta = self.metas.first().cloned();
        Ok(())
    }

    /// Derive single-STK base metadata (the original single-file path), returning
    /// it along with the `mmPlanes` count.
    fn init_single_stk(&mut self, path: &Path) -> Result<(ImageMetadata, u32)> {
        // Try to read plane count from UIC1Tag
        // The UIC tables, read once (without the pixel data) for every parser.
        let data = read_uic_bytes(path)?;
        let uic_planes = read_uic_plane_count(&data).unwrap_or(None);

        // Open with inner TIFF reader
        // Java: MetamorphReader extends BaseTiffReader.
        self.inner.set_base_tiff_metadata(true);
        self.inner.set_id(path)?;

        // Select the series with the largest image dimensions
        let n_series = self.inner.series_count();
        let mut best_series = 0usize;
        let mut best_pixels = 0u64;
        for s in 0..n_series {
            let _ = self.inner.set_series(s);
            let m = self.inner.metadata();
            let px = m.size_x as u64 * m.size_y as u64;
            if px > best_pixels {
                best_pixels = px;
                best_series = s;
            }
        }
        let _ = self.inner.set_series(best_series);
        let tiff_meta = self.inner.metadata().clone();

        // mmPlanes: UIC1 plane count if present, else the TIFF IFD count.
        let mm_planes = uic_planes.unwrap_or(tiff_meta.image_count).max(1);

        let first_ifd = File::open(path).ok().and_then(|f| {
            let buf = BufReader::new(f);
            TiffParser::new(buf)
                .ok()
                .and_then(|mut p| p.read_ifd(p.first_ifd_offset).ok())
                .map(|(ifd, _)| ifd)
        });
        // Java initStandardMetadata: parseUIC2Tags, parseUIC4Tags and
        // parseUIC1Tags, which also leave core sizeZ behind.
        let mut mm = first_ifd
            .as_ref()
            .map(|ifd| read_metamorph_data(&data, ifd, mm_planes))
            .unwrap_or_default();

        // Parse UIC2/UIC3 for the Z/C/T structure (Java MetamorphReader).
        let uic_dims = first_ifd
            .as_ref()
            .and_then(|ifd| read_uic_dims(&data, ifd, mm_planes, mm.size_z));

        let rgb_channels = if tiff_meta.is_rgb { 3 } else { 1 };
        let tiff_c = tiff_meta.size_c.max(1);

        let (image_count, mut size_z, uic_size_c) = match &uic_dims {
            Some(d) => (d.image_count.max(1), d.size_z.max(1), d.size_c.max(1)),
            None => (mm_planes, mm_planes, tiff_c),
        };
        // If the TIFF already reports more than one channel, respect it.
        let mut size_c = if tiff_c > 1 { tiff_c } else { uic_size_c };

        // sizeT = imageCount / (sizeZ * (sizeC / rgbChannels)), with Java's
        // reconciliation fallbacks.
        let effective_c = (size_c / rgb_channels).max(1);
        let mut size_t = (image_count / (size_z * effective_c).max(1)).max(1);
        if size_t * size_z * effective_c != image_count {
            size_t = 1;
            size_z = (image_count / effective_c).max(1);
        }

        // If '_t' is present in the file name and sizeT > 1, swap Z and T.
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if fname.contains("_t") && size_t > 1 {
            std::mem::swap(&mut size_z, &mut size_t);
        }
        if size_z == 0 {
            size_z = 1;
        }
        if size_t == 0 {
            size_t = 1;
        }
        // Final consistency check.
        let check_c = if tiff_meta.is_rgb { 1 } else { size_c };
        if size_z * size_t * check_c != image_count {
            size_z = image_count;
            size_t = 1;
            if !tiff_meta.is_rgb {
                size_c = 1;
            }
        }

        let mut meta_map: HashMap<String, MetadataValue> = tiff_meta.series_metadata.clone();
        meta_map.insert(
            "format".into(),
            MetadataValue::String("MetaMorph STK".into()),
        );
        meta_map.extend(read_metamorph_original_metadata(path).unwrap_or_default());
        // Per-plane UIC2/UIC3 metadata (z-distances, creation timestamps,
        // wavelengths), mirroring Java parseUIC2Tags / UIC3 handling.
        // Java BaseTiffReader.initMetadataStore: the DateTime tag, formatted
        // with DATE_FORMATS, is image 0's acquisition date.
        let creation_date = first_ifd
            .as_ref()
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::DATE_TIME))
            .and_then(|d| {
                date_tools::format_date_formats(
                    d.trim_end_matches('\0'),
                    &crate::tiff::DATE_FORMATS,
                    Some("."),
                )
            });
        if let Some(date) = creation_date {
            meta_map.insert("acquisition_date".into(), MetadataValue::String(date));
        }

        // Java initStandardMetadata: parse (mangle) the TIFF comment into
        // key/value series metadata; "Exposure", "Bit Depth", "Gain" and
        // "wavelength" also feed the reader state.
        let mut bits_per_pixel = tiff_meta.bits_per_pixel;
        let descr = first_ifd
            .as_ref()
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
            .map(|d| d.to_string());
        if let Some(descr) = descr {
            let lines: Vec<&str> = descr.split('\n').collect();
            let mut sb = String::new();
            for (i, raw_line) in lines.iter().enumerate() {
                let mut line = raw_line.trim();
                if line.starts_with('<') && line.ends_with('>') {
                    // XML comment; this will have already been parsed.
                    break;
                }
                let Some(mut colon) = line.find(':') else {
                    if !line.is_empty() {
                        sb.push_str(line);
                        sb.push_str("  ");
                    }
                    continue;
                };
                let mut descr_value = None;
                if i == 0 {
                    // first line could be mangled; make a reasonable guess
                    let dot = line[..colon].rfind('.');
                    if let Some(dot) = dot {
                        descr_value = Some(&line[..dot + 1]);
                    }
                    let skip = dot.map(|d| d + 1).unwrap_or(0);
                    line = &line[skip..];
                    colon -= skip;
                }
                if let Some(v) = descr_value {
                    sb.push_str(v);
                    if !v.ends_with('.') {
                        sb.push('.');
                    }
                    sb.push_str("  ");
                }
                let key = &line[..colon];
                let mut value = line[colon + 1..].trim().to_string();
                meta_map.insert(key.to_string(), MetadataValue::String(value.clone()));
                if key == "Exposure" {
                    if let Some(eq) = value.find('=') {
                        value = value[eq + 1..].trim().to_string();
                    }
                    if let Some(sp) = value.find(' ') {
                        value.truncate(sp);
                    }
                    if let Ok(exposure) = value.replace(',', ".").parse::<f64>() {
                        mm.exposure_time = Some(exposure / 1000.0);
                    }
                } else if key == "Bit Depth" {
                    if let Some(dash) = value.find('-') {
                        value.truncate(dash);
                    }
                    if let Ok(bits) = value.parse::<u16>() {
                        bits_per_pixel = bits;
                    }
                } else if key == "Gain" {
                    if let Some(space) = value.find(' ') {
                        let next = value[space + 1..]
                            .find(' ')
                            .map(|n| n + space + 1)
                            .unwrap_or(value.len());
                        if let Ok(gain) = value[space..next].trim().parse::<f64>() {
                            mm.gain = Some(gain);
                        }
                    }
                } else if key.eq_ignore_ascii_case("wavelength") {
                    if let Ok(wave) = value.trim().parse::<f64>() {
                        if mm.em_wavelength.is_empty() {
                            mm.em_wavelength.push(wave);
                        } else {
                            mm.em_wavelength[0] = wave;
                        }
                    }
                }
            }
            let comment = sb.trim();
            if !comment.is_empty() {
                meta_map.insert("Comment".into(), MetadataValue::String(comment.to_string()));
            }
        }

        if let Some(ifd) = first_ifd.as_ref() {
            meta_map.extend(parse_uic_per_plane_metadata(&data, ifd, mm_planes));
            // Parse the per-file UIC1/UIC4 data fields (image name/date, binning,
            // stage positions, absolute Z, stage labels, emission wavelengths),
            // mirroring Java parseUIC1Tags / parseUIC4Tags. Surface them both as
            // Java's named series-metadata keys and as the generic OME keys the
            // OmeMetadata builder consumes (plane positions/exposure, channel
            // emission/detector settings).
            emit_metamorph_data_metadata(&mm, mm_planes, image_count, size_c, &mut meta_map);
            self.data = std::mem::take(&mut mm);
        }
        if let Some(n) = uic_planes {
            meta_map.insert("uic_plane_count".into(), MetadataValue::Int(n as i64));
        }

        let meta = ImageMetadata {
            size_z,
            size_c,
            size_t,
            image_count,
            // Single-file STK keeps the MinimalTiffReader default order
            // (XYCZT). Only the multi-file .nd path uses XYZCT (Java
            // MetamorphReader.java:755 vs the inherited TIFF default).
            dimension_order: DimensionOrder::XYCZT,
            bits_per_pixel,
            series_metadata: meta_map,
            ..tiff_meta
        };

        Ok((meta, mm_planes))
    }

    /// Resolve and read a plane from the `.nd` series grid (Java openBytes when
    /// `stks != null`). Maps the plane index to a constituent STK file and the
    /// plane within it.
    fn open_grid_plane(&mut self, plane_index: u32) -> Result<Option<Vec<u8>>> {
        let stks = match &self.stks {
            Some(s) => s,
            None => return Ok(None),
        };
        let series = self.series;
        let meta = self
            .metas
            .get(series)
            .ok_or(BioFormatsError::NotInitialized)?;
        let size_z = meta.size_z.max(1);
        let size_c = meta.size_c.max(1);
        let bizarre = self.bizarre_multichannel;
        let row = stks.get(series).ok_or(BioFormatsError::NotInitialized)?;
        if row.is_empty() {
            return Ok(None);
        }
        // ndx = no / sizeZ; plane within the file = no % sizeZ (Java openBytes).
        // For XYZCT, no = z + sizeZ*(c + sizeC*t), so no/sizeZ = c + sizeC*t.
        let (mut ndx, plane) = if row.len() == 1 {
            (0usize, plane_index)
        } else {
            ((plane_index / size_z) as usize, plane_index % size_z)
        };

        // bizarreMultichannelAcquisition ("Both lasers" / DUAL): the two
        // channels are stored side by side in a single file at channel 0.
        // Java MetamorphReader.java:303-305 forces channel 0 in the file index
        // (ndx = getIndex(z, 0, t) / sizeZ); :322-324 crops the correct half.
        let mut channel = 0u32;
        if bizarre && row.len() != 1 {
            let rem = plane_index / size_z;
            channel = rem % size_c;
            let t = rem / size_c;
            // getIndex(z, 0, t) = z + sizeZ*sizeC*t; / sizeZ = sizeC*t (z < sizeZ).
            ndx = (size_c * t) as usize;
        }

        let file = match row.get(ndx).and_then(|f| f.clone()) {
            Some(f) => f,
            // Missing file: return a blank plane (Java returns the buffer as-is).
            None => {
                return Ok(Some(vec![
                    0u8;
                    Self::plane_byte_count(
                        meta,
                        meta.size_x,
                        meta.size_y
                    )?
                ]));
            }
        };
        // Constituent STK reader: do not re-resolve the .nd (Java
        // setCanLookForND(false), MetamorphReader.java:801,811). Java keeps
        // stkReaders[series][ndx] and setId is a no-op for the current file.
        let reader = self.stk_readers[series][ndx].get_or_insert_with(|| {
            let mut reader = Box::new(MetamorphReader::new());
            reader.can_look_for_nd = false;
            reader
        });
        if reader.path.as_deref() != Some(file.as_path()) {
            self.open_files += 1;
            reader.set_id(&file)?;
        }
        let inner = reader.metadata().image_count.max(1);
        let result = if bizarre {
            // The constituent file is 2*sizeX wide; channel 0 is the left half
            // (x), channel 1 is the right half (x + sizeX). Read the full
            // constituent plane and crop the appropriate sizeX-wide half.
            let crop_w = meta.size_x;
            let crop_h = meta.size_y;
            let real_x = if channel == 0 { 0 } else { crop_w };
            let full = reader.open_bytes(plane % inner)?;
            let full_meta = reader.metadata();
            crop_full_plane(
                "MetaMorph STK",
                &full,
                full_meta,
                1,
                real_x,
                0,
                crop_w,
                crop_h,
            )
        } else {
            reader.open_bytes(plane % inner)
        };

        // Java openBytes `finally`: close after the file's last plane, or when
        // too many constituent files are open.
        if plane % inner == inner - 1 || self.open_files > 128 {
            let _ = reader.close();
            self.open_files = self.open_files.saturating_sub(1);
        }
        result.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiff::ifd::{Ifd, IfdValue};

    fn metadata_str<'a>(
        metadata: &'a HashMap<String, MetadataValue>,
        key: &str,
    ) -> Option<&'a str> {
        match metadata.get(key) {
            Some(MetadataValue::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    #[test]
    fn metamorph_name_detection_includes_java_tiff_suffixes() {
        let reader = MetamorphReader::new();
        assert!(reader.is_this_type_by_name(Path::new("classic.stk")));
        assert!(reader.is_this_type_by_name(Path::new("classic.tif")));
        assert!(reader.is_this_type_by_name(Path::new("classic.tiff")));
        assert!(reader.is_this_type_by_name(Path::new("dataset.nd")));
        assert!(reader.is_this_type_by_name(Path::new("dataset.scan")));
        assert!(!reader.is_this_type_by_name(Path::new("plain.png")));
    }

    #[test]
    fn metamorph_uic4_metadata_preserves_raw_and_key_values() {
        let mut ifd = Ifd::default();
        ifd.entries.insert(
            UIC4_TAG,
            IfdValue::Ascii("Exposure=12.5\r\nBinning = 2x2\0Comment=live cells".into()),
        );

        let metadata = parse_uic4_metadata(&ifd);

        assert_eq!(
            metadata_str(&metadata, "metamorph.uic4.Exposure"),
            Some("12.5")
        );
        assert_eq!(
            metadata_str(&metadata, "metamorph.uic4.Binning"),
            Some("2x2")
        );
        assert_eq!(
            metadata_str(&metadata, "metamorph.uic4.Comment"),
            Some("live cells")
        );
        assert!(metadata_str(&metadata, "metamorph.uic4.raw")
            .is_some_and(|raw| raw.contains("Exposure=12.5")));
    }

    #[test]
    fn metamorph_uic4_metadata_accepts_undefined_bytes() {
        let mut ifd = Ifd::default();
        ifd.entries.insert(
            UIC4_TAG,
            IfdValue::Undefined(b"Objective=40x;Wavelength=488".to_vec()),
        );

        let metadata = parse_uic4_metadata(&ifd);

        assert_eq!(
            metadata_str(&metadata, "metamorph.uic4.Objective"),
            Some("40x")
        );
        assert_eq!(
            metadata_str(&metadata, "metamorph.uic4.Wavelength"),
            Some("488")
        );
    }

    #[test]
    fn metamorph_decode_time_formats_hms_ms() {
        // 1 hour + 2 min + 3 sec + 4 ms = 3_723_004 ms.
        let millis = (3600 + 120 + 3) * 1000 + 4;
        assert_eq!(decode_time(millis), "01:02:03:004");
        assert_eq!(decode_time(0), "00:00:00:000");
    }

    #[test]
    fn metamorph_decode_date_is_dd_mm_yyyy() {
        // Julian day number 2451545 corresponds to 2000-01-01 (noon).
        // decodeDate uses the Metamorph spec's algorithm; verify the shape and
        // a known value (01/01/2000).
        let s = decode_date(2451544);
        assert_eq!(s, "01/01/2000");
    }

    #[test]
    fn metamorph_int_format_max_pads_to_width() {
        assert_eq!(int_format_max(3, 100), "003");
        assert_eq!(int_format_max(42, 9), "42");
        assert_eq!(int_format_max(7, 10), "07");
    }

    // ── .nd companion file (multi-STK series) tests ────────────────────────

    #[test]
    fn metamorph_parse_nd_extracts_dimensions_and_waves() {
        // Mirrors the .nd key/value grammar Java MetamorphReader.initFile reads
        // ("Key", value lines, EndFile terminator).
        let nd = "\"NDInfoFile\", Version 1.0\n\
                  \"DoTimelapse\", TRUE\n\
                  \"NTimePoints\", 3\n\
                  \"DoStage\", TRUE\n\
                  \"NStagePositions\", 2\n\
                  \"DoWave\", TRUE\n\
                  \"NWavelengths\", 2\n\
                  \"WaveName1\", \"FITC\"\n\
                  \"WaveName2\", \"DAPI\"\n\
                  \"WaveInFileName\", TRUE\n\
                  \"DoZSeries\", FALSE\n\
                  \"EndFile\",\n";
        let info = parse_nd(nd);
        assert_eq!(info.version, "Version 1.0");
        assert!(info.do_timelapse);
        assert_eq!(info.n_time_points, Some(3));
        assert_eq!(info.n_stage_positions, 2);
        assert!(info.do_wave);
        assert_eq!(info.n_wavelengths, Some(2));
        assert_eq!(
            info.wave_names,
            vec!["FITC".to_string(), "DAPI".to_string()]
        );
        assert!(info.use_wave_names);
        assert!(!info.do_z_series);
    }

    #[test]
    fn metamorph_build_nd_grid_enumerates_per_position_series_filenames() {
        // 2 stage positions, 2 waves, 3 time points, no Z. Java builds one
        // series per stage position, each holding sizeC * sizeT files named
        // `<prefix>_w<wave><name>_s<stage>_t<time>.TIF` (DoZSeries FALSE ->
        // .TIF for V1.0).
        let dir = std::env::temp_dir().join(format!(
            "mm_nd_grid_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let prefix = "exp";
        // Create the expected constituent files so resolve_real_stk finds them.
        for s in 1..=2 {
            for t in 1..=3 {
                for (w, name) in [(1, "FITC"), (2, "DAPI")] {
                    let fname = format!("{prefix}_w{w}{name}_s{s}_t{t}.TIF");
                    std::fs::write(dir.join(&fname), b"x").unwrap();
                }
            }
        }
        let nd_path = dir.join(format!("{prefix}.nd"));
        std::fs::write(&nd_path, b"placeholder").unwrap();

        let info = NdInfo {
            version: NDINFOFILE_VER1.to_string(),
            n_wavelengths: Some(2),
            n_time_points: Some(3),
            do_timelapse: true,
            do_z_series: false,
            do_wave: true,
            n_stage_positions: 2,
            use_wave_names: true,
            wave_names: vec!["FITC".into(), "DAPI".into()],
            wave_do_z: vec![],
            ..Default::default()
        };
        let grid = build_nd_grid(&nd_path, &info, (1, 1, 1));

        // One series per stage position.
        assert_eq!(grid.stks.len(), 2);
        // sizeC * sizeT = 2 * 3 files per series.
        assert_eq!(grid.stks[0].len(), 6);
        assert_eq!(grid.stks[1].len(), 6);
        // Every referenced file resolved to a real path.
        for series in &grid.stks {
            for f in series {
                assert!(f.is_some(), "expected resolved STK path, got None");
            }
        }
        // The first file of series 0 is the wave-1, stage-1, time-1 file.
        let first = grid.stks[0][0].as_ref().unwrap();
        assert_eq!(
            first.file_name().unwrap().to_str().unwrap(),
            "exp_w1FITC_s1_t1.TIF"
        );
        // Series 1 (stage 2) starts at _s2.
        let s2first = grid.stks[1][0].as_ref().unwrap();
        assert!(s2first
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .contains("_s2_t1"));
        assert_eq!(grid.size_c, 2);
        assert_eq!(grid.size_t, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metamorph_build_nd_grid_single_position_single_series() {
        // No stage positions, single wave, single time point -> one series with
        // one file named `<prefix>.STK` (DoZSeries default true -> .STK).
        let dir = std::env::temp_dir().join(format!(
            "mm_nd_single_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("solo.STK"), b"x").unwrap();
        let nd_path = dir.join("solo.nd");
        std::fs::write(&nd_path, b"x").unwrap();

        let info = NdInfo {
            version: NDINFOFILE_VER1.to_string(),
            n_wavelengths: Some(1),
            n_time_points: Some(1),
            do_timelapse: false,
            do_z_series: true,
            do_wave: false,
            n_stage_positions: 0,
            ..Default::default()
        };
        let grid = build_nd_grid(&nd_path, &info, (1, 1, 1));
        assert_eq!(grid.stks.len(), 1);
        assert_eq!(grid.stks[0].len(), 1);
        assert_eq!(
            grid.stks[0][0].as_ref().unwrap().file_name().unwrap(),
            "solo.STK"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── UIC1/UIC4 data-field parsing tests (Java parseUIC1Tags/parseUIC4Tags) ──

    fn le_i32(v: i32) -> [u8; 4] {
        v.to_le_bytes()
    }

    fn metadata_f64(metadata: &HashMap<String, MetadataValue>, key: &str) -> Option<f64> {
        match metadata.get(key) {
            Some(MetadataValue::Float(v)) => Some(*v),
            _ => None,
        }
    }

    #[test]
    fn metamorph_parse_uic1_extracts_binning_name_and_date() {
        // Build a synthetic UIC1 (id, valueOrOffset) table plus referenced data
        // at known offsets, mirroring Java parseUIC1Tags fields 7/17/46.
        // Layout: [data region][uic1 table]. The table holds 8-byte (id, off)
        // pairs; offsets point into the data region (absolute file offsets).
        let mut buf = vec![0u8; 0];
        // data region:
        // off 0: CameraBin (field 46): xBin=2, yBin=2
        buf.extend_from_slice(&le_i32(2));
        buf.extend_from_slice(&le_i32(2));
        // off 8: Name (field 7): len-prefixed "CELL"
        let name = b"CELL";
        buf.extend_from_slice(&le_i32(name.len() as i32));
        buf.extend_from_slice(name);
        // off 16: LastSavedTime (field 17): Julian date + ms-of-day
        // Julian 2451544 -> 01/01/2000; time 0 -> 00:00:00:000.
        buf.extend_from_slice(&le_i32(2451544));
        buf.extend_from_slice(&le_i32(0));
        // Now the UIC1 table (id, valueOrOffset pairs).
        let table_off = buf.len();
        let pairs: &[(i32, i32)] = &[(46, 0), (7, 8), (17, 16)];
        for (id, off) in pairs {
            buf.extend_from_slice(&le_i32(*id));
            buf.extend_from_slice(&le_i32(*off));
        }

        let mut out = MetamorphData::default();
        parse_uic1_data_fields(&buf, table_off, true, pairs.len() as u32, 1, &mut out);

        assert_eq!(out.binning.as_deref(), Some("2x2"));
        assert_eq!(out.image_name.as_deref(), Some("CELL"));
        assert_eq!(
            out.image_creation_date.as_deref(),
            Some("01/01/2000 00:00:00:000")
        );
    }

    /// Minimal MetaMorph STK writer for regression tests: one uncompressed
    /// 8-bit strip holding `planes` contiguous 4x3 planes, then UIC2/UIC3/UIC4
    /// (optional absolute Z and stage labels), UIC1 and an optional
    /// ImageDescription, with the IFD last.
    fn build_stk(
        path: &Path,
        planes: usize,
        absz: Option<&[f64]>,
        labels: Option<&[&str]>,
        stamps: Option<&[(i32, i32)]>,
        desc: Option<&str>,
    ) {
        let (w, h) = (4usize, 3usize);
        let rat = |v: f64| {
            let mut b = ((v * 1000.0).round() as i32).to_le_bytes().to_vec();
            b.extend_from_slice(&1000i32.to_le_bytes());
            b
        };
        let pix: Vec<u8> = (0..planes * w * h).map(|i| (i * 7 + 3) as u8).collect();
        let blob_off = 8 + pix.len();
        let mut blobs: Vec<u8> = Vec::new();
        let add = |blobs: &mut Vec<u8>, b: &[u8]| {
            if blobs.len() % 2 == 1 {
                blobs.push(0);
            }
            let off = blob_off + blobs.len();
            blobs.extend_from_slice(b);
            off as u32
        };
        let mut uic2 = Vec::new();
        for p in 0..planes {
            uic2.extend(rat(0.0));
            let (d, t) = stamps.map(|s| s[p]).unwrap_or((2456000, 1000 * p as i32));
            for v in [d, t, 0, 0] {
                uic2.extend_from_slice(&v.to_le_bytes());
            }
        }
        let uic2_off = add(&mut blobs, &uic2);
        let uic3: Vec<u8> = (0..planes)
            .flat_map(|_| [0u8, 0, 0, 0, 1, 0, 0, 0])
            .collect();
        let uic3_off = add(&mut blobs, &uic3);
        let mut uic4 = Vec::new();
        if let Some(labels) = labels {
            uic4.extend_from_slice(&37i16.to_le_bytes());
            for l in labels {
                uic4.extend_from_slice(&(l.len() as i32).to_le_bytes());
                uic4.extend_from_slice(l.as_bytes());
            }
        }
        if let Some(absz) = absz {
            uic4.extend_from_slice(&40i16.to_le_bytes());
            for z in absz {
                uic4.extend(rat(*z));
            }
        }
        uic4.extend_from_slice(&0i16.to_le_bytes());
        let uic4_off = add(&mut blobs, &uic4);
        let uic1: Vec<u8> = [1i32, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let uic1_off = add(&mut blobs, &uic1);
        let sw = b"MetaMorph 7.8\0";
        let sw_off = add(&mut blobs, sw);
        let desc_bytes = desc.map(|d| format!("{d}\0").into_bytes());
        let desc_off = desc_bytes.as_ref().map(|d| add(&mut blobs, d));
        if blobs.len() % 2 == 1 {
            blobs.push(0);
        }
        let ifd_off = (blob_off + blobs.len()) as u32;
        let mut entries: Vec<(u16, u16, u32, u32)> = vec![
            (256, 3, 1, w as u32),
            (257, 3, 1, h as u32),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
        ];
        if let (Some(d), Some(o)) = (&desc_bytes, desc_off) {
            entries.push((270, 2, d.len() as u32, o));
        }
        entries.extend([
            (273, 4, 1, 8),
            (277, 3, 1, 1),
            (278, 3, 1, h as u32),
            (279, 4, 1, (w * h) as u32),
            (305, 2, sw.len() as u32, sw_off),
            (33628, 4, 1, uic1_off),
            (33629, 5, planes as u32, uic2_off),
            (33630, 5, planes as u32, uic3_off),
            (33631, 4, planes as u32, uic4_off),
        ]);
        let mut out = b"II*\0".to_vec();
        out.extend_from_slice(&ifd_off.to_le_bytes());
        out.extend_from_slice(&pix);
        out.extend_from_slice(&blobs);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, ty, count, value) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&ty.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(path, out).unwrap();
    }

    fn stk_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bf_mm_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn metamorph_unique_absolute_z_makes_planes_focal_planes() {
        // Java readRationals(UIC4 40): all-distinct absolute Z -> sizeZ = mmPlanes.
        let dir = stk_test_dir("absz");
        let path = dir.join("a.stk");
        build_stk(&path, 4, Some(&[1.0, 2.0, 3.0, 4.0]), None, None, None);
        let mut r = MetamorphReader::new();
        r.set_id(&path).unwrap();
        let m = r.metadata();
        assert_eq!((m.size_z, m.size_c, m.size_t), (4, 1, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn metamorph_plane_delta_t_and_comment_exposure() {
        // Java: deltaT = (stamp[p] - stamp[0]) / 1000 from UIC2 julian/ms, and
        // "Exposure: 150 ms" in the comment -> exposure 0.15 s on each plane.
        let dir = stk_test_dir("deltat");
        let path = dir.join("b.stk");
        let stamps = [
            (2456000, 1000),
            (2456000, 2500),
            (2456000, 4000),
            (2456001, 100),
        ];
        build_stk(
            &path,
            4,
            None,
            None,
            Some(&stamps),
            Some("Exposure: 150 ms\r\nsome text"),
        );
        let mut r = MetamorphReader::new();
        r.set_id(&path).unwrap();
        let ome = r.ome_metadata().unwrap();
        let planes = &ome.images[0].planes;
        assert_eq!(planes[1].delta_t, Some(1.5));
        assert!((planes[3].delta_t.unwrap() - 86399.1).abs() < 1e-6);
        assert_eq!(planes[2].exposure_time, Some(0.15));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn metamorph_uic_bytes_skip_pixel_data() {
        // The UIC/IFD parse must not read the pixel strips (Java reads tags via
        // a random-access stream); the contiguous STK planes stay zeroed.
        let dir = stk_test_dir("uicbytes");
        let path = dir.join("c.stk");
        build_stk(&path, 3, None, None, None, None);
        let data = read_uic_bytes(&path).unwrap();
        let full = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), full.len());
        assert!(data[8..8 + 3 * 12].iter().all(|&b| b == 0));
        assert_eq!(&data[8 + 3 * 12..], &full[8 + 3 * 12..]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn metamorph_well_stage_labels_split_stk_into_plate_series() {
        // Java initFile "check stage labels for plate data": one series per
        // plane/well, plus a Plate with real rows/columns.
        let dir = stk_test_dir("hcs");
        let path = dir.join("g.stk");
        let labels = [
            "Scan 1: A1, Site 1",
            "Scan 1: A2, Site 1",
            "Scan 1: B1, Site 1",
            "Scan 1: B2, Site 1",
        ];
        build_stk(&path, 4, None, Some(&labels), None, None);
        let mut r = MetamorphReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.series_count(), 4);
        assert_eq!(r.metadata().image_count, 1);
        r.set_series(3).unwrap();
        let px = r.open_bytes(0).unwrap();
        assert_eq!(
            px,
            (36..48)
                .map(|i: usize| (i * 7 + 3) as u8)
                .collect::<Vec<_>>()
        );
        let ome = r.ome_metadata().unwrap();
        assert_eq!(ome.plates.len(), 1);
        assert_eq!(ome.plates[0].rows, 2);
        assert_eq!(ome.plates[0].columns, 2);
        // MetamorphReader.java:923-924: NamingConvention.LETTER / NUMBER
        assert_eq!(
            ome.plates[0].row_naming_convention.as_deref(),
            Some("letter")
        );
        assert_eq!(
            ome.plates[0].column_naming_convention.as_deref(),
            Some("number")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn metamorph_nd_series_use_real_metadata_and_cached_readers() {
        // Java .nd: no fabricated physical size/objective, channel names from
        // WaveName, no Plate for non-well stage names, and constituent STK
        // readers are reused across planes (stkReaders) instead of re-opened.
        let dir = stk_test_dir("nd");
        let nd = "\"NDInfoFile\", Version 1.0\r\n\"DoTimelapse\", TRUE\r\n\"NTimePoints\", 2\r\n\
            \"DoStage\", TRUE\r\n\"NStagePositions\", 2\r\n\"Stage1\", \"left\"\r\n\"Stage2\", \"right\"\r\n\
            \"DoWave\", TRUE\r\n\"NWavelengths\", 2\r\n\"WaveName1\", \"GFP\"\r\n\"WaveDoZ1\", TRUE\r\n\
            \"WaveName2\", \"RFP\"\r\n\"WaveDoZ2\", TRUE\r\n\"DoZSeries\", TRUE\r\n\"NZSteps\", 3\r\n\
            \"WaveInFileName\", TRUE\r\n\"EndFile\"\r\n";
        std::fs::write(dir.join("exp.nd"), nd).unwrap();
        for t in 1..=2 {
            for s in 1..=2 {
                for (w, wn) in [(1, "GFP"), (2, "RFP")] {
                    build_stk(
                        &dir.join(format!("exp_w{w}{wn}_s{s}_t{t}.STK")),
                        3,
                        None,
                        None,
                        None,
                        None,
                    );
                }
            }
        }
        let mut r = MetamorphReader::new();
        r.set_id(&dir.join("exp.nd")).unwrap();
        assert_eq!(r.series_count(), 2);
        let m = r.metadata();
        assert_eq!((m.size_z, m.size_c, m.size_t), (3, 2, 2));
        for p in 0..m.image_count {
            r.open_bytes(p).unwrap();
        }
        assert!(
            r.open_files <= 1,
            "constituent readers must be cached/closed"
        );
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, None);
        assert_eq!(img.channels[0].name.as_deref(), Some("GFP"));
        assert_eq!(img.channels[1].name.as_deref(), Some("RFP"));
        assert!(ome.plates.is_empty());
        assert!(ome.instruments.iter().all(|i| i.objectives.is_empty()));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn metamorph_xml_comment(stage_x: f64, z: f64, time: &str) -> String {
        // One element per line, as MetaMorph writes it: Java's per-plane scan
        // only looks at lines starting with "<prop".
        [
            "<MetaData>".to_string(),
            "<prop id=\"Description\" type=\"string\" value=\"Exposure: 50 ms&#13;&#10;Binning: 2 x 2&#13;&#10;\"/>".to_string(),
            "<PlaneInfo>".to_string(),
            "<prop id=\"spatial-calibration-x\" type=\"float\" value=\"0.65\"/>".to_string(),
            "<prop id=\"spatial-calibration-y\" type=\"float\" value=\"0.65\"/>".to_string(),
            format!("<prop id=\"acquisition-time-local\" type=\"time\" value=\"{time}\"/>"),
            format!("<prop id=\"stage-position-x\" type=\"float\" value=\"{stage_x}\"/>"),
            "<prop id=\"stage-position-y\" type=\"float\" value=\"5.5\"/>".to_string(),
            format!("<prop id=\"z-position\" type=\"float\" value=\"{z}\"/>"),
            "<prop id=\"_MagNA_\" type=\"float\" value=\"0.5\"/>".to_string(),
            "<prop id=\"_MagRI_\" type=\"float\" value=\"1\"/>".to_string(),
            "</PlaneInfo>".to_string(),
            "</MetaData>".to_string(),
        ]
        .join("\n")
    }

    #[test]
    fn metamorph_nd_planes_use_metamorph_handler_xml_comments() {
        // MetamorphReader.java initFile store loop: MetamorphHandler on each
        // series' first comment gives physical size, objective, binning,
        // exposure and stage X/Y; the per-plane comment scan gives each
        // plane's acquisition-time-local (DeltaT) relative to the handler's
        // first timestamp.
        let dir = stk_test_dir("nd_xml");
        let nd = "\"NDInfoFile\", Version 2.0\r\n\"DoTimelapse\", TRUE\r\n\"NTimePoints\", 2\r\n\
            \"DoStage\", TRUE\r\n\"NStagePositions\", 2\r\n\"Stage1\", \"left\"\r\n\"Stage2\", \"right\"\r\n\
            \"DoWave\", FALSE\r\n\"NWavelengths\", 0\r\n\"DoZSeries\", FALSE\r\n\"WaveInFileName\", FALSE\r\n\"EndFile\"\r\n";
        std::fs::write(dir.join("exp.nd"), nd).unwrap();
        for s in 1..=2 {
            for t in 1..=2 {
                let time = format!("20240816 09:49:{:02}.250", 10 * t + s);
                let desc = metamorph_xml_comment(100.0 * s as f64, -2.0 * t as f64, &time);
                build_stk(
                    &dir.join(format!("exp_s{s}_t{t}.TIF")),
                    1,
                    None,
                    None,
                    None,
                    Some(&desc),
                );
            }
        }
        let mut r = MetamorphReader::new();
        r.set_id(&dir.join("exp.nd")).unwrap();
        assert_eq!(r.series_count(), 2);
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, Some(0.65));
        assert_eq!(img.physical_size_y, Some(0.65));
        assert_eq!(img.imaging_environment_temperature, Some(0.0));
        assert_eq!(img.description.as_deref(), Some(""));
        assert_eq!(img.objective_settings_refractive_index, Some(1.0));
        assert_eq!(ome.instruments[0].objectives[0].lens_na, Some(0.5));
        assert_eq!(
            img.channels[0].detector_settings_binning.as_deref(),
            Some("2x2")
        );
        assert_eq!(img.planes.len(), 2);
        assert_eq!(img.planes[0].exposure_time, Some(0.05));
        assert_eq!(img.planes[0].position_x, Some(100.0));
        assert_eq!(img.planes[0].position_y, Some(5.5));
        assert_eq!(img.planes[0].delta_t, Some(0.0));
        assert_eq!(img.planes[1].delta_t, Some(10.0));
        // Series 1 has its own handler (not HCS) and its own first timestamp.
        let img1 = &ome.images[1];
        assert_eq!(img1.planes[0].position_x, Some(200.0));
        assert_eq!(img1.planes[1].delta_t, Some(10.0));
        assert_eq!(img1.objective_ref, Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn metamorph_real_nd_timelapse_matches_java_plane_metadata() {
        // Bio-Formats 9.0.0 ImageInfo -omexml on this dataset.
        let path = Path::new(
            "/big/henriksson/ome_images/Metamorph/zenodo-13642395/test_timelapse_20240816.nd",
        );
        if !path.exists() {
            eprintln!("SKIP metamorph_real_nd_timelapse_matches_java_plane_metadata (no fixture)");
            return;
        }
        let mut r = MetamorphReader::new();
        r.set_id(path).unwrap();
        assert_eq!(r.series_count(), 6);
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, Some(0.65));
        assert_eq!(img.physical_size_y, Some(0.65));
        assert_eq!(img.planes.len(), 13);
        let p0 = &img.planes[0];
        assert_eq!(p0.exposure_time, Some(0.05));
        assert_eq!(p0.position_x, Some(70360.2));
        assert_eq!(p0.position_y, Some(9839.7));
        assert_eq!(p0.position_z, Some(-2203.29));
        assert_eq!(img.planes[6].delta_t, Some(10800.943));
        assert_eq!(img.planes[6].position_z, Some(-2240.33));
        // HCS: the series-0 handler (stage X/Y, start time) is reused.
        let img1 = &ome.images[1];
        assert_eq!(img1.planes[0].delta_t, Some(15.058));
        assert_eq!(img1.planes[0].position_x, Some(70360.2));
        assert_eq!(img1.planes[0].position_z, Some(-2173.61));
        assert_eq!(ome.instruments[0].objectives.len(), 6);
        assert_eq!(ome.plates[0].wells.len(), 6);
    }

    #[test]
    fn metamorph_real_single_tif_without_nd_uses_handler() {
        // Bio-Formats 9.0.0 ImageInfo -nogroup -omexml on this file.
        let path = Path::new(
            "/big/henriksson/ome_images/Metamorph/zenodo-13642395/test_timelapse_20240816_s3_t5.TIF",
        );
        if !path.exists() {
            eprintln!("SKIP metamorph_real_single_tif_without_nd_uses_handler (no fixture)");
            return;
        }
        let mut r = MetamorphReader::new();
        r.can_look_for_nd = false;
        r.set_id(path).unwrap();
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, Some(0.65));
        assert_eq!(
            img.channels[0].detector_settings_binning.as_deref(),
            Some("2x2")
        );
        let p0 = &img.planes[0];
        assert_eq!(p0.exposure_time, Some(0.05));
        assert_eq!(p0.position_x, Some(30108.4));
        assert_eq!(p0.position_y, Some(9572.6));
        assert_eq!(p0.position_z, Some(-2230.67));
    }

    #[test]
    fn metamorph_c0_stk_has_description_and_temperature() {
        // Java always stores Description "" and the handler temperature.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/stk/C0.stk");
        if !path.exists() {
            eprintln!("SKIP metamorph_c0_stk_has_description_and_temperature (no fixture)");
            return;
        }
        let mut r = MetamorphReader::new();
        r.set_id(&path).unwrap();
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.description.as_deref(), Some(""));
        assert_eq!(img.imaging_environment_temperature, Some(0.0));
        assert_eq!(img.physical_size_z, Some(0.6));
        assert_eq!(img.planes.len(), 7);
        assert_eq!(img.planes[1].delta_t, Some(0.094));
        assert_eq!(img.planes[1].position_z, Some(0.6));
        assert_eq!(
            img.channels[0].detector_settings_binning.as_deref(),
            Some("1x1")
        );
    }

    #[test]
    fn metamorph_rational_zero_denominator_is_double_max() {
        // TiffRational.doubleValue(): denominator 0 -> Double.MAX_VALUE.
        let mut buf = 5i32.to_le_bytes().to_vec();
        buf.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(read_rational_at(&buf, 0, true), Some(f64::MAX));
    }

    #[test]
    fn metamorph_read_stage_positions_reads_rational_pairs() {
        // Two planes, each (stageX, stageY) as TIFF rationals (num/den i32s).
        let mut buf = Vec::new();
        // plane 0: x = 10/1, y = 20/1
        for v in [10, 1, 20, 1] {
            buf.extend_from_slice(&le_i32(v));
        }
        // plane 1: x = -5/1, y = 30/2 = 15
        for v in [-5, 1, 30, 2] {
            buf.extend_from_slice(&le_i32(v));
        }
        let (xs, ys) = read_stage_positions(&buf, 0, true, 2);
        assert_eq!(xs, vec![10.0, -5.0]);
        assert_eq!(ys, vec![20.0, 15.0]);
    }

    #[test]
    fn metamorph_emit_metadata_surfaces_plane_positions_and_channel_binning() {
        let mm = MetamorphData {
            binning: Some("2x2".into()),
            image_name: Some("img".into()),
            stage_x: vec![1.0, 2.0],
            stage_y: vec![3.0, 4.0],
            em_wavelength: vec![488.0, 561.0],
            z_distances: vec![0.5, 0.5],
            valid_z: false,
            ..Default::default()
        };
        let mut out = HashMap::new();
        // image_count = 2, size_c = 2.
        emit_metamorph_data_metadata(&mm, 2, 2, 2, &mut out);

        // Plane positions surfaced as generic OME keys.
        assert_eq!(metadata_f64(&out, "plane.0.position_x"), Some(1.0));
        assert_eq!(metadata_f64(&out, "plane.1.position_y"), Some(4.0));
        // Z accumulates from zStart=0: plane0=0, plane1=0+0.5=0.5.
        assert_eq!(metadata_f64(&out, "plane.0.position_z"), Some(0.0));
        assert_eq!(metadata_f64(&out, "plane.1.position_z"), Some(0.5));
        // Emission wavelengths surfaced per channel (>= 1).
        assert_eq!(
            metadata_f64(&out, "channel.0.emission_wavelength"),
            Some(488.0)
        );
        assert_eq!(
            metadata_f64(&out, "channel.1.emission_wavelength"),
            Some(561.0)
        );
        // Binning surfaced both as Java key and per-channel detector settings.
        assert_eq!(metadata_str(&out, "binning"), Some("2x2"));
        assert_eq!(metadata_str(&out, "Name"), Some("img"));
        assert_eq!(
            metadata_str(&out, "channel.0.detector_settings_binning"),
            Some("2x2")
        );
    }

    #[test]
    fn metamorph_blank_grid_plane_counts_rgb_samples() {
        let mut meta = ImageMetadata::default();
        meta.size_x = 2;
        meta.size_y = 3;
        meta.size_c = 3;
        meta.is_rgb = true;
        meta.pixel_type = crate::common::pixel_type::PixelType::Uint16;

        assert_eq!(
            MetamorphReader::plane_byte_count(&meta, meta.size_x, meta.size_y).unwrap(),
            2 * 3 * 3 * 2
        );
    }

    /// Integration test against the real `testdata/stk/C0.stk` fixture (skipped
    /// when absent). Verifies the UIC1/UIC4 data fields land in series metadata
    /// and OME.
    #[test]
    fn metamorph_real_stk_captures_uic1_data_fields() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join("stk")
            .join("C0.stk");
        if !path.exists() {
            eprintln!("SKIP metamorph_real_stk_captures_uic1_data_fields (no fixture)");
            return;
        }
        let mut reader = MetamorphReader::new();
        reader.set_id(&path).expect("set_id");
        let meta = reader.metadata();
        // Image name from UIC1 field 7 (Java reads the stored byte count, which
        // here includes a trailing NUL, matching DataTools/readString behaviour).
        assert!(metadata_str(&meta.series_metadata, "Name")
            .is_some_and(|n| n.starts_with("CT32_VR_FNK_2012APR20_0005_CY5_C004Z")));
        // Binning from UIC1 field 46 (CameraBin 1x1).
        assert_eq!(metadata_str(&meta.series_metadata, "binning"), Some("1x1"));
        // Creation date from UIC1 field 17 (LastSavedTime).
        assert!(metadata_str(&meta.series_metadata, "imageCreationDate")
            .is_some_and(|d| d.contains("/2012 ")));
        // Stage positions parsed (field 28 present in this file).
        assert!(reader.data.has_stage_positions);
        assert!(!reader.data.stage_x.is_empty());
        // Per-plane position keys surfaced for OME.
        assert!(meta.series_metadata.contains_key("plane.0.position_x"));
        // OME carries the binning as a detector setting.
        let ome = reader.ome_metadata().expect("ome");
        let ch0 = &ome.images[0].channels[0];
        assert_eq!(ch0.detector_settings_binning.as_deref(), Some("1x1"));
    }

    #[test]
    fn metamorph_real_metaxpress_tiff_reads_uic_calibration() {
        let path = Path::new(
            "/big/henriksson/ome_images/MetaXpress/idr0005/Primary_001/\
             2011-04-19-plate-1_A01_s1_[A192FCC1-DC1A-4523-97BB-07688327EAC3].tif",
        );
        if !path.exists() {
            eprintln!("SKIP metamorph_real_metaxpress_tiff_reads_uic_calibration (no fixture)");
            return;
        }

        let mut reader = MetamorphReader::new();
        reader.set_id(path).expect("set_id");
        let ome = reader.ome_metadata().expect("ome");
        let image = &ome.images[0];
        assert_eq!(image.physical_size_x, Some(1.6125));
        assert_eq!(image.physical_size_y, Some(1.6125));
    }
}
