//! DICOM format reader (medical imaging).
//!
//! Supports:
//! - Explicit VR Little Endian (most common, default)
//! - Implicit VR Little Endian (legacy)
//! - Unencapsulated (raw) pixel data
//! - JPEG 2000 encapsulated pixel data
//! - JPEG baseline / lossless encapsulated pixel data (via the shared JPEG
//!   decoder)
//! - RLE (run-length encoding, PS3.5 Annex G) encapsulated pixel data
//!
//! Does NOT support Deflated Explicit VR Little Endian transfer syntax.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::compressed::{
    mode_allowed, CompressedBytes, CompressedExtractionConstraint, CompressedExtractionSupport,
    CompressedFileRange, CompressedLevelInfo, CompressedTile, CompressedTileMode,
    Jpeg2000Container, JpegColorSpace, JpegSubsampling, LossyCodec,
};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, LookupTable, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;

// ── VR codes that use 4-byte length (reserved 2 bytes + uint32) ──────────────
fn vr_has_long_length(vr: &[u8; 2]) -> bool {
    matches!(
        vr,
        b"OB"
            | b"OD"
            | b"OF"
            | b"OL"
            | b"OV"
            | b"OW"
            | b"SQ"
            | b"SV"
            | b"UC"
            | b"UN"
            | b"UR"
            | b"UT"
            | b"UV"
    )
}

fn is_valid_vr(vr: &[u8; 2]) -> bool {
    vr.iter().all(|b| b.is_ascii_uppercase())
}

// ── Read helpers ──────────────────────────────────────────────────────────────
fn read_u16_le(r: &mut impl Read) -> std::io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}
fn read_u32_le(r: &mut impl Read) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_u16_be(r: &mut impl Read) -> std::io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}
fn read_u32_be(r: &mut impl Read) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

// ── Collected attributes from parsing ────────────────────────────────────────
#[derive(Default)]
struct DicomAttrs {
    rows: u16,
    columns: u16,
    samples_per_pixel: u16,
    bits_allocated: u16,
    bits_stored: u16,
    high_bit: u16,
    pixel_representation: u16, // 0=unsigned, 1=signed
    number_of_frames: u32,
    photometric_interpretation: String,
    planar_configuration: u16,
    planar_configuration_present: bool,
    palette: PaletteLut,
    transfer_syntax: String,
    pixel_data_offset: u64,
    pixel_data_length: u64,
    encapsulated_frames: Vec<EncapsulatedFrame>,
    little_endian: bool,
    explicit_vr: bool,
    encapsulated: bool,
    /// Window Width (0028,1051); -1 when absent/empty (DicomReader.maxPixelRange).
    max_pixel_range: i32,
    /// Window Center (0028,1050); -1 when absent/empty (DicomReader.centerPixelValue).
    center_pixel_value: i32,
    /// (0008,0008) Image Type, first occurrence only (DicomReader.imageType).
    image_type: Option<String>,
    /// (0008,0023) Content Date (DicomReader.date).
    content_date: Option<String>,
    /// (0008,0033) Content Time (DicomReader.time).
    content_time: Option<String>,
    /// (0040,0551) Specimen ID, usually nested in Specimen Description Sequence.
    specimen: Option<String>,
    /// (0008,0030) Study Time, used by Java's WSI grouping fallback.
    study_time: Option<String>,
    /// Whole-slide image marker from Total Pixel Matrix dimensions.
    wsi: bool,
    total_pixel_matrix_columns: u32,
    total_pixel_matrix_rows: u32,
    tile_positions: Vec<FramePosition>,
    focal_planes: u32,
    optical_paths: u32,
    optical_ids: Vec<String>,
    slide: SlideIndex,
    /// (0028,0030) Pixel Spacing column value, in mm (DicomReader.pixelSizeX).
    pixel_size_x: Option<f64>,
    /// (0028,0030) Pixel Spacing row value, in mm (DicomReader.pixelSizeY).
    pixel_size_y: Option<f64>,
    /// (0018,0088) Spacing Between Slices, in mm (DicomReader.pixelSizeZ).
    pixel_size_z: Option<f64>,
    /// One per (0020,0032) Image Position (Patient), x component in mm.
    position_x: Vec<Option<f64>>,
    /// One per (0020,0032) Image Position (Patient), y component in mm.
    position_y: Vec<Option<f64>>,
    /// One per (0020,0032) Image Position (Patient), z component in mm.
    position_z: Vec<Option<f64>>,
    /// (0048,0107) Optical Path Description values (DicomReader.channelNames).
    channel_names: Vec<String>,
    /// (0020,9161) Concatenation UID and (0020,9228) Concatenation Frame
    /// Offset Number (DicomReader.frameOffsetNumber).
    concatenation_uid: Option<String>,
    concatenation_offset: u32,
    /// Native Pixel Data encoded with VR OW.
    pixel_data_ow: bool,
    extra: HashMap<String, String>,
}

#[derive(Clone, Default)]
struct EncapsulatedFrame {
    fragments: Vec<PixelFragment>,
}

#[derive(Clone)]
struct PixelFragment {
    offset: u64,
    length: u64,
}

#[derive(Clone, Default)]
struct PaletteLut {
    red: Option<LutChannel>,
    green: Option<LutChannel>,
    blue: Option<LutChannel>,
}

#[derive(Clone)]
struct LutChannel {
    data: Vec<u16>,
}

fn ascii_trim(v: &[u8]) -> String {
    std::str::from_utf8(v)
        .unwrap_or("")
        .trim_end_matches(['\0', ' '])
        .to_string()
}

fn read_u16_value(v: &[u8], little_endian: bool) -> u16 {
    if v.len() >= 2 {
        if little_endian {
            u16::from_le_bytes([v[0], v[1]])
        } else {
            u16::from_be_bytes([v[0], v[1]])
        }
    } else {
        0
    }
}

fn parse_lut_descriptor(value: &[u8], little_endian: bool) -> Option<(usize, i32, u16)> {
    if value.len() < 6 {
        return None;
    }
    let entries = read_u16_value(&value[0..2], little_endian);
    // US for unsigned pixel data, SS for signed; make_channel picks the sign.
    let first_mapped = read_u16_value(&value[2..4], little_endian) as i32;
    let bits_per_entry = read_u16_value(&value[4..6], little_endian);
    Some((
        if entries == 0 {
            65_536
        } else {
            entries as usize
        },
        first_mapped,
        bits_per_entry,
    ))
}

fn parse_lut_data(
    value: &[u8],
    entries: usize,
    bits_per_entry: u16,
    little_endian: bool,
    segmented: bool,
) -> Vec<u16> {
    if !segmented && bits_per_entry <= 8 && value.len() == entries {
        return value.iter().map(|&v| u16::from(v)).collect();
    }
    let words: Vec<u16> = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            if little_endian {
                u16::from_le_bytes([chunk[0], chunk[1]])
            } else {
                u16::from_be_bytes([chunk[0], chunk[1]])
            }
        })
        .collect();
    if !segmented {
        return words;
    }
    // Java stores segmented data unexpanded. Expand the discrete, linear
    // and indirect segments of PS3.3 C.7.9.2 so the table maps indices.
    let mut lut: Vec<u16> = Vec::with_capacity(entries);
    // Each pending entry is (word position, segments left); indirect
    // segments push a bounded replay of earlier segments.
    let mut stack = vec![(0usize, usize::MAX)];
    while let Some((at, left)) = stack.pop() {
        if left == 0 || at + 1 >= words.len() || lut.len() >= entries {
            continue;
        }
        let (opcode, length) = (words[at], words[at + 1] as usize);
        let next = match opcode {
            0 => {
                let end = (at + 2 + length).min(words.len());
                lut.extend_from_slice(&words[at + 2..end]);
                end
            }
            1 if at + 2 < words.len() => {
                let y0 = f64::from(lut.last().copied().unwrap_or(0));
                let y1 = f64::from(words[at + 2]);
                let step = (y1 - y0) / length.max(1) as f64;
                lut.extend((1..=length).map(|i| (y0 + i as f64 * step).round() as u16));
                at + 3
            }
            2 if at + 3 < words.len() && stack.len() < 2 => {
                let target = usize::from(words[at + 2]) | usize::from(words[at + 3]) << 16;
                stack.push((at + 4, left.saturating_sub(1)));
                stack.push((target, length));
                continue;
            }
            _ => break,
        };
        stack.push((next, left.saturating_sub(1)));
    }
    lut.truncate(entries);
    lut
}

const DICOM_TAGS: &[((u16, u16), &str, &str)] = &[
    ((0x0002, 0x0010), "TransferSyntaxUID", "UI"),
    ((0x0008, 0x0008), "ImageType", "CS"),
    ((0x0008, 0x0016), "SOPClassUID", "UI"),
    ((0x0008, 0x0018), "SOPInstanceUID", "UI"),
    ((0x0008, 0x0020), "StudyDate", "DA"),
    ((0x0008, 0x0021), "SeriesDate", "DA"),
    ((0x0008, 0x0022), "AcquisitionDate", "DA"),
    ((0x0008, 0x0023), "ContentDate", "DA"),
    ((0x0008, 0x002A), "AcquisitionDateTime", "DT"),
    ((0x0008, 0x0030), "StudyTime", "TM"),
    ((0x0008, 0x0031), "SeriesTime", "TM"),
    ((0x0008, 0x0032), "AcquisitionTime", "TM"),
    ((0x0008, 0x0033), "ContentTime", "TM"),
    ((0x0008, 0x0050), "AccessionNumber", "SH"),
    ((0x0008, 0x0060), "Modality", "CS"),
    ((0x0008, 0x0070), "Manufacturer", "LO"),
    ((0x0008, 0x0080), "InstitutionName", "LO"),
    ((0x0008, 0x1030), "StudyDescription", "LO"),
    ((0x0008, 0x103E), "SeriesDescription", "LO"),
    ((0x0010, 0x0010), "PatientName", "PN"),
    ((0x0010, 0x0020), "PatientID", "LO"),
    ((0x0010, 0x0030), "PatientBirthDate", "DA"),
    ((0x0010, 0x0040), "PatientSex", "CS"),
    ((0x0018, 0x0050), "SliceThickness", "DS"),
    ((0x0018, 0x0088), "SpacingBetweenSlices", "DS"),
    ((0x0018, 0x5100), "PatientPosition", "CS"),
    ((0x0020, 0x000D), "StudyInstanceUID", "UI"),
    ((0x0020, 0x000E), "SeriesInstanceUID", "UI"),
    ((0x0020, 0x0010), "StudyID", "SH"),
    ((0x0020, 0x0011), "SeriesNumber", "IS"),
    ((0x0020, 0x0013), "InstanceNumber", "IS"),
    ((0x0020, 0x0032), "ImagePositionPatient", "DS"),
    ((0x0010, 0x2210), "AnatomicalOrientationType", "CS"),
    ((0x0020, 0x0037), "ImageOrientationPatient", "DS"),
    ((0x0028, 0x0002), "SamplesPerPixel", "US"),
    ((0x0028, 0x0004), "PhotometricInterpretation", "CS"),
    ((0x0028, 0x0006), "PlanarConfiguration", "US"),
    ((0x0028, 0x0008), "NumberOfFrames", "IS"),
    ((0x0028, 0x0010), "Rows", "US"),
    ((0x0028, 0x0011), "Columns", "US"),
    ((0x0028, 0x0030), "PixelSpacing", "DS"),
    ((0x0028, 0x0100), "BitsAllocated", "US"),
    ((0x0028, 0x0101), "BitsStored", "US"),
    ((0x0028, 0x0102), "HighBit", "US"),
    ((0x0028, 0x0103), "PixelRepresentation", "US"),
    ((0x0028, 0x1050), "WindowCenter", "DS"),
    ((0x0028, 0x1051), "WindowWidth", "DS"),
    (
        (0x0028, 0x1101),
        "RedPaletteColorLookupTableDescriptor",
        "US",
    ),
    (
        (0x0028, 0x1102),
        "GreenPaletteColorLookupTableDescriptor",
        "US",
    ),
    (
        (0x0028, 0x1103),
        "BluePaletteColorLookupTableDescriptor",
        "US",
    ),
    ((0x0028, 0x1201), "RedPaletteColorLookupTableData", "OW"),
    ((0x0028, 0x1202), "GreenPaletteColorLookupTableData", "OW"),
    ((0x0028, 0x1203), "BluePaletteColorLookupTableData", "OW"),
    ((0x0040, 0x0554), "SpecimenUID", "UI"),
    ((0x0048, 0x0105), "OpticalPathSequence", "SQ"),
    ((0x0048, 0x0106), "OpticalPathIdentifier", "SH"),
    ((0x0048, 0x0107), "OpticalPathDescription", "ST"),
    ((0x0040, 0x0551), "SpecimenID", "LO"),
    ((0x0040, 0x0560), "SpecimenDescriptionSequence", "SQ"),
    ((0x0048, 0x0006), "TotalPixelMatrixColumns", "UL"),
    ((0x0048, 0x0007), "TotalPixelMatrixRows", "UL"),
    ((0x0048, 0x021A), "PlanePositionSlideSequence", "SQ"),
    (
        (0x0048, 0x021E),
        "ColumnPositionInTotalImagePixelMatrix",
        "SL",
    ),
    ((0x0048, 0x021F), "RowPositionInTotalImagePixelMatrix", "SL"),
    ((0x0004, 0x1220), "DirectoryRecordSequence", "SQ"),
    ((0x0004, 0x1500), "ReferencedFileID", "CS"),
    ((0x0018, 0x0015), "BodyPartExamined", "CS"),
    ((0x0018, 0xa001), "ContributingEquipmentSequence", "SQ"),
    ((0x0018, 0xa002), "ContributionDateTime", "DT"),
];
// dicom-dictionary.txt is the formats-bsd resource from Bio-Formats 9.0.0.
// Keep existing compact Rust keys as aliases for backwards compatibility.
type TagNumber = (u16, u16);
#[derive(Default)]
struct DicomDictionary {
    by_number: HashMap<TagNumber, (&'static str, &'static str)>,
    by_name: HashMap<String, TagNumber>,
    // DicomAttribute.getDescription: the resource name, without Rust aliases.
    description: HashMap<TagNumber, &'static str>,
}

fn normalized_tag_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

static DICOM_DICTIONARY: std::sync::LazyLock<DicomDictionary> = std::sync::LazyLock::new(|| {
    let mut dict = DicomDictionary::default();
    for line in include_str!("dicom-dictionary.txt").lines() {
        let (number, description) = line.split_once(',').expect("DICOM dictionary tag");
        let code = u32::from_str_radix(number, 16).expect("DICOM dictionary tag number");
        let key = ((code >> 16) as u16, code as u16);
        let (name, vr) = description.rsplit_once(',').unwrap_or((description, ""));
        let name = name.trim().trim_matches('"');
        dict.by_name.insert(normalized_tag_name(name), key);
        dict.description.insert(key, name);
        if !vr.is_empty() {
            dict.by_number.insert(key, (name, vr.trim()));
        }
    }
    for &(key, name, vr) in DICOM_TAGS {
        dict.by_name.insert(normalized_tag_name(name), key);
        dict.by_number.insert(key, (name, vr));
    }
    dict
});

fn dicom_tag_info(group: u16, element: u16) -> Option<(&'static str, &'static str)> {
    DICOM_DICTIONARY.by_number.get(&(group, element)).copied()
}

fn decode_numeric_values<T, F>(
    value: &[u8],
    width: usize,
    little_endian: bool,
    mut decode: F,
) -> Option<String>
where
    T: std::fmt::Display,
    F: FnMut(&[u8], bool) -> T,
{
    if value.len() < width || !value.len().is_multiple_of(width) {
        return None;
    }
    Some(
        value
            .chunks_exact(width)
            .map(|chunk| decode(chunk, little_endian).to_string())
            .collect::<Vec<_>>()
            .join("\\"),
    )
}

fn decode_dicom_metadata_value(
    vr: &[u8; 2],
    group: u16,
    element: u16,
    value: &[u8],
    little_endian: bool,
) -> Option<String> {
    let effective_vr = if vr == b"??" {
        dicom_tag_info(group, element)?.1.as_bytes()
    } else {
        vr
    };

    match effective_vr {
        b"AE" | b"AS" | b"CS" | b"DA" | b"DS" | b"DT" | b"IS" | b"LO" | b"LT" | b"PN" | b"SH"
        | b"ST" | b"TM" | b"UC" | b"UI" | b"UR" | b"UT" => Some(ascii_trim(value)),
        b"AT" => decode_numeric_values(value, 4, little_endian, |chunk, le| {
            let word = if le {
                u16::from_le_bytes
            } else {
                u16::from_be_bytes
            };
            format!(
                "({:04X},{:04X})",
                word([chunk[0], chunk[1]]),
                word([chunk[2], chunk[3]])
            )
        }),
        b"SV" => decode_numeric_values(value, 8, little_endian, |chunk, le| {
            let bytes = chunk.try_into().unwrap();
            if le {
                i64::from_le_bytes(bytes)
            } else {
                i64::from_be_bytes(bytes)
            }
        }),
        b"UV" => decode_numeric_values(value, 8, little_endian, |chunk, le| {
            let bytes = chunk.try_into().unwrap();
            if le {
                u64::from_le_bytes(bytes)
            } else {
                u64::from_be_bytes(bytes)
            }
        }),
        b"US" => decode_numeric_values(value, 2, little_endian, |chunk, le| {
            if le {
                u16::from_le_bytes([chunk[0], chunk[1]])
            } else {
                u16::from_be_bytes([chunk[0], chunk[1]])
            }
        }),
        b"SS" => decode_numeric_values(value, 2, little_endian, |chunk, le| {
            if le {
                i16::from_le_bytes([chunk[0], chunk[1]])
            } else {
                i16::from_be_bytes([chunk[0], chunk[1]])
            }
        }),
        b"UL" => decode_numeric_values(value, 4, little_endian, |chunk, le| {
            if le {
                u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            } else {
                u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            }
        }),
        b"SL" => decode_numeric_values(value, 4, little_endian, |chunk, le| {
            if le {
                i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            } else {
                i32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            }
        }),
        b"FL" => decode_numeric_values(value, 4, little_endian, |chunk, le| {
            if le {
                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            } else {
                f32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            }
        }),
        b"FD" => decode_numeric_values(value, 8, little_endian, |chunk, le| {
            if le {
                f64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ])
            } else {
                f64::from_be_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ])
            }
        }),
        _ => None,
    }
}

fn store_dicom_metadata(
    attrs: &mut DicomAttrs,
    vr: &[u8; 2],
    group: u16,
    element: u16,
    value: &[u8],
) {
    let Some(decoded) = decode_dicom_metadata_value(vr, group, element, value, attrs.little_endian)
    else {
        return;
    };
    // DicomReader.addInfo: formatTag(tag) + " " + description, value trimmed.
    if group != 0x7fe0 {
        let mut java_key = format!("{group:04x},{element:04x}");
        if let Some(description) = DICOM_DICTIONARY.description.get(&(group, element)) {
            java_key = format!("{java_key} {description}");
        }
        attrs.extra.insert(java_key, decoded.trim().to_string());
    }
    let key = format!("({:04X},{:04X})", group, element);
    attrs.extra.insert(key, decoded.clone());
    if let Some((name, _)) = dicom_tag_info(group, element) {
        attrs.extra.insert(name.to_string(), decoded);
    }
}

/// Parse a Pixel Spacing (0028,0030) DS value "rowSpacing\colSpacing", mirroring
/// DicomReader.parsePixelSpacing: pixelSizeY = first component, pixelSizeX = last.
/// Returns (pixel_size_x, pixel_size_y) in millimetres.
fn parse_pixel_spacing(value: &str) -> (Option<f64>, Option<f64>) {
    let Some(sep) = value.find('\\') else {
        return (None, None);
    };
    let y = value[..sep].trim().parse::<f64>().ok();
    let last = value.rfind('\\').unwrap_or(sep);
    let x = value[last + 1..].trim().parse::<f64>().ok();
    (x, y)
}

/// Parse an Image Position (Patient) (0020,0032) DS value "x\y\z" into three
/// optional doubles, mirroring DicomReader.addInfo IMAGE_POSITION_PATIENT. A
/// missing or non-numeric component yields None for that axis.
fn parse_image_position(value: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    // Java replaces '\\' with '_' then splits on '_'.
    let parts: Vec<&str> = value.split('\\').collect();
    let x = parts.first().and_then(|s| s.trim().parse::<f64>().ok());
    let y = parts.get(1).and_then(|s| s.trim().parse::<f64>().ok());
    let z = parts.get(2).and_then(|s| s.trim().parse::<f64>().ok());
    (
        if parts.is_empty() { None } else { x },
        if parts.len() > 1 { y } else { None },
        if parts.len() > 2 { z } else { None },
    )
}

/// Scan a sequence (SQ) value blob for the first occurrence of a nested data
/// element with the given group/element, returning its trimmed string value.
/// Used to read Optical Path Description (0048,0107) out of the Optical Path
/// Sequence (0048,0105) blob, mirroring DicomReader's child lookup. Items are
/// delimited by (FFFE,E000)/(FFFE,E00D); the implicit/explicit VR convention of
/// the enclosing dataset is honoured.
/// Collect matching values below a sequence value. Returns the number of
/// bytes consumed, ending after the delimiter of an undefined-length item or
/// sequence so that the caller can continue with the next sibling.
fn collect_nested_strings(
    blob: &[u8],
    explicit_vr: bool,
    little_endian: bool,
    target: (u16, u16),
    out: &mut Vec<String>,
    depth: usize,
) -> usize {
    if depth > 16 {
        return blob.len();
    }
    let mut cur = std::io::Cursor::new(blob);
    loop {
        let Ok((group, element)) = read_tag(&mut cur, little_endian) else {
            break;
        };
        if (group, element) == (0xFFFE, 0xE000) {
            let Ok(length) = read_u32(&mut cur, little_endian) else {
                break;
            };
            let start = cur.position() as usize;
            let end = if length == 0xFFFF_FFFF {
                start
                    + collect_nested_strings(
                        &blob[start..],
                        explicit_vr,
                        little_endian,
                        target,
                        out,
                        depth + 1,
                    )
            } else {
                let Some(end) = start.checked_add(length as usize) else {
                    break;
                };
                if end > blob.len() {
                    break;
                }
                collect_nested_strings(
                    &blob[start..end],
                    explicit_vr,
                    little_endian,
                    target,
                    out,
                    depth + 1,
                );
                end
            };
            cur.set_position(end as u64);
            continue;
        }
        if (group, element) == (0xFFFE, 0xE00D) || (group, element) == (0xFFFE, 0xE0DD) {
            let _ = read_u32(&mut cur, little_endian);
            break;
        }
        let Ok((vr, length)) = read_element_length_after_tag(&mut cur, explicit_vr, little_endian)
        else {
            break;
        };
        let start = cur.position() as usize;
        if length == 0xFFFF_FFFF {
            // Undefined-length sequence: items followed by a delimiter.
            let used = collect_nested_strings(
                &blob[start..],
                explicit_vr,
                little_endian,
                target,
                out,
                depth + 1,
            );
            cur.set_position((start + used) as u64);
            continue;
        }
        let Some(end) = start.checked_add(length as usize) else {
            break;
        };
        if end > blob.len() {
            break;
        }
        if (group, element) == target {
            let v = &blob[start..end];
            out.push(
                decode_dicom_metadata_value(&vr, group, element, v, little_endian)
                    .unwrap_or_else(|| ascii_trim(v)),
            );
        }
        // Implicit VR sequences are recognized by their first item tag.
        let item = if little_endian {
            [0xFE, 0xFF, 0x00, 0xE0]
        } else {
            [0xFF, 0xFE, 0xE0, 0x00]
        };
        if vr == *b"SQ" || (!explicit_vr && blob[start..end].starts_with(&item)) {
            collect_nested_strings(
                &blob[start..end],
                explicit_vr,
                little_endian,
                target,
                out,
                depth + 1,
            );
        }
        cur.set_position(end as u64);
    }
    (cur.position() as usize).min(blob.len())
}

fn find_nested_string(
    blob: &[u8],
    explicit_vr: bool,
    little_endian: bool,
    target: (u16, u16),
) -> Option<String> {
    let mut values = Vec::new();
    collect_nested_strings(blob, explicit_vr, little_endian, target, &mut values, 0);
    values.into_iter().next()
}

#[derive(Default)]
struct FramePosition {
    col: Option<u32>,
    row: Option<u32>,
    z: Option<f64>,
    path: Option<String>,
}

#[derive(Default)]
struct SlideIndex {
    // (logical plane, Y) -> sorted (X, source frame)
    rows: BTreeMap<(u32, u32), Vec<(u32, u32)>>,
    channels: u32,
    depth: u32,
}

/// Read item and sequence delimiters at their own nesting level. Each
/// top-level item reserves one source frame even if it has no position.
struct FrameParser {
    explicit: bool,
    little: bool,
    frames: Vec<FramePosition>,
}

impl FrameParser {
    fn walk(
        &mut self,
        r: &mut (impl Read + Seek),
        length: u64,
        limit: u64,
        depth: u32,
        sequence: bool,
    ) -> Result<()> {
        let invalid = || BioFormatsError::InvalidData("Invalid DICOM functional group".into());
        if depth > 64 {
            return Err(invalid());
        }
        let indefinite = length == u32::MAX as u64;
        let end = if indefinite {
            limit
        } else {
            r.stream_position()?
                .checked_add(length)
                .filter(|&v| v <= limit)
                .ok_or_else(invalid)?
        };
        loop {
            let at = r.stream_position()?;
            if at == end && !indefinite {
                return Ok(());
            }
            if end.saturating_sub(at) < 8 {
                return Err(invalid());
            }
            let tag = read_tag(r, self.little)?;
            if tag.0 == 0xfffe {
                let len = u64::from(read_u32(r, self.little)?);
                if tag.1 == 0xe000 && sequence {
                    if depth == 0 {
                        self.frames.push(FramePosition::default());
                    }
                    self.walk(r, len, end, depth + 1, false)?;
                    continue;
                }
                if indefinite && len == 0 && tag.1 == if sequence { 0xe0dd } else { 0xe00d } {
                    return Ok(());
                }
                return Err(invalid());
            }
            if sequence {
                return Err(invalid());
            }
            let (vr, len) = read_element_length_after_tag(r, self.explicit, self.little)?;
            if &vr == b"SQ" || len == u32::MAX as u64 || matches!(tag, (0x0048, 0x021a | 0x0207)) {
                self.walk(r, len, end, depth + 1, true)?;
                continue;
            }
            let next = r
                .stream_position()?
                .checked_add(len)
                .filter(|&n| n <= end)
                .ok_or_else(invalid)?;
            let frame = self.frames.last_mut().ok_or_else(invalid)?;
            match tag {
                (0x0048, 0x021e | 0x021f) => {
                    let value = match len {
                        4 => read_u32(r, self.little)? as i32,
                        2 => {
                            (if self.little {
                                read_u16_le(r)?
                            } else {
                                read_u16_be(r)?
                            }) as i32
                        }
                        _ => return Err(invalid()),
                    };
                    let pos = (value > 0).then_some(value as u32);
                    if tag.1 == 0x021e {
                        frame.col = pos;
                    } else {
                        frame.row = pos;
                    }
                }
                (0x0040, 0x074a) | (0x0048, 0x0106) if len <= 256 => {
                    let mut buf = [0; 256];
                    r.read_exact(&mut buf[..len as usize])?;
                    let value = ascii_trim(&buf[..len as usize]);
                    if tag.0 == 0x0040 {
                        frame.z = Some(
                            value
                                .parse::<f64>()
                                .ok()
                                .filter(|v| v.is_finite())
                                .ok_or_else(invalid)?,
                        );
                    } else {
                        frame.path = Some(value);
                    }
                }
                _ => {
                    r.seek(SeekFrom::Start(next))?;
                }
            }
        }
    }
}

fn prepare_slide(a: &mut DicomAttrs) -> Result<()> {
    if !is_slide_matrix(a)
        && !(a.total_pixel_matrix_columns > 0
            && a.total_pixel_matrix_rows > 0
            && a.tile_positions
                .iter()
                .any(|f| f.z.is_some() || f.path.is_some()))
    {
        return Ok(());
    }
    let unsupported = || {
        BioFormatsError::UnsupportedFormat(
            "DICOM slide has inconsistent or unsupported focal planes or optical paths".into(),
        )
    };
    if a.columns == 0 || a.rows == 0 {
        return Err(unsupported());
    }
    let mut slide = SlideIndex::default();
    let mut zs: Vec<_> = a.tile_positions.iter().filter_map(|f| f.z).collect();
    zs.sort_by(f64::total_cmp);
    zs.dedup();
    let mut paths = std::mem::take(&mut a.optical_ids);
    if paths.is_empty() {
        paths = a
            .tile_positions
            .iter()
            .filter_map(|f| f.path.clone())
            .collect();
        paths.sort_unstable();
        paths.dedup();
    }
    slide.depth = a.focal_planes.max(zs.len() as u32).max(1);
    slide.channels = a.optical_paths.max(paths.len() as u32).max(1);
    let count = slide
        .depth
        .checked_mul(slide.channels)
        .ok_or_else(unsupported)?;
    if (slide.channels > 1 && a.samples_per_pixel > 1)
        || (slide.channels > 1 && !paths.is_empty() && paths.len() != slide.channels as usize)
        || (slide.depth > 1 && !zs.is_empty() && zs.len() != slide.depth as usize)
        || (a.focal_planes > 0 && slide.depth != a.focal_planes)
        || (a.optical_paths > 0 && slide.channels != a.optical_paths)
    {
        return Err(unsupported());
    }
    if a.tile_positions
        .iter()
        .any(|f| f.col.is_some() || f.row.is_some())
    {
        if a.tile_positions.len() > a.number_of_frames as usize {
            return Err(unsupported());
        }
        for (frame, pos) in a.tile_positions.iter().enumerate() {
            let (Some(x), Some(y)) = (pos.col, pos.row) else {
                continue;
            };
            let z = match pos.z {
                Some(v) => zs
                    .binary_search_by(|n| n.partial_cmp(&v).unwrap())
                    .map_err(|_| unsupported())? as u32,
                None if slide.depth == 1 => 0,
                None => return Err(unsupported()),
            };
            let c = match &pos.path {
                Some(id) => paths.iter().position(|v| v == id).ok_or_else(unsupported)? as u32,
                None if slide.channels == 1 => 0,
                None => return Err(unsupported()),
            };
            slide
                .rows
                .entry((z * slide.channels + c, y - 1))
                .or_default()
                .push((x - 1, frame as u32));
        }
        for row in slide.rows.values_mut() {
            row.sort_unstable();
            if row.windows(2).any(|p| p[0].0 == p[1].0) {
                return Err(unsupported());
            }
        }
        if slide.rows.is_empty() {
            return Err(unsupported());
        }
    } else {
        let tiles = u64::from(a.total_pixel_matrix_columns.div_ceil(a.columns.into()))
            * u64::from(a.total_pixel_matrix_rows.div_ceil(a.rows.into()));
        // A concatenation part holds frames from its offset onwards.
        let frames = u64::from(a.concatenation_offset) + u64::from(a.number_of_frames);
        if (frames > tiles && count == 1)
            || (count > 1
                && if a.concatenation_uid.is_some() {
                    frames > tiles * u64::from(count)
                } else {
                    tiles.checked_mul(count.into()) != Some(a.number_of_frames.into())
                })
        {
            return Err(unsupported());
        }
    }
    // The slide coordinate system is distinct from Image Position (Patient).
    // Only the latter populates patient-space plane metadata.
    a.slide = slide;
    a.tile_positions = Vec::new();
    Ok(())
}

fn read_tag(r: &mut impl Read, little_endian: bool) -> std::io::Result<(u16, u16)> {
    let group = if little_endian {
        read_u16_le(r)?
    } else {
        read_u16_be(r)?
    };
    let element = if little_endian {
        read_u16_le(r)?
    } else {
        read_u16_be(r)?
    };
    Ok((group, element))
}

fn read_u32(r: &mut impl Read, little_endian: bool) -> std::io::Result<u32> {
    if little_endian {
        read_u32_le(r)
    } else {
        read_u32_be(r)
    }
}

fn read_element_length_after_tag(
    r: &mut impl Read,
    explicit_vr: bool,
    little_endian: bool,
) -> std::io::Result<([u8; 2], u64)> {
    if explicit_vr {
        let mut vr = [0u8; 2];
        r.read_exact(&mut vr)?;
        // DicomTag.getLength: bytes that are not a VR start an implicit
        // 32-bit length, e.g. inside an undefined-length UN (PS3.5 6.2.2).
        if !is_valid_vr(&vr) {
            let mut high = [0u8; 2];
            r.read_exact(&mut high)?;
            let bytes = [vr[0], vr[1], high[0], high[1]];
            let length = if little_endian {
                u32::from_le_bytes(bytes)
            } else {
                u32::from_be_bytes(bytes)
            };
            return Ok((*b"??", length as u64));
        }
        let length = if vr_has_long_length(&vr) {
            let mut reserved = [0u8; 2];
            r.read_exact(&mut reserved)?;
            read_u32(r, little_endian)? as u64
        } else if little_endian {
            read_u16_le(r)? as u64
        } else {
            read_u16_be(r)? as u64
        };
        Ok((vr, length))
    } else {
        Ok((*b"??", read_u32(r, little_endian)? as u64))
    }
}

fn skip_value(
    r: &mut (impl Read + Seek),
    length: u64,
    explicit_vr: bool,
    little_endian: bool,
    depth: u32,
) -> Result<()> {
    if length == 0xFFFF_FFFF {
        skip_undefined_length_sequence(r, little_endian, explicit_vr, depth + 1)
    } else {
        r.seek(SeekFrom::Current(length as i64))
            .map_err(BioFormatsError::Io)?;
        Ok(())
    }
}

fn skip_undefined_length_item(
    r: &mut (impl Read + Seek),
    little_endian: bool,
    explicit_vr: bool,
    depth: u32,
) -> Result<()> {
    // Each nesting level costs only eight bytes of input; bound the
    // recursion like FrameParser so corrupt files cannot exhaust the stack.
    if depth > 64 {
        return Err(BioFormatsError::InvalidData(
            "DICOM sequence nesting too deep".into(),
        ));
    }
    loop {
        let (group, element) = match read_tag(r, little_endian) {
            Ok(tag) => tag,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(BioFormatsError::Io(err)),
        };

        match (group, element) {
            (0xFFFE, 0xE00D) | (0xFFFE, 0xE0DD) => {
                let _length = read_u32(r, little_endian).map_err(BioFormatsError::Io)?;
                return Ok(());
            }
            (0xFFFE, 0xE000) => {
                let length = read_u32(r, little_endian).map_err(BioFormatsError::Io)? as u64;
                if length == 0xFFFF_FFFF {
                    skip_undefined_length_item(r, little_endian, explicit_vr, depth + 1)?;
                } else {
                    r.seek(SeekFrom::Current(length as i64))
                        .map_err(BioFormatsError::Io)?;
                }
            }
            _ => {
                let (_vr, length) = read_element_length_after_tag(r, explicit_vr, little_endian)
                    .map_err(BioFormatsError::Io)?;
                skip_value(r, length, explicit_vr, little_endian, depth)?;
            }
        }
    }
}

fn skip_undefined_length_sequence(
    r: &mut (impl Read + Seek),
    little_endian: bool,
    explicit_vr: bool,
    depth: u32,
) -> Result<()> {
    if depth > 64 {
        return Err(BioFormatsError::InvalidData(
            "DICOM sequence nesting too deep".into(),
        ));
    }
    loop {
        let (group, element) = match read_tag(r, little_endian) {
            Ok(tag) => tag,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(BioFormatsError::Io(err)),
        };

        match (group, element) {
            (0xFFFE, 0xE0DD) => {
                let _length = read_u32(r, little_endian).map_err(BioFormatsError::Io)?;
                return Ok(());
            }
            (0xFFFE, 0xE000) => {
                let length = read_u32(r, little_endian).map_err(BioFormatsError::Io)? as u64;
                if length == 0xFFFF_FFFF {
                    skip_undefined_length_item(r, little_endian, explicit_vr, depth + 1)?;
                } else {
                    r.seek(SeekFrom::Current(length as i64))
                        .map_err(BioFormatsError::Io)?;
                }
            }
            (0xFFFE, 0xE00D) => {
                let _length = read_u32(r, little_endian).map_err(BioFormatsError::Io)?;
                return Ok(());
            }
            _ => {
                let (_vr, length) = read_element_length_after_tag(r, explicit_vr, little_endian)
                    .map_err(BioFormatsError::Io)?;
                skip_value(r, length, explicit_vr, little_endian, depth)?;
            }
        }
    }
}

// A compressed frame consists only of item values. Using the offset of
// the next frame or EOF would include item headers and trailing elements.
fn read_fragment_values<'a>(
    file: &mut File,
    fragments: &[PixelFragment],
    destination: impl FnOnce(usize) -> Result<&'a mut [u8]>,
) -> Result<usize> {
    let end = file.metadata()?.len();
    let mut total = 0usize;
    for fragment in fragments {
        if fragment.offset > end || fragment.length > end - fragment.offset {
            return Err(BioFormatsError::Format("Truncated DICOM frame".into()));
        }
        total = usize::try_from(fragment.length)
            .ok()
            .and_then(|length| total.checked_add(length))
            .ok_or_else(|| BioFormatsError::Format("DICOM frame size overflow".into()))?;
    }
    if total > 0 {
        let mut remaining = destination(total)?;
        for fragment in fragments {
            let (part, rest) = remaining.split_at_mut(fragment.length as usize);
            file.seek(SeekFrom::Start(fragment.offset))?;
            file.read_exact(part)?;
            remaining = rest;
        }
    }
    Ok(total)
}

fn frames_from_fragments(
    fragments: &[(u64, PixelFragment)],
    offsets: &[u64],
    number_of_frames: u32,
) -> Result<Vec<EncapsulatedFrame>> {
    let count = number_of_frames.max(1) as usize;
    let invalid = || {
        BioFormatsError::InvalidData("DICOM frame offsets do not match fragment boundaries".into())
    };
    if count > fragments.len()
        || !offsets.is_empty()
            && (offsets.len() != count
                || offsets[0] != 0
                || offsets.windows(2).any(|p| p[0] >= p[1]))
    {
        return Err(invalid());
    }
    if offsets.is_empty() && count != 1 && fragments.len() != count {
        return Err(invalid());
    }
    let first = fragments[0].0;
    let mut frames = Vec::with_capacity(count);
    for (start, fragment) in fragments {
        let boundary = if offsets.is_empty() {
            frames.is_empty() || count == fragments.len()
        } else {
            offsets.get(frames.len()) == Some(&(start - first))
        };
        if boundary {
            frames.push(EncapsulatedFrame::default());
        }
        frames
            .last_mut()
            .ok_or_else(invalid)?
            .fragments
            .push(fragment.clone());
    }
    if frames.len() != count {
        return Err(invalid());
    }
    Ok(frames)
}

fn parse_encapsulated_pixel_data(
    r: &mut (impl Read + Seek),
    number_of_frames: u32,
    syntax: EncapsulatedSyntax,
    mut offsets: Vec<u64>,
    file_len: u64,
) -> Result<Vec<EncapsulatedFrame>> {
    let mut fragments = Vec::new();
    let mut saw_basic_offset_table = false;

    loop {
        let item_start = r.stream_position().map_err(BioFormatsError::Io)?;
        let (group, element) = match read_tag(r, true) {
            Ok(tag) => tag,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(BioFormatsError::Io(err)),
        };
        let length = read_u32_le(r).map_err(BioFormatsError::Io)? as u64;

        match (group, element) {
            (0xFFFE, 0xE0DD) => break,
            (0xFFFE, 0xE000) => {
                let value_offset = r.stream_position().map_err(BioFormatsError::Io)?;
                if length > file_len.saturating_sub(value_offset) {
                    return Err(BioFormatsError::InvalidData(
                        "Truncated DICOM fragment".into(),
                    ));
                }
                if !saw_basic_offset_table {
                    if length > 0 {
                        if !offsets.is_empty() || length != 4 * u64::from(number_of_frames.max(1)) {
                            return Err(BioFormatsError::InvalidData(
                                "Invalid DICOM basic offset table".into(),
                            ));
                        }
                        for _ in 0..length / 4 {
                            offsets.push(u64::from(read_u32_le(r)?));
                        }
                    }
                    saw_basic_offset_table = true;
                } else {
                    fragments.push((
                        item_start,
                        PixelFragment {
                            offset: value_offset,
                            length,
                        },
                    ));
                    r.seek(SeekFrom::Current(length as i64))
                        .map_err(BioFormatsError::Io)?;
                }
            }
            _ => break,
        }
    }

    // With no offset table, one fragment per frame is unambiguous. For
    // fragmented JPEG/J2K, check EOI/EOC at item boundaries, allowing the
    // one byte of DICOM padding. Never concatenate distinct images.
    if offsets.is_empty()
        && number_of_frames > 1
        && fragments.len() > number_of_frames as usize
        && matches!(
            syntax,
            EncapsulatedSyntax::Jpeg | EncapsulatedSyntax::Jpeg2000
        )
    {
        let mut start = true;
        for (item, f) in &fragments {
            if start {
                offsets.push(item - fragments[0].0);
            }
            let n = f.length.min(3);
            r.seek(SeekFrom::Start(f.offset + f.length - n))?;
            let mut tail = [0; 3];
            r.read_exact(&mut tail[..n as usize])?;
            start = tail[..n as usize].ends_with(&[0xff, 0xd9]) || tail == [0xff, 0xd9, 0];
        }
        if !start {
            return Err(BioFormatsError::InvalidData(
                "Ambiguous DICOM fragment boundaries".into(),
            ));
        }
    }
    frames_from_fragments(&fragments, &offsets, number_of_frames)
}

fn parse_dicom(path: &Path) -> Result<DicomAttrs> {
    let f = File::open(path).map_err(BioFormatsError::Io)?;
    // File length is used to bound element-value allocations: a corrupt or
    // malicious `length` field must never trigger a multi-GB allocation. The
    // Java reader streams/skips through the file, so an element value can never
    // exceed the bytes physically present.
    let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();
    let mut r = BufReader::new(f);

    let mut attrs = DicomAttrs {
        little_endian: true,
        explicit_vr: true,
        ..Default::default()
    };

    // DICOM Part 10 files have a 128-byte preamble followed by "DICM".
    // Raw datasets may legally start at the first data element instead.
    let mut preamble = [0u8; 132];
    let n = r.read(&mut preamble).map_err(BioFormatsError::Io)?;
    if n >= 132 && &preamble[128..132] == b"DICM" {
        r.seek(SeekFrom::Start(132)).map_err(BioFormatsError::Io)?;
    } else {
        r.seek(SeekFrom::Start(0)).map_err(BioFormatsError::Io)?;
    }

    // ── Phase 1: Parse meta file information (group 0002) ───────────────────
    // Group 0002 is ALWAYS Explicit VR Little Endian
    loop {
        let pos = r.stream_position().map_err(BioFormatsError::Io)?;
        let group = match read_u16_le(&mut r) {
            Ok(g) => g,
            Err(_) => break,
        };
        let element = read_u16_le(&mut r).map_err(BioFormatsError::Io)?;

        if group != 0x0002 {
            // Rewind and parse rest with detected transfer syntax
            r.seek(SeekFrom::Start(pos)).map_err(BioFormatsError::Io)?;
            break;
        }

        // Explicit VR
        let mut vr = [0u8; 2];
        r.read_exact(&mut vr).map_err(BioFormatsError::Io)?;
        let length = if vr_has_long_length(&vr) {
            let mut reserved = [0u8; 2];
            r.read_exact(&mut reserved).map_err(BioFormatsError::Io)?;
            read_u32_le(&mut r).map_err(BioFormatsError::Io)? as u64
        } else {
            read_u16_le(&mut r).map_err(BioFormatsError::Io)? as u64
        };

        // Guard against an implausible length (corrupt header): the value
        // cannot extend past the end of the file.
        let cur = r.stream_position().map_err(BioFormatsError::Io)?;
        if length > file_len.saturating_sub(cur) {
            return Err(BioFormatsError::InvalidData(
                "DICOM meta element length exceeds file size".into(),
            ));
        }
        let mut value = vec![0u8; length as usize];
        r.read_exact(&mut value).map_err(BioFormatsError::Io)?;

        // DicomReader.addInfo also records the file meta elements.
        store_dicom_metadata(&mut attrs, &vr, group, element, &value);
        if group == 0x0002 && element == 0x0010 {
            // Transfer Syntax UID
            attrs.transfer_syntax = ascii_trim(&value);
        }
    }

    // Determine VR mode and endianness from transfer syntax
    match attrs.transfer_syntax.trim_end_matches('\0') {
        "1.2.840.10008.1.2" => {
            // Implicit VR Little Endian
            attrs.explicit_vr = false;
            attrs.little_endian = true;
        }
        "1.2.840.10008.1.2.1.99" => {
            return Err(BioFormatsError::UnsupportedFormat(
                "DICOM Deflated Explicit VR Little Endian dataset compression is unsupported"
                    .into(),
            ))
        }
        "1.2.840.10008.1.2.2" => {
            // Explicit VR Big Endian (deprecated)
            attrs.explicit_vr = true;
            attrs.little_endian = false;
        }
        _ => {
            // Default: Explicit VR Little Endian (1.2.840.10008.1.2.1 or unknown)
            attrs.explicit_vr = true;
            attrs.little_endian = true;
        }
    }

    // DicomTag.getLength infers implicit VR whenever the two bytes after a
    // tag are not a known VR, even if the transfer syntax says explicit.
    let first_element = r.stream_position().map_err(BioFormatsError::Io)?;
    let mut extended_offsets = Vec::new();
    let mut palette_descriptors: [Option<(usize, i32, u16)>; 3] = [None, None, None];
    let mut palette_data: [Option<Vec<u16>>; 3] = [None, None, None];

    // ── Phase 2: Parse remaining data elements ──────────────────────────────
    loop {
        let pos = r.stream_position().map_err(BioFormatsError::Io)?;
        let (group, element) = match read_tag(&mut r, attrs.little_endian) {
            Ok(tag) => tag,
            Err(_) => break,
        };

        // Detect delimiter tags
        if group == 0xFFFE && (element == 0xE000 || element == 0xE00D || element == 0xE0DD) {
            // Item / Item Delimitation / Sequence Delimitation
            let _len = read_u32_le(&mut r).map_err(BioFormatsError::Io)?;
            continue;
        }

        let (vr, length) = if attrs.explicit_vr {
            let mut vr = [0u8; 2];
            r.read_exact(&mut vr).map_err(BioFormatsError::Io)?;
            if !is_valid_vr(&vr) && pos == first_element {
                attrs.explicit_vr = false;
                attrs.little_endian = true;
                r.seek(SeekFrom::Start(pos)).map_err(BioFormatsError::Io)?;
                continue;
            }
            r.seek_relative(-2).map_err(BioFormatsError::Io)?;
            read_element_length_after_tag(&mut r, true, attrs.little_endian)
                .map_err(BioFormatsError::Io)?
        } else {
            // Implicit VR: just 4-byte length
            let length = if attrs.little_endian {
                read_u32_le(&mut r).map_err(BioFormatsError::Io)? as u64
            } else {
                read_u32_be(&mut r).map_err(BioFormatsError::Io)? as u64
            };
            (*b"??", length)
        };

        if (group, element) == (0x5200, 0x9230) && attrs.wsi {
            let mut parser = FrameParser {
                explicit: attrs.explicit_vr,
                little: attrs.little_endian,
                frames: Vec::new(),
            };
            parser.walk(&mut r, length, file_len, 0, true)?;
            attrs.tile_positions = parser.frames;
            continue;
        }
        let value = if length == 0xFFFFFFFF {
            if group == 0x7FE0 && element == 0x0010 {
                // Encapsulated pixel data: Basic Offset Table followed by fragments.
                attrs.pixel_data_offset = r.stream_position().map_err(BioFormatsError::Io)?;
                attrs.pixel_data_length = 0;
                attrs.encapsulated = true;
                attrs.encapsulated_frames = parse_encapsulated_pixel_data(
                    &mut r,
                    attrs.number_of_frames,
                    classify_transfer_syntax(&attrs.transfer_syntax),
                    extended_offsets,
                    file_len,
                )?;
                break;
            }
            // Other undefined-length sequences can be skipped at item
            // boundaries. Java reads nested values regardless of length
            // encoding, so keep the sequences whose children are used below.
            let start = r.stream_position().map_err(BioFormatsError::Io)?;
            skip_undefined_length_sequence(&mut r, attrs.little_endian, attrs.explicit_vr, 0)?;
            if !matches!(
                (group, element),
                (0x0048, 0x0105) | (0x0040, 0x0560) | (0x5200, 0x9229)
            ) {
                continue;
            }
            let end = r.stream_position().map_err(BioFormatsError::Io)?;
            // Skipped item lengths are not checked; never size the value
            // from a position past the end of the file.
            if end > file_len {
                return Err(BioFormatsError::InvalidData(
                    "DICOM sequence length exceeds file size".into(),
                ));
            }
            r.seek(SeekFrom::Start(start))
                .map_err(BioFormatsError::Io)?;
            let mut value = vec![0u8; (end - start) as usize];
            r.read_exact(&mut value).map_err(BioFormatsError::Io)?;
            value
        } else {
            if (group, element) == (0x7fe0, 1) {
                if length != 8 * u64::from(attrs.number_of_frames.max(1))
                    || length > file_len.saturating_sub(r.stream_position()?)
                {
                    return Err(BioFormatsError::InvalidData(
                        "Invalid DICOM extended offset table".into(),
                    ));
                }
                for _ in 0..length / 8 {
                    let mut offset = [0; 8];
                    r.read_exact(&mut offset)?;
                    extended_offsets.push(u64::from_le_bytes(offset));
                }
                continue;
            }
            // Pixel data: record offset and length, stop parsing
            if group == 0x7FE0 && element == 0x0010 {
                attrs.pixel_data_offset = r.stream_position().map_err(BioFormatsError::Io)?;
                attrs.pixel_data_length = length;
                attrs.pixel_data_ow = &vr == b"OW";
                break;
            }

            // Read value bytes for other elements
            let value_start = r.stream_position().map_err(BioFormatsError::Io)?;
            // Guard against an implausible length (corrupt element): the value
            // cannot extend past the end of the file. This prevents a huge
            // `vec![0u8; length]` allocation on malformed input.
            if length > file_len.saturating_sub(value_start) {
                return Err(BioFormatsError::InvalidData(
                    "DICOM element length exceeds file size".into(),
                ));
            }
            let mut value = vec![0u8; length as usize];
            r.read_exact(&mut value).map_err(BioFormatsError::Io)?;
            value
        };
        store_dicom_metadata(&mut attrs, &vr, group, element, &value);

        // Decode key imaging tags
        let read_u16 = |v: &[u8]| -> u16 { read_u16_value(v, attrs.little_endian) };
        let read_u32_val = |v: &[u8]| -> u32 {
            if v.len() >= 4 {
                if attrs.little_endian {
                    u32::from_le_bytes([v[0], v[1], v[2], v[3]])
                } else {
                    u32::from_be_bytes([v[0], v[1], v[2], v[3]])
                }
            } else {
                0
            }
        };

        match (group, element) {
            (0x0028, 0x0008) => {
                // Number of Frames (IS string)
                let s = ascii_trim(&value);
                let trimmed = s.trim();
                let frames = if trimmed.is_empty() {
                    1
                } else {
                    trimmed.parse().map_err(|_| {
                        BioFormatsError::InvalidData(format!(
                            "DICOM: invalid NumberOfFrames value: {trimmed}"
                        ))
                    })?
                };
                // Java DicomReader only updates imagesPerFile for values > 1;
                // zero falls through to the later default of one frame.
                attrs.number_of_frames = frames.max(1);
            }
            (0x0028, 0x0004) => attrs.photometric_interpretation = ascii_trim(&value),
            (0x0028, 0x0010) => {
                // Java DicomReader keeps the largest Rows value seen.
                attrs.rows = attrs.rows.max(read_u16(&value));
            }
            (0x0028, 0x0011) => {
                // Java DicomReader keeps the largest Columns value seen.
                attrs.columns = attrs.columns.max(read_u16(&value));
            }
            (0x0028, 0x0002) => attrs.samples_per_pixel = read_u16(&value),
            (0x0028, 0x0006) => {
                attrs.planar_configuration = read_u16(&value);
                attrs.planar_configuration_present = true;
            }
            (0x0028, 0x0100) => attrs.bits_allocated = read_u16(&value),
            (0x0028, 0x0101) => attrs.bits_stored = read_u16(&value),
            (0x0028, 0x0102) => attrs.high_bit = read_u16(&value),
            (0x0028, 0x0103) => attrs.pixel_representation = read_u16(&value),
            (0x0028, 0x1050) => {
                // Window Center (DS). DicomReader.centerPixelValue: -1 when empty.
                let s = ascii_trim(&value);
                let first = s.split('\\').next().unwrap_or("").trim();
                attrs.center_pixel_value = if first.is_empty() {
                    -1
                } else {
                    first.parse::<f64>().map(|f| f as i32).unwrap_or(-1)
                };
            }
            (0x0028, 0x1051) => {
                // Window Width (DS). DicomReader.maxPixelRange: -1 when empty.
                let s = ascii_trim(&value);
                let first = s.split('\\').next().unwrap_or("").trim();
                attrs.max_pixel_range = if first.is_empty() {
                    -1
                } else {
                    first.parse::<f64>().map(|f| f as i32).unwrap_or(-1)
                };
            }
            (0x0028, 0x1101) => {
                palette_descriptors[0] = parse_lut_descriptor(&value, attrs.little_endian)
            }
            (0x0028, 0x1102) => {
                palette_descriptors[1] = parse_lut_descriptor(&value, attrs.little_endian)
            }
            (0x0028, 0x1103) => {
                palette_descriptors[2] = parse_lut_descriptor(&value, attrs.little_endian)
            }
            (0x0028, 0x1201) => {
                let (entries, _, bits) = palette_descriptors[0].unwrap_or((value.len() / 2, 0, 16));
                palette_data[0] = Some(parse_lut_data(
                    &value,
                    entries,
                    bits,
                    attrs.little_endian,
                    false,
                ));
            }
            (0x0028, 0x1202) => {
                let (entries, _, bits) = palette_descriptors[1].unwrap_or((value.len() / 2, 0, 16));
                palette_data[1] = Some(parse_lut_data(
                    &value,
                    entries,
                    bits,
                    attrs.little_endian,
                    false,
                ));
            }
            (0x0028, 0x1203) => {
                let (entries, _, bits) = palette_descriptors[2].unwrap_or((value.len() / 2, 0, 16));
                palette_data[2] = Some(parse_lut_data(
                    &value,
                    entries,
                    bits,
                    attrs.little_endian,
                    false,
                ));
            }
            (0x0008, 0x0008) => {
                // Image Type (CS): keep only the first occurrence (DicomReader.imageType).
                if attrs.image_type.is_none() {
                    attrs.image_type = Some(ascii_trim(&value));
                }
            }
            (0x0008, 0x0023) => attrs.content_date = Some(ascii_trim(&value)), // Content Date
            (0x0008, 0x0033) => attrs.content_time = Some(ascii_trim(&value)), // Content Time
            (0x0008, 0x002A) => {
                let stamp = ascii_trim(&value);
                if stamp.len() >= 8 && !attrs.extra.contains_key("AcquisitionDate") {
                    attrs
                        .extra
                        .insert("AcquisitionDate".into(), stamp[0..8].to_string());
                }
                if stamp.len() > 8 && !attrs.extra.contains_key("AcquisitionTime") {
                    attrs
                        .extra
                        .insert("AcquisitionTime".into(), stamp[8..].to_string());
                }
            }
            (0x0008, 0x0030) => attrs.study_time = Some(ascii_trim(&value)), // Study Time
            (0x0028, 0x0030) => {
                // Pixel Spacing (DS): "rowSpacing\colSpacing".
                let (x, y) = parse_pixel_spacing(&ascii_trim(&value));
                attrs.pixel_size_x = x;
                attrs.pixel_size_y = y;
            }
            (0x0018, 0x0088) => {
                // Spacing Between Slices (DS) → pixelSizeZ (DicomReader.SLICE_SPACING).
                attrs.pixel_size_z = ascii_trim(&value).trim().parse::<f64>().ok();
            }
            (0x0020, 0x0032) => {
                // Image Position (Patient) (DS): "x\y\z".
                let (x, y, z) = parse_image_position(&ascii_trim(&value));
                attrs.position_x.push(x);
                attrs.position_y.push(y);
                attrs.position_z.push(z);
            }
            (0x0048, 0x0105) => {
                // Optical Path Sequence: collect each item's Optical Path
                // Description (0048,0107) as a channel name. Java iterates all
                // sequence children, so collect every nested match.
                let mut descriptions = Vec::new();
                collect_nested_strings(
                    &value,
                    attrs.explicit_vr,
                    attrs.little_endian,
                    (0x0048, 0x0107),
                    &mut descriptions,
                    0,
                );
                attrs.channel_names.extend(descriptions);
                collect_nested_strings(
                    &value,
                    attrs.explicit_vr,
                    attrs.little_endian,
                    (0x0048, 0x0106),
                    &mut attrs.optical_ids,
                    0,
                );
            }
            (0x0040, 0x0551) => attrs.specimen = Some(ascii_trim(&value)), // Specimen ID
            (0x0040, 0x0560) => {
                if let Some(specimen) = find_nested_string(
                    &value,
                    attrs.explicit_vr,
                    attrs.little_endian,
                    (0x0040, 0x0551),
                ) {
                    attrs.specimen = Some(specimen);
                }
            }
            (0x0048, 0x0006) | (0x0048, 0x0007) => {
                let v = read_u32_val(&value);
                if (group, element) == (0x0048, 0x0006) {
                    attrs.total_pixel_matrix_columns = v;
                } else {
                    attrs.total_pixel_matrix_rows = v;
                }
                if v > 0 {
                    attrs.wsi = true;
                }
            }
            (0x5200, 0x9229) => {
                // SHARED_FUNCTIONAL_GROUPS_SEQUENCE: PixelMeasuresSequence
                // carries the Pixel Spacing of enhanced and slide images.
                if let Some(spacing) = find_nested_string(
                    &value,
                    attrs.explicit_vr,
                    attrs.little_endian,
                    (0x0028, 0x0030),
                ) {
                    let (x, y) = parse_pixel_spacing(&spacing);
                    attrs.pixel_size_x = x;
                    attrs.pixel_size_y = y;
                }
            }
            (0x0020, 0x9161) => attrs.concatenation_uid = Some(ascii_trim(&value)),
            (0x0020, 0x9228) => attrs.concatenation_offset = read_u32_val(&value),
            (0x0028, 0x1221..=0x1223) => {
                let index = usize::from(element - 0x1221);
                let (entries, _, bits) = palette_descriptors[index].unwrap_or((65_536, 0, 16));
                palette_data[index] = Some(parse_lut_data(
                    &value,
                    entries,
                    bits,
                    attrs.little_endian,
                    true,
                ));
            }
            (0x0048, 0x0303) => attrs.focal_planes = read_u32_val(&value),
            (0x0048, 0x0302) => attrs.optical_paths = read_u32_val(&value),
            _ => {}
        }
        let _ = pos;
    }

    if attrs.number_of_frames == 0 {
        attrs.number_of_frames = 1;
    }
    // SamplesPerPixel (0028,0002) is absent in old ACR-NEMA / implicit-VR files
    // (e.g. monochrome MR); the DICOM default is 1. Apply it here so every
    // consumer (metadata + pixel-length validation + reads) sees a valid value.
    if attrs.samples_per_pixel == 0 {
        attrs.samples_per_pixel = 1;
    }
    let make_channel = |index: usize| -> Option<LutChannel> {
        let (_entries, first_mapped, _bits_per_entry) = palette_descriptors[index]?;
        let first_mapped = if attrs.pixel_representation == 1 {
            first_mapped as u16 as i16 as i32
        } else {
            first_mapped
        };
        let mut data = palette_data[index].clone()?;
        // Values below the first mapped value use the first entry.
        if first_mapped > 0 && !data.is_empty() {
            let first = data[0];
            data.splice(0..0, std::iter::repeat_n(first, first_mapped as usize));
        }
        Some(LutChannel { data })
    };
    attrs.palette = PaletteLut {
        red: make_channel(0),
        green: make_channel(1),
        blue: make_channel(2),
    };

    prepare_slide(&mut attrs)?;
    Ok(attrs)
}

// ── Multi-series companion-file grouping (DicomReader.makeFileList / ──────────
//    scanDirectory / addFileToList) ────────────────────────────────────────────
//
// Keep Java's date, time and specimen rules. Prefer study and series UIDs
// over SOP prefixes and keep incompatible pixel layouts in distinct series.

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct DicomLayout {
    width: u32,
    height: u32,
    samples: u16,
    paths: u32,
    allocated: u16,
    stored: u16,
    representation: u16,
    interleaved: bool,
    little_endian: bool,
    photometric: String,
}

#[derive(Clone)]
struct FilePlanes {
    count: u32,
    positions: [Vec<Option<f64>>; 3],
    /// Concatenation UID, frame offset and local frame count.
    concatenation: Option<(String, u32, u32)>,
}
impl From<DicomAttrs> for FilePlanes {
    fn from(a: DicomAttrs) -> Self {
        Self {
            count: logical_plane_count(&a),
            concatenation: a
                .concatenation_uid
                .clone()
                .map(|uid| (uid, a.concatenation_offset, a.number_of_frames)),
            positions: [a.position_x, a.position_y, a.position_z],
        }
    }
}

/// Grouping key extracted from a parsed DICOM file, mirroring the fields read
/// by `DicomReader.addFileToList`.
#[derive(Clone, Default)]
struct DicomGroupKey {
    date: Option<String>,
    time: Option<String>,
    study_time: Option<String>,
    instance: Option<i64>,
    series: i32,
    instance_uid: Option<String>,
    specimen: Option<String>,
    is_wsi: bool,
    study_uid: Option<String>,
    series_uid: Option<String>,
    concatenation_offset: u32,
    /// DicomFileInfo.compareTo sorts by the first zOffset: SliceLocation for
    /// a single-frame file, otherwise zero.
    z_offset: f64,
    /// DicomFileInfo.imageType / edf, the leading DicomFileInfo.compareTo keys.
    image_type: String,
    edf: bool,
    layout: DicomLayout,
}

/// DicomFileInfo.compareTo on the keys that separate image layouts: EDF images
/// last, ImageType tokens 2..n-2 in descending order (VOLUME before THUMBNAIL,
/// OVERVIEW, LABEL), then larger images first.
fn dicom_file_info_compare(
    (a_edf, a_type, a_layout): (bool, &str, &DicomLayout),
    (b_edf, b_type, b_layout): (bool, &str, &DicomLayout),
) -> std::cmp::Ordering {
    let at: Vec<&str> = a_type.split('\\').collect();
    let bt: Vec<&str> = b_type.split('\\').collect();
    let end = at.len().min(bt.len()).saturating_sub(1);
    a_edf
        .cmp(&b_edf)
        .then_with(|| {
            (2..end)
                .find(|&i| at[i] != bt[i])
                .map_or(std::cmp::Ordering::Equal, |i| bt[i].cmp(at[i]))
        })
        .then_with(|| b_layout.width.cmp(&a_layout.width))
        .then_with(|| b_layout.height.cmp(&a_layout.height))
}

fn first_value(s: &str) -> String {
    s.split('\\').next().unwrap_or("").trim().to_string()
}

fn group_key_from_attrs(a: &DicomAttrs) -> DicomGroupKey {
    let get = |tag: &str| a.extra.get(tag).map(|v| first_value(v));
    let date = get("AcquisitionDate").filter(|s| !s.is_empty());
    let time = get("AcquisitionTime").filter(|s| !s.is_empty());
    let study_time = a
        .study_time
        .clone()
        .or_else(|| get("StudyTime").filter(|s| !s.is_empty()));
    let instance = get("InstanceNumber")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as i64);
    let series = get("SeriesNumber")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as i32)
        .unwrap_or(0);
    let instance_uid = get("SOPInstanceUID").filter(|s| !s.is_empty());
    let specimen = a
        .specimen
        .clone()
        .or_else(|| get("SpecimenID").filter(|s| !s.is_empty()));
    let is_wsi = a.wsi || get("SOPClassUID").as_deref() == Some("1.2.840.10008.5.1.4.1.1.77.1.6");
    DicomGroupKey {
        date,
        time,
        study_time,
        instance,
        series,
        instance_uid,
        specimen,
        is_wsi,
        study_uid: get("StudyInstanceUID").filter(|s| !s.is_empty()),
        series_uid: get("SeriesInstanceUID").filter(|s| !s.is_empty()),
        concatenation_offset: a.concatenation_offset,
        z_offset: get("(0020,1041)")
            .filter(|_| a.number_of_frames == 1)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0),
        image_type: a.image_type.clone().unwrap_or_default(),
        // DicomReader: edf = ExtendedDepthOfField (0048,0012) is "yes".
        edf: a
            .extra
            .get("(0048,0012)")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("yes")),
        layout: DicomLayout {
            width: if is_slide_matrix(a) {
                a.total_pixel_matrix_columns
            } else {
                u32::from(a.columns)
            },
            height: if is_slide_matrix(a) {
                a.total_pixel_matrix_rows
            } else {
                u32::from(a.rows)
            },
            samples: a.samples_per_pixel,
            paths: a.slide.channels.max(1),
            allocated: java_effective_bits_allocated(a.bits_allocated),
            stored: a.bits_stored,
            representation: a.pixel_representation,
            interleaved: a.samples_per_pixel > 1
                && a.planar_configuration_present
                && a.planar_configuration == 0,
            little_endian: a.little_endian,
            photometric: a.photometric_interpretation.trim().into(),
        },
    }
}

/// Convert a DICOM TM value (HHMMSS.FFFFFF, optionally with ':' separators or a
/// +/- timezone) to microseconds. Mirrors DicomReader.getTimestampMicroseconds.
fn timestamp_microseconds(v: Option<&str>) -> i128 {
    let Some(v) = v else { return 0 };
    let mut v = v.trim().replace(':', "");
    if let Some(p) = v.find('+') {
        v.truncate(p);
    }
    if let Some(p) = v.find('-') {
        v.truncate(p);
    }
    if v.is_empty() {
        return 0;
    }
    let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
    let hours = digits
        .get(0..2)
        .and_then(|s| s.parse::<i128>().ok())
        .unwrap_or(0);
    let mut total = hours * 60 * 60;
    if let Some(m) = digits.get(2..4).and_then(|s| s.parse::<i128>().ok()) {
        total += m * 60;
    }
    if let Some(s) = digits.get(4..6).and_then(|s| s.parse::<i128>().ok()) {
        total += s;
    }
    total *= 1_000_000;
    if let Some(dot) = v.find('.') {
        if let Ok(frac) = v[dot + 1..].parse::<i128>() {
            total += frac;
        }
    }
    total
}

/// UID prefix match: all but the trailing two dot-separated components must be
/// equal (DicomReader.addFileToList).
fn instance_uid_prefix_matches(original: &Option<String>, candidate: &Option<String>) -> bool {
    match (original, candidate) {
        (Some(o), Some(c)) => {
            let ou: Vec<&str> = o.split('.').collect();
            let cu: Vec<&str> = c.split('.').collect();
            let count = ou.len().min(cu.len()).saturating_sub(2);
            (0..count).all(|i| ou[i] == cu[i])
        }
        (None, None) => true,
        // Exactly one UID present → not a match.
        _ => false,
    }
}

/// Decide whether `candidate` belongs in the same dataset as `original`, and if
/// so which series index it lands in. Returns `None` when the file should not be
/// grouped. Mirrors the admission test in DicomReader.addFileToList.
fn grouped_series(original: &DicomGroupKey, candidate: &DicomGroupKey) -> Option<i32> {
    // The series UID, when present in both files, supersedes the SOP prefix heuristic.
    if candidate.date.is_none() || candidate.time.is_none() || candidate.instance.is_none() {
        return None;
    }
    if candidate.series != original.series {
        return None;
    }
    if matches!((&original.study_uid,&candidate.study_uid),(Some(a),Some(b)) if a!=b) {
        return None;
    }
    let same_series = match (&original.series_uid, &candidate.series_uid) {
        (Some(a), Some(b)) => a == b,
        _ => instance_uid_prefix_matches(&original.instance_uid, &candidate.instance_uid),
    };
    if !same_series {
        return None;
    }
    if candidate.specimen != original.specimen {
        return None;
    }

    let stamp = timestamp_microseconds(candidate.time.as_deref());
    let timestamp = timestamp_microseconds(original.time.as_deref());
    let time_difference = (stamp - timestamp).abs();
    let same_wsi_study_time = original.is_wsi
        && original.study_time.is_some()
        && candidate.study_time.is_some()
        && original.study_time == candidate.study_time;

    if candidate.date == original.date && (time_difference < 150_000_000 || same_wsi_study_time) {
        Some(candidate.series)
    } else {
        None
    }
}

/// Order files by SliceLocation, then instance number, without placeholders.
/// The selected layout anchors series zero. Each other layout has its own series.
fn build_dicom_file_list(
    abs: PathBuf,
    original: &DicomGroupKey,
    file_planes: &mut HashMap<PathBuf, FilePlanes>,
) -> Vec<Vec<PathBuf>> {
    // Admission requires an acquisition date equal to the selected file's.
    if original.date.is_none() {
        return vec![vec![abs]];
    }
    // Concatenation parts share an instance number and follow frame offsets.
    let mut groups = BTreeMap::<(bool, DicomLayout), Vec<(f64, i64, u32, PathBuf)>>::new();
    // (edf, ImageType) of the first file seen with each layout.
    let mut group_types = HashMap::<DicomLayout, (bool, String)>::new();
    group_types.insert(
        original.layout.clone(),
        (original.edf, original.image_type.clone()),
    );
    groups
        .entry((false, original.layout.clone()))
        .or_default()
        .push((
            original.z_offset,
            original.instance.unwrap_or(1),
            original.concatenation_offset,
            abs.clone(),
        ));
    let reader = DicomReader::new();
    if let Some(entries) = abs.parent().and_then(|dir| std::fs::read_dir(dir).ok()) {
        for entry in entries.flatten() {
            let file = entry.path();
            if !file.is_file() {
                continue;
            }
            let file_abs = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
            if file_planes.contains_key(&file_abs) {
                continue;
            }
            // Must look like DICOM.
            let header = match read_dicom_probe_header(&file) {
                Some(h) => h,
                None => continue,
            };
            if !reader.is_this_type_by_bytes(&header) {
                continue;
            }
            let attrs = match parse_dicom(&file) {
                Ok(a) => a,
                Err(_) => continue,
            };
            let candidate = group_key_from_attrs(&attrs);
            if grouped_series(original, &candidate).is_none() {
                continue;
            }
            file_planes.insert(file_abs.clone(), attrs.into());
            group_types
                .entry(candidate.layout.clone())
                .or_insert_with(|| (candidate.edf, candidate.image_type.clone()));
            groups
                .entry((candidate.layout != original.layout, candidate.layout))
                .or_default()
                .push((
                    candidate.z_offset,
                    candidate.instance.unwrap_or(1),
                    candidate.concatenation_offset,
                    file_abs,
                ));
        }
    }
    // Java keeps every grouped file under one series key (tilePositions is
    // already set when makeFileList runs, so addFileToList never bumps
    // fileSeries), so initFile sorts them all by DicomFileInfo.compareTo:
    // layouts in compareTo order (the selected file need not come first),
    // then zOffset, after instance order, within a layout.
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|((_, a), _), ((_, b), _)| {
        let (a_edf, a_type) = &group_types[a];
        let (b_edf, b_type) = &group_types[b];
        dicom_file_info_compare((*a_edf, a_type, a), (*b_edf, b_type, b))
    });
    groups
        .into_iter()
        .map(|(_, mut files)| {
            files.sort_unstable_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| (a.1, a.2, &a.3).cmp(&(b.1, b.2, &b.3)))
            });
            files.into_iter().map(|(_, _, _, path)| path).collect()
        })
        .collect()
}

/// Read the first 132 bytes of a candidate file for the DICM magic probe.
fn read_dicom_probe_header(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 132];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// DicomReader.initFile on a DICOMDIR: the ReferencedFileID (0004,1500) of
/// each IMAGE record (handleReferencedFile), keyed by the SeriesNumber of the
/// preceding SERIES record. Items and sequences are walked in file order, as
/// Java visits the record sequence's children. Unlike Java, untyped references
/// are used when the directory has no IMAGE records.
fn dicomdir_referenced_files(path: &Path) -> Result<BTreeMap<i32, Vec<PathBuf>>> {
    let f = File::open(path).map_err(BioFormatsError::Io)?;
    let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();
    let mut r = BufReader::new(f);
    let mut preamble = [0u8; 132];
    let n = r.read(&mut preamble).map_err(BioFormatsError::Io)?;
    let first = if n >= 132 && &preamble[128..132] == b"DICM" {
        132
    } else {
        0
    };
    r.seek(SeekFrom::Start(first))
        .map_err(BioFormatsError::Io)?;
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let mut current_type = String::new();
    let mut series = 0i32;
    let mut files = BTreeMap::<i32, Vec<PathBuf>>::new();
    let mut untyped = Vec::new();
    loop {
        let Ok((group, element)) = read_tag(&mut r, true) else {
            break;
        };
        if group == 0xFFFE {
            // Item and delimiter headers: continue inside the item.
            if read_u32_le(&mut r).is_err() {
                break;
            }
            continue;
        }
        let Ok((vr, length)) = read_element_length_after_tag(&mut r, true, true) else {
            break;
        };
        if length == 0xFFFF_FFFF || &vr == b"SQ" {
            // Walk the sequence's items in place.
            continue;
        }
        let start = r.stream_position().map_err(BioFormatsError::Io)?;
        if length > file_len.saturating_sub(start) {
            break;
        }
        if !matches!(
            (group, element),
            (0x0004, 0x1430) | (0x0020, 0x0011) | (0x0004, 0x1500)
        ) {
            r.seek_relative(length as i64)
                .map_err(BioFormatsError::Io)?;
            continue;
        }
        let mut value = vec![0u8; length as usize];
        r.read_exact(&mut value).map_err(BioFormatsError::Io)?;
        let value = ascii_trim(&value);
        match element {
            // DIRECTORY_RECORD_TYPE
            0x1430 => current_type = value.trim().to_string(),
            // SERIES_NUMBER
            0x0011 => series = value.trim().parse::<f64>().map(|v| v as i32).unwrap_or(0),
            // REFERENCED_FILE_ID
            _ => {
                let mut out = parent.to_path_buf();
                for part in value.split(['\\', '/']).filter(|s| !s.is_empty()) {
                    out.push(part.trim());
                }
                if current_type == "IMAGE" {
                    files.entry(series).or_default().push(out);
                } else if current_type.is_empty() {
                    untyped.push(out);
                }
                current_type.clear();
            }
        }
    }
    if files.is_empty() && !untyped.is_empty() {
        files.insert(0, untyped);
    }
    Ok(files)
}

fn is_slide_matrix(a: &DicomAttrs) -> bool {
    a.total_pixel_matrix_columns > 0
        && a.total_pixel_matrix_rows > 0
        && (a.total_pixel_matrix_columns != u32::from(a.columns)
            || a.total_pixel_matrix_rows != u32::from(a.rows)
            || a.focal_planes > 1
            || a.optical_paths > 1
            || a.slide.depth > 1
            || a.slide.channels > 1)
}

fn logical_plane_count(a: &DicomAttrs) -> u32 {
    if is_slide_matrix(a) {
        a.slide.depth.max(1) * a.slide.channels.max(1)
    } else {
        a.number_of_frames
    }
}

fn build_metadata(a: &DicomAttrs) -> Result<ImageMetadata> {
    if a.rows == 0 || a.columns == 0 {
        return Err(BioFormatsError::Format(
            "DICOM: missing image dimensions".into(),
        ));
    }
    // SamplesPerPixel (0028,0002) is absent in old ACR-NEMA / implicit-VR files
    // (e.g. monochrome MR); the DICOM default is 1 (matches Java DicomReader).
    let samples_per_pixel = a.samples_per_pixel.max(1);
    if a.bits_allocated == 0 {
        return Err(BioFormatsError::Format(
            "DICOM: missing BitsAllocated".into(),
        ));
    }
    let photometric = a.photometric_interpretation.trim();
    let is_palette_color = photometric == "PALETTE COLOR";
    let has_palette_lut =
        a.palette.red.is_some() && a.palette.green.is_some() && a.palette.blue.is_some();
    let bits_allocated = java_effective_bits_allocated(a.bits_allocated);
    let pixel_type = if is_palette_color {
        match bits_allocated {
            0..=8 => PixelType::Uint8,
            9..=16 => PixelType::Uint16,
            _ => {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "DICOM: unsupported palette BitsAllocated {}",
                    a.bits_allocated
                )));
            }
        }
    } else {
        match (bits_allocated, a.pixel_representation) {
            (1, _) => PixelType::Uint8,
            // FormatTools.pixelTypeFromBytes(1, signed, false): INT8 when signed,
            // UINT8 otherwise (DicomReader.java:909).
            (2..=8, 0) => PixelType::Uint8,
            (2..=8, 1) => PixelType::Int8,
            (9..=16, 0) => PixelType::Uint16,
            (9..=16, 1) => PixelType::Int16,
            (32, 0) => PixelType::Uint32,
            (32, 1) => PixelType::Int32,
            _ => {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "DICOM: unsupported BitsAllocated {} / PixelRepresentation {}",
                    bits_allocated, a.pixel_representation
                )));
            }
        }
    };
    let bits_per_pixel = bits_allocated.clamp(1, 32) as u8;

    let is_rgb = !is_palette_color && samples_per_pixel > 1;
    let tiled_wsi = is_slide_matrix(a);
    let image_count = logical_plane_count(a);
    let size_c = if is_palette_color {
        1
    } else {
        samples_per_pixel as u32
    };

    let mut meta = ImageMetadata {
        size_x: if tiled_wsi {
            a.total_pixel_matrix_columns
        } else {
            a.columns as u32
        },
        size_y: if tiled_wsi {
            a.total_pixel_matrix_rows
        } else {
            a.rows as u32
        },
        size_z: image_count / a.slide.channels.max(1),
        size_c: size_c.max(a.slide.channels),
        size_t: 1,
        pixel_type,
        bits_per_pixel: bits_per_pixel.into(),
        image_count,
        dimension_order: DimensionOrder::XYCZT,
        is_rgb,
        // Java DicomReader leaves CoreMetadata.interleaved at the default
        // false unless PlanarConfiguration is present and equals 0.
        is_interleaved: a.planar_configuration_present && a.planar_configuration == 0,
        is_indexed: is_palette_color,
        is_little_endian: a.little_endian,
        resolution_count: 1,
        thumbnail: false,
        false_color: true,
        series_metadata: a
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), MetadataValue::String(v.clone())))
            .collect(),
        lookup_table: if has_palette_lut {
            palette_lookup_table(&a.palette)
        } else {
            None
        },
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    };

    meta.false_color = false;
    if !a.transfer_syntax.is_empty() {
        meta.series_metadata.insert(
            "TransferSyntaxUID".into(),
            MetadataValue::String(a.transfer_syntax.clone()),
        );
    }
    if !a.photometric_interpretation.is_empty() {
        meta.series_metadata.insert(
            "PhotometricInterpretation".into(),
            MetadataValue::String(a.photometric_interpretation.clone()),
        );
    }
    if samples_per_pixel > 1 {
        meta.series_metadata.insert(
            "PlanarConfiguration".into(),
            MetadataValue::String(a.planar_configuration.to_string()),
        );
    }
    if tiled_wsi {
        meta.series_metadata.insert(
            "dicom.tile_width".into(),
            MetadataValue::Int(i64::from(a.columns)),
        );
        meta.series_metadata.insert(
            "dicom.tile_height".into(),
            MetadataValue::Int(i64::from(a.rows)),
        );
    }

    Ok(meta)
}

fn looks_like_dicom_header(header: &[u8]) -> bool {
    if header.len() >= 132 && &header[128..132] == b"DICM" {
        return true;
    }
    looks_like_preambleless_dicom(header)
}

fn looks_like_preambleless_dicom(header: &[u8]) -> bool {
    if header.len() < 8 {
        return false;
    }

    let group = u16::from_le_bytes([header[0], header[1]]);
    let element = u16::from_le_bytes([header[2], header[3]]);
    if !is_common_dicom_group(group) || element == 0xffff {
        return false;
    }

    let vr = [header[4], header[5]];
    if is_valid_vr(&vr) {
        if vr_has_long_length(&vr) {
            return header.len() >= 12 && header[6] == 0 && header[7] == 0;
        }
        return true;
    }

    // Implicit VR Little Endian raw datasets commonly start at group 0008 or
    // later with a 32-bit value length instead of a VR code.
    group != 0x0002 && header[4..8] != [0xff, 0xff, 0xff, 0xff]
}

fn is_common_dicom_group(group: u16) -> bool {
    matches!(
        group,
        0x0002 | 0x0008 | 0x0010 | 0x0018 | 0x0020 | 0x0028 | 0x0032 | 0x0040 | 0x0054 | 0x7fe0
    )
}

fn source_pixel_bytes_for_dims(
    width: u32,
    height: u32,
    samples: u16,
    bits_allocated: u16,
) -> Result<usize> {
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(samples as usize))
        .ok_or_else(|| BioFormatsError::Format("DICOM: image dimensions overflow".into()))?;
    let bits_allocated = java_effective_bits_allocated(bits_allocated);
    let bits = pixels
        .checked_mul(bits_allocated.max(1) as usize)
        .ok_or_else(|| BioFormatsError::Format("DICOM: pixel byte count overflow".into()))?;
    Ok(bits.div_ceil(8))
}

fn java_effective_bits_allocated(bits_allocated: u16) -> u16 {
    // DicomReader.java divides 24-bit and 48-bit RGB-style values by 3 before
    // deriving bytes per pixel and CoreMetadata.bitsPerPixel.
    match bits_allocated {
        24 | 48 => bits_allocated / 3,
        _ => bits_allocated,
    }
}

fn binary_frame_bits(width: u32, height: u32, samples: u16) -> Result<u64> {
    (u64::from(width) * u64::from(height))
        .checked_mul(u64::from(samples))
        .ok_or_else(|| BioFormatsError::Format("DICOM binary frame size overflow".into()))
}

/// Return a frame starting in bit zero, excluding bits belonging to its neighbors.
fn read_binary_frame(file: &mut File, base: u64, index: u32, bits: u64) -> Result<Vec<u8>> {
    let overflow = || BioFormatsError::Format("DICOM binary frame offset overflow".into());
    let first = bits.checked_mul(u64::from(index)).ok_or_else(overflow)?;
    let skip = first % 8;
    let offset = base.checked_add(first / 8).ok_or_else(overflow)?;
    let size = bits.checked_add(skip).ok_or_else(overflow)?.div_ceil(8);
    if offset.checked_add(size).ok_or_else(overflow)? > file.metadata()?.len() {
        return Err(BioFormatsError::InvalidData(
            "Truncated DICOM binary frame".into(),
        ));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; usize::try_from(size).map_err(|_| overflow())?];
    file.read_exact(&mut bytes)?;
    if skip != 0 {
        for i in 0..bytes.len() {
            let next = bytes.get(i + 1).copied().unwrap_or(0);
            bytes[i] = (bytes[i] >> skip) | (next << (8 - skip));
        }
        bytes.truncate(bits.div_ceil(8) as usize);
    }
    if let Some(last) = bytes.last_mut() {
        *last &= u8::MAX >> ((8 - bits % 8) % 8);
    }
    Ok(bytes)
}

fn validate_pixel_data_length(
    width: u32,
    height: u32,
    pixel_data_length: u64,
    image_count: u32,
    samples: u16,
    bits_allocated: u16,
) -> Result<()> {
    let plane_bytes = source_pixel_bytes_for_dims(width, height, samples, bits_allocated)?;
    // PS3.5 §8.1.1 concatenates native one-bit frames without padding
    // individual frames. Only the entire Pixel Data value has even length.
    let expected = if bits_allocated == 1 {
        let bits = binary_frame_bits(width, height, samples)?;
        bits.checked_mul(u64::from(image_count))
            .map(|n| n.div_ceil(8))
    } else {
        (plane_bytes as u64).checked_mul(u64::from(image_count))
    }
    .ok_or_else(|| BioFormatsError::Format("DICOM: pixel byte count overflow".into()))?;
    // Java reads frames from the start of Pixel Data and ignores any
    // trailing bytes, which some writers append as padding.
    if pixel_data_length < expected {
        return Err(BioFormatsError::Format(format!(
            "DICOM: pixel data is shorter than expected ({pixel_data_length} < {expected})"
        )));
    }
    Ok(())
}

fn palette_lookup_table(palette: &PaletteLut) -> Option<LookupTable> {
    Some(LookupTable {
        red: palette.red.as_ref()?.data.clone(),
        green: palette.green.as_ref()?.data.clone(),
        blue: palette.blue.as_ref()?.data.clone(),
    })
}

fn unpack_bit_samples(src: &[u8], samples: usize, bits: u16) -> Vec<u16> {
    let bits = bits as usize;
    let mut out = Vec::with_capacity(samples);
    let mut bit_offset = 0usize;
    for _ in 0..samples {
        let mut value = 0u16;
        for bit in 0..bits {
            let byte = src.get(bit_offset / 8).copied().unwrap_or(0);
            value |= u16::from((byte >> (bit_offset % 8)) & 1) << bit;
            bit_offset += 1;
        }
        out.push(value);
    }
    out
}

fn normalize_native_pixels(
    mut src: Vec<u8>,
    meta: &ImageMetadata,
    samples: u16,
    bits_allocated: u16,
    bits_stored: u16,
    high_bit: u16,
    pixel_representation: u16,
    palette: &PaletteLut,
) -> Vec<u8> {
    let bits_allocated = java_effective_bits_allocated(bits_allocated);
    let sample_count = meta.size_x as usize * meta.size_y as usize * samples as usize;
    let stored_bits = if bits_stored == 0 {
        bits_allocated.max(1)
    } else {
        bits_stored.min(bits_allocated.max(1))
    };
    if matches!(bits_allocated, 8 | 16 | 32) {
        let width = (bits_allocated / 8) as usize;
        src.truncate(sample_count * width);
        // Keep the source allocation and the declared byte order. Most frames
        // store full-width samples and can be returned without any conversion.
        if stored_bits < bits_allocated {
            // HighBit locates the stored bits within the allocated word.
            // Legacy files may store 12 bits in bits 4..15 instead of 0..11.
            let high_bit = if high_bit + 1 >= stored_bits && high_bit < bits_allocated {
                high_bit
            } else {
                stored_bits - 1
            };
            let shift = 32 - stored_bits;
            let align = 31 - high_bit;
            for word in src.chunks_exact_mut(width) {
                let mut bytes = [0; 4];
                let range = if meta.is_little_endian {
                    0..width
                } else {
                    4 - width..4
                };
                bytes[range.clone()].copy_from_slice(word);
                let raw = if meta.is_little_endian {
                    u32::from_le_bytes(bytes)
                } else {
                    u32::from_be_bytes(bytes)
                };
                let value = if pixel_representation == 1 {
                    (((raw << align) as i32) >> shift) as u32
                } else {
                    (raw << align) >> shift
                };
                bytes = if meta.is_little_endian {
                    value.to_le_bytes()
                } else {
                    value.to_be_bytes()
                };
                word.copy_from_slice(&bytes[range]);
            }
        }
        return src;
    }
    if bits_allocated == 1 {
        return (0..sample_count)
            .map(|i| (src[i / 8] >> (i % 8)) & 1)
            .collect();
    }
    // Preserve legacy byte interpretation for nonstandard widths such
    // as BitsAllocated=12. Standard 12-in-16 data uses the word path above.
    if palette.red.is_none() && palette.green.is_none() && palette.blue.is_none() {
        src.resize(sample_count * meta.pixel_type.bytes_per_sample(), 0);
        return src;
    }
    let values = unpack_bit_samples(&src, sample_count, bits_allocated.max(1));
    if meta.pixel_type.bytes_per_sample() == 1 {
        values.into_iter().map(|v| v as u8).collect()
    } else {
        let mut out = Vec::with_capacity(values.len() * 2);
        for value in values {
            if meta.is_little_endian {
                out.extend_from_slice(&value.to_le_bytes());
            } else {
                out.extend_from_slice(&value.to_be_bytes());
            }
        }
        out
    }
}

/// Maximum sample value for a pixel type, matching FormatTools.defaultMinMax()[1].
fn default_max_value(meta: &ImageMetadata) -> i64 {
    match meta.pixel_type {
        PixelType::Int8 => i8::MAX as i64,
        PixelType::Uint8 | PixelType::Bit => u8::MAX as i64,
        PixelType::Int16 => i16::MAX as i64,
        PixelType::Uint16 => u16::MAX as i64,
        PixelType::Int32 => i32::MAX as i64,
        PixelType::Uint32 => u32::MAX as i64,
        // Floating types: Bio-Formats uses the corresponding int range.
        PixelType::Float32 => i32::MAX as i64,
        PixelType::Float64 => i64::MAX,
    }
}

/// Invert MONOCHROME1 pixels (white→0 stored, so subtract from the observed/
/// windowed maximum), following DicomReader.openBytes.
fn invert_monochrome1(
    buf: &mut [u8],
    meta: &ImageMetadata,
    max_pixel_range: i32,
    center_pixel_value: i32,
) {
    match meta.pixel_type.bytes_per_sample() {
        1 => {
            // Java: buf[i] = (byte) (255 - buf[i]).
            for b in buf {
                *b = if meta.bits_per_pixel == 1 {
                    *b ^ 1
                } else {
                    255u8.wrapping_sub(*b)
                };
            }
        }
        2 => {
            // Java:
            //   maxPixelValue = maxPixelRange + (centerPixelValue / 2);
            //   if (maxPixelRange == -1 || centerPixelValue < (maxPixelRange/2))
            //     maxPixelValue = defaultMinMax(pixelType)[1];
            let mut max_pixel_value = max_pixel_range as i64 + (center_pixel_value as i64) / 2;
            if max_pixel_range == -1 || (center_pixel_value as i64) < (max_pixel_range as i64) / 2 {
                max_pixel_value = default_max_value(meta);
            }
            for px in buf.as_chunks_mut::<2>().0 {
                let value = if meta.is_little_endian {
                    u16::from_le_bytes([px[0], px[1]]) as i64
                } else {
                    u16::from_be_bytes([px[0], px[1]]) as i64
                };
                let inverted = (max_pixel_value - value) as u16;
                let bytes = if meta.is_little_endian {
                    inverted.to_le_bytes()
                } else {
                    inverted.to_be_bytes()
                };
                px.copy_from_slice(&bytes);
            }
        }
        _ => {}
    }
}

fn planar_to_interleaved(buf: &[u8], meta: &ImageMetadata) -> Vec<u8> {
    let samples = meta.size_c as usize;
    let sample_bytes = meta.pixel_type.bytes_per_sample();
    let pixels_per_plane = meta.size_x as usize * meta.size_y as usize;
    let channel_stride = pixels_per_plane * sample_bytes;
    let mut out = vec![0u8; buf.len()];

    for pixel in 0..pixels_per_plane {
        for channel in 0..samples {
            let src = channel * channel_stride + pixel * sample_bytes;
            let dst = (pixel * samples + channel) * sample_bytes;
            out[dst..dst + sample_bytes].copy_from_slice(&buf[src..src + sample_bytes]);
        }
    }
    out
}

fn interleaved_to_planar(buf: &[u8], meta: &ImageMetadata) -> Vec<u8> {
    let samples = meta.size_c as usize;
    let sample_bytes = meta.pixel_type.bytes_per_sample();
    let pixels_per_plane = meta.size_x as usize * meta.size_y as usize;
    let channel_stride = pixels_per_plane * sample_bytes;
    let mut out = vec![0u8; buf.len()];

    for pixel in 0..pixels_per_plane {
        for channel in 0..samples {
            let src = (pixel * samples + channel) * sample_bytes;
            let dst = channel * channel_stride + pixel * sample_bytes;
            out[dst..dst + sample_bytes].copy_from_slice(&buf[src..src + sample_bytes]);
        }
    }
    out
}

fn crop_planar_full_plane(
    format_name: &str,
    full: &[u8],
    meta: &ImageMetadata,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> Result<Vec<u8>> {
    crate::common::region::validate_region(format_name, meta.size_x, meta.size_y, x, y, w, h)?;

    let bps = meta.pixel_type.bytes_per_sample();
    let channels = meta.size_c as usize;
    let row_bytes = (meta.size_x as usize)
        .checked_mul(bps)
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} row size overflows")))?;
    let plane_bytes = row_bytes
        .checked_mul(meta.size_y as usize)
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} plane size overflows")))?;
    let expected_len = plane_bytes
        .checked_mul(channels)
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} buffer size overflows")))?;
    if full.len() < expected_len {
        return Err(BioFormatsError::InvalidData(format!(
            "{format_name} plane buffer is too short: got {}, expected at least {expected_len}",
            full.len()
        )));
    }

    let out_row = (w as usize).checked_mul(bps).ok_or_else(|| {
        BioFormatsError::Format(format!("{format_name} output row size overflows"))
    })?;
    let mut out = vec![0u8; channels * h as usize * out_row];
    let start_x = (x as usize).checked_mul(bps).ok_or_else(|| {
        BioFormatsError::Format(format!("{format_name} region x offset overflows"))
    })?;
    let out_plane_bytes = h as usize * out_row;

    for channel in 0..channels {
        let channel_src = channel * plane_bytes;
        let channel_dst = channel * out_plane_bytes;
        for row in 0..h as usize {
            let src = channel_src + (y as usize + row) * row_bytes + start_x;
            let dst = channel_dst + row * out_row;
            out[dst..dst + out_row].copy_from_slice(&full[src..src + out_row]);
        }
    }
    Ok(out)
}

/// Match complete transfer syntax UIDs. JPEG-LS, video and JPEG 2000
/// share the JPEG UID prefix but require distinct decoders.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EncapsulatedSyntax {
    Jpeg2000,
    Jpeg,
    Rle,
    Deflate,
    Unknown,
}

fn classify_transfer_syntax(uid: &str) -> EncapsulatedSyntax {
    let uid = uid.trim_end_matches('\0').trim();
    match uid.strip_prefix("1.2.840.10008.1.2.") {
        Some("4.90" | "4.91") => EncapsulatedSyntax::Jpeg2000,
        Some("4.50" | "4.51" | "4.57" | "4.70") => EncapsulatedSyntax::Jpeg,
        Some("5") => EncapsulatedSyntax::Rle,
        Some("1.99") => EncapsulatedSyntax::Deflate,
        _ => EncapsulatedSyntax::Unknown,
    }
}

/// Decodes DICOM RLE (PS3.5 Annex G) into a native interleaved pixel buffer.
///
/// Mirrors `DicomReader.readTile` for the RLE branch. The fragment begins with a
/// 64-byte header of 16 little-endian uint32s: `[0]` = segment count, `[1..]` =
/// byte offsets (from the fragment start) of each segment. Each segment is
/// PackBits-encoded. Segments are ordered by sample, then by byte plane from
/// most-significant to least-significant. We decode each segment, then
/// reassemble samples in little-endian order (matching Java's
/// `byteIndex = bpp - j - 1` for little-endian output) and interleave channels
/// (RGBRGB...) to match the layout the native pixel pipeline expects.
fn decode_dicom_rle(
    data: &[u8],
    width: usize,
    height: usize,
    ec: usize,
    bpp: usize,
) -> Result<Vec<u8>> {
    if data.len() < 64 {
        return Err(BioFormatsError::Format(
            "DICOM RLE: fragment shorter than 64-byte header".into(),
        ));
    }
    let plane = width
        .checked_mul(height)
        .ok_or_else(|| BioFormatsError::Format("DICOM RLE: dimensions overflow".into()))?;

    let num_segments = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if num_segments == 0 || num_segments > 15 {
        return Err(BioFormatsError::Format(format!(
            "DICOM RLE: invalid segment count {num_segments}"
        )));
    }
    let expected_segments = ec
        .checked_mul(bpp)
        .ok_or_else(|| BioFormatsError::InvalidData("DICOM RLE: segment count overflow".into()))?;
    if num_segments < expected_segments {
        return Err(BioFormatsError::InvalidData(format!(
            "DICOM RLE: {num_segments} segments, expected at least {expected_segments}"
        )));
    }

    // Read segment offsets and derive per-segment lengths.
    let mut offsets = Vec::with_capacity(num_segments + 1);
    for s in 0..num_segments {
        let o = 4 + s * 4;
        let off = u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as usize;
        offsets.push(off);
    }
    offsets.push(data.len());

    // Decode each segment via PackBits.
    let mut segments: Vec<Vec<u8>> = Vec::with_capacity(num_segments);
    for s in 0..num_segments {
        let start = offsets[s];
        let end = offsets[s + 1];
        if start > data.len() {
            return Err(BioFormatsError::Format(
                "DICOM RLE: segment offset past end of fragment".into(),
            ));
        }
        if end < start || end > data.len() {
            return Err(BioFormatsError::InvalidData(
                "DICOM RLE: invalid segment offset table".into(),
            ));
        }
        // Like Java's PackbitsCodec with maxBytes, stop once the plane is
        // complete. PS3.5 G.3 pads odd-length segments with a zero byte.
        let input = &data[start..end];
        let mut seg = Vec::with_capacity(plane);
        let mut i = 0;
        while seg.len() < plane && i < input.len() {
            let header = input[i] as i8;
            i += 1;
            if header >= 0 {
                let count = (header as usize + 1).min(input.len() - i);
                seg.extend_from_slice(&input[i..i + count]);
                i += count;
            } else if header != -128 && i < input.len() {
                seg.resize(seg.len() + (1 - header as isize) as usize, input[i]);
                i += 1;
            }
        }
        seg.truncate(plane);
        if seg.len() != plane {
            return Err(BioFormatsError::InvalidData(format!(
                "DICOM RLE: segment {s} decoded to {} bytes, expected {plane}",
                seg.len()
            )));
        }
        segments.push(seg);
    }

    // Reassemble into interleaved native output. For sample (channel) c and
    // byte index j of a pixel, the source segment is c*bpp + (bpp-1-j) so that
    // the most-significant byte plane (segment 0 of the sample) lands in the
    // high byte (little-endian native output: low byte first).
    let mut out = vec![0u8; plane * ec * bpp];
    for c in 0..ec {
        for j in 0..bpp {
            // Most-significant plane first in segment order.
            let seg_index = c * bpp + (bpp - 1 - j);
            let seg = &segments[seg_index];
            for p in 0..plane {
                out[(p * ec + c) * bpp + j] = seg[p];
            }
        }
    }
    Ok(out)
}

/// Normalises an encapsulated JPEG fragment into a self-contained JPEG stream,
/// mirroring the marker fix-ups in `DicomReader.readTile`:
///   * if byte 2 is not 0xFF, insert a 0xFF there (some encoders drop it);
///   * locate the last EOI (0xFF 0xD9) marker; if absent, append one; if it
///     appears before the end of the buffer, truncate just after it.
fn trim_dicom_jpeg(mut b: Vec<u8>) -> Vec<u8> {
    if b.len() < 8 {
        return b;
    }
    if b[2] != 0xff {
        let mut tmp = Vec::with_capacity(b.len() + 1);
        tmp.push(b[0]);
        tmp.push(b[1]);
        tmp.push(0xff);
        tmp.extend_from_slice(&b[2..]);
        b = tmp;
    }

    // Find the last 0xFF 0xD9 (EOI) marker.
    let mut pt: isize = b.len() as isize - 2;
    while pt >= 0 && !(b[pt as usize] == 0xff && b[pt as usize + 1] == 0xd9) {
        pt -= 1;
    }
    if pt < 0 {
        b.push(0xff);
        b.push(0xd9);
    } else if (pt as usize) < b.len() - 2 {
        b.truncate(pt as usize + 2);
    }
    b
}

fn expected_output_bytes(meta: &ImageMetadata) -> Result<usize> {
    (meta.size_x as usize)
        .checked_mul(meta.size_y as usize)
        .and_then(|v| v.checked_mul(meta.size_c as usize))
        .and_then(|v| v.checked_mul(meta.pixel_type.bytes_per_sample()))
        .ok_or_else(|| BioFormatsError::Format("DICOM: pixel byte count overflow".into()))
}

// ── Reader ────────────────────────────────────────────────────────────────────

pub struct DicomReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixel_data_offset: u64,
    pixel_data_length: u64,
    encapsulated_frames: Vec<EncapsulatedFrame>,
    is_little_endian: bool,
    encapsulated: bool,
    transfer_syntax: String,
    photometric_interpretation: String,
    planar_configuration: u16,
    source_samples_per_pixel: u16,
    source_tile_width: u32,
    source_tile_height: u32,
    source_frame_count: u32,
    slide: SlideIndex,
    bits_allocated: u16,
    bits_stored: u16,
    high_bit: u16,
    pixel_representation: u16,
    max_pixel_range: i32,
    center_pixel_value: i32,
    palette: PaletteLut,
    /// (0008,0008) Image Type (DicomReader.imageType).
    image_type: Option<String>,
    /// (0008,0023)/(0008,0033) Content Date/Time (DicomReader.date/time).
    content_date: Option<String>,
    content_time: Option<String>,
    /// (0028,0030) Pixel Spacing column/row, in mm (DicomReader.pixelSizeX/Y).
    pixel_size_x: Option<f64>,
    pixel_size_y: Option<f64>,
    /// (0018,0088) Spacing Between Slices, in mm (DicomReader.pixelSizeZ).
    pixel_size_z: Option<f64>,
    /// (0048,0107) Optical Path Description channel names (DicomReader.channelNames).
    channel_names: Vec<String>,
    /// Per-series ordered file lists, in series order. When grouping finds only
    /// the selected file (or grouping is disabled) this holds a single entry.
    series_files: Vec<Vec<PathBuf>>,
    file_planes: HashMap<PathBuf, FilePlanes>,
    // Exclusive end plane of each file in the active series.
    plane_ends: Vec<u32>,
    // Slide concatenation parts as (first frame, frame count, file). Frames
    // are addressed globally, like Java's DicomTile.file per tile.
    parts: Vec<(u32, u32, PathBuf)>,
    // PS3.5 A.3: Explicit VR Big Endian swaps 8-bit OW samples within each
    // 16-bit word. Java returns the stored byte order.
    ow_swapped: bool,
    // The most recently used companion retains its parsed frame index.
    companion: std::sync::Mutex<Option<Box<DicomReader>>>,
    /// Currently selected series index into `series_files`.
    current_series: usize,
}

impl DicomReader {
    pub fn new() -> Self {
        DicomReader {
            path: None,
            meta: None,
            pixel_data_offset: 0,
            pixel_data_length: 0,
            encapsulated_frames: Vec::new(),
            is_little_endian: true,
            encapsulated: false,
            transfer_syntax: String::new(),
            photometric_interpretation: String::new(),
            planar_configuration: 0,
            source_samples_per_pixel: 1,
            source_tile_width: 0,
            source_tile_height: 0,
            source_frame_count: 1,
            slide: Default::default(),
            bits_allocated: 8,
            bits_stored: 8,
            high_bit: 7,
            pixel_representation: 0,
            max_pixel_range: 0,
            center_pixel_value: 0,
            palette: PaletteLut::default(),
            image_type: None,
            content_date: None,
            content_time: None,
            pixel_size_x: None,
            pixel_size_y: None,
            pixel_size_z: None,
            channel_names: Vec::new(),
            series_files: Vec::new(),
            file_planes: HashMap::new(),
            plane_ends: Vec::new(),
            parts: Vec::new(),
            ow_swapped: false,
            companion: Default::default(),
            current_series: 0,
        }
    }
}

impl DicomReader {
    /// Load the representative (first) file of `series_index` and populate the
    /// per-series reader state. Mirrors how Java re-derives core metadata per
    /// series from `fileList.get(keys[i]).get(0)`.
    fn load_series(&mut self, series_index: usize, parsed: Option<DicomAttrs>) -> Result<()> {
        let files = self
            .series_files
            .get(series_index)
            .ok_or(BioFormatsError::SeriesOutOfRange(series_index))?;
        let rep = files
            .first()
            .ok_or(BioFormatsError::SeriesOutOfRange(series_index))?
            .clone();

        let attrs = match parsed {
            Some(attrs) => attrs,
            None => parse_dicom(&rep)?,
        };
        let mut meta = build_metadata(&attrs)?;

        if !attrs.encapsulated {
            validate_pixel_data_length(
                attrs.columns as u32,
                attrs.rows as u32,
                attrs.pixel_data_length,
                attrs.number_of_frames,
                attrs.samples_per_pixel,
                attrs.bits_allocated,
            )?;
        }

        let mut ends = Vec::new();
        let mut parts = Vec::new();
        let mut frame_count = attrs.number_of_frames;
        let concatenated = is_slide_matrix(&attrs)
            && attrs.concatenation_uid.is_some()
            && files.iter().all(|file| {
                self.file_planes
                    .get(file)
                    .and_then(|info| info.concatenation.as_ref())
                    .map(|c| &c.0)
                    == attrs.concatenation_uid.as_ref()
            });
        let mut slide = attrs.slide;
        if concatenated {
            // Java offsets each part's tiles by its frame offset and merges
            // them into one image instead of adding Z sections.
            for file in files {
                let Some((_, first, count)) = self
                    .file_planes
                    .get(file)
                    .and_then(|info| info.concatenation.clone())
                else {
                    return Err(BioFormatsError::Format(
                        "DICOM missing concatenation frame offset".into(),
                    ));
                };
                parts.push((first, count, file.clone()));
            }
            parts.sort_unstable();
            frame_count = 0;
            for &(first, count, _) in &parts {
                if first < frame_count {
                    return Err(BioFormatsError::InvalidData(
                        "DICOM concatenation parts overlap".into(),
                    ));
                }
                frame_count = first.checked_add(count).ok_or_else(|| {
                    BioFormatsError::Format("DICOM concatenation frame count overflows".into())
                })?;
            }
            if !slide.rows.is_empty() {
                // Positioned frames are numbered within each part.
                if slide.depth > 1 || slide.channels > 1 {
                    return Err(BioFormatsError::UnsupportedFormat(
                        "DICOM sparse concatenation with several focal planes or optical paths"
                            .into(),
                    ));
                }
                let mut rows = BTreeMap::<(u32, u32), Vec<(u32, u32)>>::new();
                for (first, _, file) in &parts {
                    let part_rows = if *file == rep {
                        std::mem::take(&mut slide.rows)
                    } else {
                        let part = parse_dicom(file)?;
                        if part.slide.depth > 1 || part.slide.channels > 1 {
                            return Err(BioFormatsError::UnsupportedFormat(
                                "DICOM sparse concatenation with several focal planes or optical paths"
                                    .into(),
                            ));
                        }
                        part.slide.rows
                    };
                    for (key, row) in part_rows {
                        rows.entry(key)
                            .or_default()
                            .extend(row.into_iter().map(|(x, frame)| (x, frame + first)));
                    }
                }
                for row in rows.values_mut() {
                    row.sort_unstable();
                    if row.windows(2).any(|p| p[0].0 == p[1].0) {
                        return Err(BioFormatsError::UnsupportedFormat(
                            "DICOM concatenation repeats a tile position".into(),
                        ));
                    }
                }
                slide.rows = rows;
            }
        } else if files.len() > 1 {
            let mut end = 0u32;
            for file in files {
                let info = self.file_planes.get(file).ok_or_else(|| {
                    BioFormatsError::Format("DICOM missing companion plane count".into())
                })?;
                end = end.checked_add(info.count).ok_or_else(|| {
                    BioFormatsError::Format("DICOM series plane count overflows".into())
                })?;
                ends.push(end);
            }
            meta.size_z = end / slide.channels.max(1);
            meta.image_count = end;
        }
        self.plane_ends = ends;
        self.parts = parts;
        self.ow_swapped = !attrs.little_endian && attrs.bits_allocated == 8 && attrs.pixel_data_ow;
        self.companion = Default::default();
        self.meta = Some(meta);
        self.pixel_data_offset = attrs.pixel_data_offset;
        self.pixel_data_length = attrs.pixel_data_length;
        self.encapsulated_frames = attrs.encapsulated_frames;
        self.is_little_endian = attrs.little_endian;
        self.encapsulated = attrs.encapsulated;
        self.transfer_syntax = attrs.transfer_syntax;
        self.photometric_interpretation = attrs.photometric_interpretation;
        self.planar_configuration = attrs.planar_configuration;
        self.source_samples_per_pixel = attrs.samples_per_pixel;
        self.source_tile_width = attrs.columns as u32;
        self.source_tile_height = attrs.rows as u32;
        self.source_frame_count = frame_count;
        self.bits_allocated = attrs.bits_allocated;
        self.bits_stored = attrs.bits_stored;
        self.high_bit = attrs.high_bit;
        self.pixel_representation = attrs.pixel_representation;
        self.max_pixel_range = attrs.max_pixel_range;
        self.center_pixel_value = attrs.center_pixel_value;
        self.palette = attrs.palette;
        self.image_type = attrs.image_type;
        self.content_date = attrs.content_date;
        self.content_time = attrs.content_time;
        self.pixel_size_x = attrs.pixel_size_x;
        self.pixel_size_y = attrs.pixel_size_y;
        self.pixel_size_z = attrs.pixel_size_z;
        self.channel_names = attrs.channel_names;
        self.slide = slide;
        self.path = Some(rep);
        self.current_series = series_index;
        Ok(())
    }

    /// Reuse the same per-file pipeline for pixels, grid queries and compressed data.
    /// Companion readers bypass directory scanning to avoid grouping recursively.
    fn with_companion<T>(
        &self,
        plane: u32,
        op: impl FnOnce(&mut DicomReader, u32) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some(files) = self
            .series_files
            .get(self.current_series)
            .filter(|files| files.len() > 1 && self.parts.is_empty())
        else {
            return Ok(None);
        };
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane));
        }
        let index = self.plane_ends.partition_point(|&end| end <= plane);
        let path = &files[index];
        let first = if index == 0 {
            0
        } else {
            self.plane_ends[index - 1]
        };
        self.with_file(path, |reader| op(reader, plane - first))
            .map(Some)
    }

    /// Run `op` on the cached single-file reader for `path`.
    fn with_file<T>(
        &self,
        path: &PathBuf,
        op: impl FnOnce(&mut DicomReader) -> Result<T>,
    ) -> Result<T> {
        let mut slot = self
            .companion
            .lock()
            .map_err(|_| BioFormatsError::Format("DICOM companion cache poisoned".into()))?;
        if slot.as_ref().and_then(|sub| sub.path.as_ref()) != Some(path) {
            let mut reader = DicomReader::new();
            reader.series_files = vec![vec![path.clone()]];
            reader.load_series(0, None)?;
            *slot = Some(Box::new(reader));
        }
        let reader = slot.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        op(reader)
    }

    fn is_tiled_wsi(&self) -> bool {
        let Some(meta) = self.meta.as_ref() else {
            return false;
        };
        self.source_tile_width > 0
            && self.source_tile_height > 0
            && (self.source_tile_width != meta.size_x
                || self.source_tile_height != meta.size_y
                || self.slide.depth > 1
                || self.slide.channels > 1)
    }

    /// Dense TILED_FULL data uses tiles, then focal planes, then optical
    /// paths. Logical planes exposed as XYCZT vary C before Z.
    fn dense_plane_base(&self, plane: u32, across: u64, down: u64) -> u64 {
        let c = self.slide.channels.max(1);
        u64::from((plane % c) * self.slide.depth.max(1) + plane / c) * across * down
    }

    fn intersecting_tiles(
        &self,
        meta: &ImageMetadata,
        plane: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> impl Iterator<Item = (u32, u32, u32)> {
        let (tw, th) = (self.source_tile_width, self.source_tile_height);
        let mut positioned = Vec::new();
        for (&(_, ty), row) in self
            .slide
            .rows
            .range((plane, y.saturating_sub(th - 1))..(plane, y + h))
        {
            let from = row.partition_point(|&(tx, _)| tx < x.saturating_sub(tw - 1));
            for &(tx, frame) in row[from..].iter().take_while(|&&(tx, _)| tx < x + w) {
                positioned.push((frame, tx, ty));
            }
        }
        positioned.sort_unstable();
        let across = u64::from(meta.size_x.div_ceil(tw));
        let base = self.dense_plane_base(plane, across, meta.size_y.div_ceil(th).into());
        let end = u64::from(self.source_frame_count);
        let rows_end = if self.slide.rows.is_empty() {
            (y + h).div_ceil(th)
        } else {
            0
        };
        let regular = (y / th..rows_end).flat_map(move |row| {
            let start = base + u64::from(row) * across;
            let first = start + u64::from(x / tw);
            let stop = (start + u64::from((x + w).div_ceil(tw))).min(end);
            (first..stop).map(move |frame| (frame as u32, (frame - start) as u32 * tw, row * th))
        });
        positioned.into_iter().chain(regular)
    }

    /// Native byte-aligned data can be cropped directly, including planar RGB.
    /// Packed data passes through here only for full-frame reads.
    fn read_native_region(
        &self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        crate::common::region::validate_region("DICOM", meta.size_x, meta.size_y, x, y, w, h)?;
        let samples = self.source_samples_per_pixel;
        let source = if self.bits_allocated == 1 {
            read_binary_frame(
                &mut File::open(path)?,
                self.pixel_data_offset,
                plane_index,
                binary_frame_bits(w, h, samples)?,
            )?
        } else {
            let size = source_pixel_bytes_for_dims(
                meta.size_x,
                meta.size_y,
                samples,
                self.bits_allocated,
            )?;
            let overflow = || BioFormatsError::Format("DICOM frame offset overflow".into());
            let offset = u64::from(plane_index)
                .checked_mul(size as u64)
                .and_then(|n| self.pixel_data_offset.checked_add(n))
                .ok_or_else(overflow)?;
            let mut file = File::open(path)?;
            let mut source =
                vec![0; source_pixel_bytes_for_dims(w, h, samples, self.bits_allocated)?];
            if w == meta.size_x && h == meta.size_y && self.ow_swapped {
                let skew = ((offset - self.pixel_data_offset) % 2) as usize;
                let mut words = vec![0; (source.len() + skew).next_multiple_of(2)];
                file.seek(SeekFrom::Start(offset - skew as u64))?;
                file.read_exact(&mut words)?;
                for pair in words.as_chunks_mut::<2>().0 {
                    pair.swap(0, 1);
                }
                let len = source.len();
                source.copy_from_slice(&words[skew..skew + len]);
            } else if w == meta.size_x && h == meta.size_y {
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(&mut source)?;
            } else {
                let planes = if self.planar_configuration == 1 {
                    samples as usize
                } else {
                    1
                };
                let pixel_bytes = meta.pixel_type.bytes_per_sample() * samples as usize / planes;
                let stride = meta.size_x as usize * pixel_bytes;
                let row_bytes = w as usize * pixel_bytes;
                for (channel, dst) in source.chunks_exact_mut(row_bytes * h as usize).enumerate() {
                    let first =
                        channel * (size / planes) + y as usize * stride + x as usize * pixel_bytes;
                    crate::common::io::read_raw_rows(
                        &mut file,
                        offset.checked_add(first as u64).ok_or_else(overflow)?,
                        stride as u64,
                        row_bytes,
                        dst,
                    )?;
                }
            }
            source
        };
        let region = ImageMetadata {
            size_x: w,
            size_y: h,
            size_c: meta.size_c,
            pixel_type: meta.pixel_type,
            bits_per_pixel: meta.bits_per_pixel,
            is_little_endian: meta.is_little_endian,
            ..Default::default()
        };
        let mut buf = normalize_native_pixels(
            source,
            &region,
            self.source_samples_per_pixel,
            self.bits_allocated,
            self.bits_stored,
            self.high_bit,
            self.pixel_representation,
            &self.palette,
        );

        if self.planar_configuration == 1 && meta.size_c > 1 && meta.is_interleaved {
            buf = planar_to_interleaved(&buf, &region);
        }
        if self.photometric_interpretation.trim() == "MONOCHROME1" {
            invert_monochrome1(
                &mut buf,
                &region,
                self.max_pixel_range,
                self.center_pixel_value,
            );
        }

        Ok(buf)
    }

    fn read_encapsulated_frame_as_pixels(
        &self,
        file: &mut File,
        frame_index: u32,
        frame_meta: &ImageMetadata,
    ) -> Result<Vec<u8>> {
        let syntax = classify_transfer_syntax(&self.transfer_syntax);
        if matches!(
            syntax,
            EncapsulatedSyntax::Deflate | EncapsulatedSyntax::Unknown
        ) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "DICOM: encapsulated transfer syntax {} is not supported",
                self.transfer_syntax
            )));
        }
        let frame = self
            .encapsulated_frames
            .get(frame_index as usize)
            .ok_or_else(|| BioFormatsError::Format("DICOM: missing pixel fragments".into()))?;
        let mut encoded = Vec::new();
        read_fragment_values(file, &frame.fragments, |length| {
            encoded.resize(length, 0);
            Ok(&mut encoded)
        })?;
        let expected = expected_output_bytes(frame_meta)?;

        match syntax {
            EncapsulatedSyntax::Jpeg2000 => {
                // Check the codestream header against the frame before
                // decoding, so a corrupt SIZ cannot drive a huge decode.
                let format = openjp2::Format::detect(&encoded).unwrap_or(openjp2::Format::J2k);
                if let Ok(info) = openjp2::Decoder::new().format(format).inspect(&encoded) {
                    if info.width != frame_meta.size_x || info.height != frame_meta.size_y {
                        return Err(BioFormatsError::Codec(format!(
                            "DICOM JPEG 2000 codestream is {}x{}, expected {}x{}",
                            info.width, info.height, frame_meta.size_x, frame_meta.size_y
                        )));
                    }
                }
                let mut decoded = crate::common::codec::decompress_jpeg2000(&encoded)?;
                if decoded.len() != expected {
                    return Err(BioFormatsError::Codec(format!(
                        "DICOM JPEG 2000 decoded {} bytes, expected {expected}",
                        decoded.len()
                    )));
                }
                // Codestreams may carry signed samples as unsigned stored
                // bits. Sign-extend them like native data. Decoded values
                // occupy the low bits, so HighBit is not consulted.
                if self.pixel_representation == 1 {
                    decoded = normalize_native_pixels(
                        decoded,
                        frame_meta,
                        self.source_samples_per_pixel,
                        self.bits_allocated,
                        self.bits_stored,
                        self.bits_stored.saturating_sub(1),
                        self.pixel_representation,
                        &self.palette,
                    );
                }
                // Java passes isInterleaved() to the codec options, so the
                // decoded samples follow the declared planar configuration.
                if frame_meta.is_rgb && !frame_meta.is_interleaved {
                    decoded = interleaved_to_planar(&decoded, frame_meta);
                }
                if self.photometric_interpretation.trim() == "MONOCHROME1" {
                    invert_monochrome1(
                        &mut decoded,
                        frame_meta,
                        self.max_pixel_range,
                        self.center_pixel_value,
                    );
                }
                Ok(decoded)
            }
            EncapsulatedSyntax::Jpeg => {
                let trimmed = trim_dicom_jpeg(encoded);
                let mut decoded = crate::common::codec::decompress_jpeg(&trimmed)?;
                if decoded.len() != expected {
                    return Err(BioFormatsError::Codec(format!(
                        "DICOM JPEG decoded {} bytes, expected {expected}",
                        decoded.len()
                    )));
                }
                // Codestreams may carry signed samples as unsigned stored
                // bits. Sign-extend them like native data. Decoded values
                // occupy the low bits, so HighBit is not consulted.
                if self.pixel_representation == 1 {
                    decoded = normalize_native_pixels(
                        decoded,
                        frame_meta,
                        self.source_samples_per_pixel,
                        self.bits_allocated,
                        self.bits_stored,
                        self.bits_stored.saturating_sub(1),
                        self.pixel_representation,
                        &self.palette,
                    );
                }
                // Java passes isInterleaved() to the codec options, so the
                // decoded samples follow the declared planar configuration.
                if frame_meta.is_rgb && !frame_meta.is_interleaved {
                    decoded = interleaved_to_planar(&decoded, frame_meta);
                }
                if self.photometric_interpretation.trim() == "MONOCHROME1" {
                    invert_monochrome1(
                        &mut decoded,
                        frame_meta,
                        self.max_pixel_range,
                        self.center_pixel_value,
                    );
                }
                Ok(decoded)
            }
            EncapsulatedSyntax::Rle => {
                let ec = self.source_samples_per_pixel.max(1) as usize;
                let bpp = (self.bits_allocated.max(8) as usize).div_ceil(8);
                let native = decode_dicom_rle(
                    &encoded,
                    frame_meta.size_x as usize,
                    frame_meta.size_y as usize,
                    ec,
                    bpp,
                )?;
                let mut buf = normalize_native_pixels(
                    native,
                    frame_meta,
                    self.source_samples_per_pixel,
                    self.bits_allocated,
                    self.bits_stored,
                    self.high_bit,
                    self.pixel_representation,
                    &self.palette,
                );
                if frame_meta.is_rgb && !frame_meta.is_interleaved {
                    buf = interleaved_to_planar(&buf, frame_meta);
                }
                if self.photometric_interpretation.trim() == "MONOCHROME1" {
                    invert_monochrome1(
                        &mut buf,
                        frame_meta,
                        self.max_pixel_range,
                        self.center_pixel_value,
                    );
                }
                Ok(buf)
            }
            EncapsulatedSyntax::Deflate | EncapsulatedSyntax::Unknown => unreachable!(),
        }
    }

    fn read_native_frame_as_tile(
        &self,
        file: &mut File,
        mut frame_index: u32,
        tile_meta: &ImageMetadata,
    ) -> Result<Vec<u8>> {
        if !self.parts.is_empty() {
            let index = self.parts.partition_point(|p| p.0 + p.1 <= frame_index);
            let Some((first, _, path)) = self.parts.get(index).filter(|p| p.0 <= frame_index)
            else {
                // No concatenation part holds this frame.
                return Ok(vec![0; expected_output_bytes(tile_meta)?]);
            };
            if Some(path) != self.path.as_ref() {
                return self.with_file(path, |reader| {
                    let path = reader.path.clone().ok_or(BioFormatsError::NotInitialized)?;
                    reader.read_native_frame_as_tile(
                        &mut File::open(path)?,
                        frame_index - first,
                        tile_meta,
                    )
                });
            }
            frame_index -= first;
        }
        if self.encapsulated {
            return self.read_encapsulated_frame_as_pixels(file, frame_index, tile_meta);
        }
        let source = if self.bits_allocated == 1 {
            read_binary_frame(
                file,
                self.pixel_data_offset,
                frame_index,
                binary_frame_bits(
                    self.source_tile_width,
                    self.source_tile_height,
                    self.source_samples_per_pixel,
                )?,
            )?
        } else {
            let source_plane_bytes = source_pixel_bytes_for_dims(
                self.source_tile_width,
                self.source_tile_height,
                self.source_samples_per_pixel,
                self.bits_allocated,
            )?;
            let plane_offset =
                self.pixel_data_offset + frame_index as u64 * source_plane_bytes as u64;
            let mut source = vec![0u8; source_plane_bytes];
            if self.ow_swapped {
                let skew = ((plane_offset - self.pixel_data_offset) % 2) as usize;
                let mut words = vec![0; (source_plane_bytes + skew).next_multiple_of(2)];
                file.seek(SeekFrom::Start(plane_offset - skew as u64))?;
                file.read_exact(&mut words)?;
                for pair in words.as_chunks_mut::<2>().0 {
                    pair.swap(0, 1);
                }
                source.copy_from_slice(&words[skew..skew + source_plane_bytes]);
            } else {
                file.seek(SeekFrom::Start(plane_offset))
                    .map_err(BioFormatsError::Io)?;
                file.read_exact(&mut source).map_err(BioFormatsError::Io)?;
            }
            source
        };
        let mut tile = normalize_native_pixels(
            source,
            tile_meta,
            self.source_samples_per_pixel,
            self.bits_allocated,
            self.bits_stored,
            self.high_bit,
            self.pixel_representation,
            &self.palette,
        );
        if self.planar_configuration == 1 && tile_meta.size_c > 1 && tile_meta.is_interleaved {
            tile = planar_to_interleaved(&tile, tile_meta);
        }
        if self.photometric_interpretation.trim() == "MONOCHROME1" {
            invert_monochrome1(
                &mut tile,
                tile_meta,
                self.max_pixel_range,
                self.center_pixel_value,
            );
        }
        Ok(tile)
    }

    fn stitch_tiled_wsi(&self, plane: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::common::region::validate_region("DICOM", meta.size_x, meta.size_y, x, y, w, h)?;
        let mut file = File::open(path)?;
        let tile_meta = ImageMetadata {
            size_x: self.source_tile_width,
            size_y: self.source_tile_height,
            size_c: u32::from(self.source_samples_per_pixel),
            is_rgb: meta.is_rgb,
            is_interleaved: meta.is_interleaved,
            is_little_endian: meta.is_little_endian,
            pixel_type: meta.pixel_type,
            bits_per_pixel: meta.bits_per_pixel,
            ..Default::default()
        };
        let planes = if meta.is_rgb && !meta.is_interleaved {
            tile_meta.size_c as usize
        } else {
            1
        };
        let stride = meta.pixel_type.bytes_per_sample() * (tile_meta.size_c as usize / planes);
        let size = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(stride * planes))
            .ok_or_else(|| BioFormatsError::Format("DICOM region size overflow".into()))?;
        let mut out = vec![0u8; size];
        let tile_size = expected_output_bytes(&tile_meta)?;
        let src_stride = self.source_tile_width as usize * stride;
        let dst_stride = w as usize * stride;
        for (frame, tx, ty) in self.intersecting_tiles(meta, plane, x, y, w, h) {
            let left = tx.max(x);
            let top = ty.max(y);
            let right = tx.saturating_add(self.source_tile_width).min(x + w);
            let bottom = ty.saturating_add(self.source_tile_height).min(y + h);
            if left >= right || top >= bottom {
                continue;
            }
            let tile = self.read_native_frame_as_tile(&mut file, frame, &tile_meta)?;
            if tile.len() < tile_size {
                return Err(BioFormatsError::Format("Truncated DICOM tile".into()));
            }
            let row_bytes = (right - left) as usize * stride;
            for plane in 0..planes {
                let src_start = plane * (tile_size / planes) + (left - tx) as usize * stride;
                let dst_start = plane * (size / planes) + (left - x) as usize * stride;
                for row in top..bottom {
                    let src = src_start + (row - ty) as usize * src_stride;
                    let dst = dst_start + (row - y) as usize * dst_stride;
                    out[dst..dst + row_bytes].copy_from_slice(&tile[src..src + row_bytes]);
                }
            }
        }
        Ok(out)
    }

    fn compressed_codec(&self) -> Option<LossyCodec> {
        match classify_transfer_syntax(&self.transfer_syntax) {
            EncapsulatedSyntax::Jpeg => {
                let photometric = self.photometric_interpretation.trim();
                let color_space = if photometric.starts_with("MONOCHROME") {
                    JpegColorSpace::Gray
                } else if photometric.starts_with("YBR") {
                    JpegColorSpace::YCbCr
                } else if photometric == "RGB" {
                    JpegColorSpace::Rgb
                } else {
                    JpegColorSpace::Unknown
                };
                Some(LossyCodec::Jpeg {
                    color_space,
                    subsampling: Some(JpegSubsampling::Other {
                        horizontal: 0,
                        vertical: 0,
                    }),
                })
            }
            EncapsulatedSyntax::Jpeg2000 => Some(LossyCodec::Jpeg2000 {
                container: Jpeg2000Container::Unknown,
            }),
            EncapsulatedSyntax::Rle | EncapsulatedSyntax::Deflate | EncapsulatedSyntax::Unknown => {
                None
            }
        }
    }

    fn read_tile_payload<'a>(
        &self,
        plane: u32,
        col: u32,
        row: u32,
        destination: impl FnOnce(usize) -> Result<&'a mut [u8]>,
    ) -> Result<Option<usize>> {
        let grid = self.tile_grid(plane)?;
        grid.bounding_box(col, row)?;
        let Some(mut index) = self.compressed_frame_index(plane, col.into(), row.into())? else {
            return Ok(None);
        };
        if !self.parts.is_empty() {
            let part = self.parts.partition_point(|p| p.0 + p.1 <= index);
            let Some((first, _, path)) = self.parts.get(part).filter(|p| p.0 <= index) else {
                return Ok(None);
            };
            if Some(path) != self.path.as_ref() {
                return self.with_file(path, |reader| {
                    reader.read_frame_payload(index - first, &grid, destination)
                });
            }
            index -= first;
        }
        self.read_frame_payload(index, &grid, destination)
    }

    /// Read the stored bytes of one local frame of this file.
    fn read_frame_payload<'a>(
        &self,
        index: u32,
        grid: &crate::TileGrid,
        destination: impl FnOnce(usize) -> Result<&'a mut [u8]>,
    ) -> Result<Option<usize>> {
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if !self.encapsulated && self.bits_allocated == 1 {
            let frame = read_binary_frame(
                &mut File::open(path)?,
                self.pixel_data_offset,
                index,
                binary_frame_bits(
                    grid.first.width,
                    grid.first.height,
                    self.source_samples_per_pixel,
                )?,
            )?;
            let n = frame.len();
            destination(n)?[..n].copy_from_slice(&frame);
            return Ok(Some(n));
        }
        let native;
        let fragments = if self.encapsulated {
            let Some(frame) = self.encapsulated_frames.get(index as usize) else {
                return Ok(None);
            };
            frame.fragments.as_slice()
        } else {
            let len = source_pixel_bytes_for_dims(
                grid.first.width,
                grid.first.height,
                self.source_samples_per_pixel,
                self.bits_allocated,
            )?;
            let offset = (index as u64)
                .checked_mul(len as u64)
                .and_then(|n| self.pixel_data_offset.checked_add(n))
                .ok_or_else(|| BioFormatsError::Format("DICOM frame offset overflow".into()))?;
            native = [PixelFragment {
                offset,
                length: len as u64,
            }];
            &native
        };
        let size = read_fragment_values(&mut File::open(path)?, fragments, destination)?;
        Ok((size != 0).then_some(size))
    }

    fn compressed_frame_index(&self, plane_index: u32, col: u64, row: u64) -> Result<Option<u32>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if self.is_tiled_wsi() {
            let tiles_across = meta.size_x.div_ceil(self.source_tile_width.max(1)) as u64;
            let tiles_down = meta.size_y.div_ceil(self.source_tile_height.max(1)) as u64;
            if plane_index >= meta.image_count || col >= tiles_across || row >= tiles_down {
                return Err(BioFormatsError::PlaneOutOfRange(plane_index));
            }
            let target_x = col as u32 * self.source_tile_width;
            let target_y = row as u32 * self.source_tile_height;
            if !self.slide.rows.is_empty() {
                let Some(tiles) = self.slide.rows.get(&(plane_index, target_y)) else {
                    return Ok(None);
                };
                let index = tiles.partition_point(|&(x, _)| x < target_x);
                return Ok(tiles
                    .get(index)
                    .filter(|&&(x, _)| x == target_x)
                    .map(|&(_, f)| f));
            }
            let frame = self.dense_plane_base(plane_index, tiles_across, tiles_down)
                + row * tiles_across
                + col;
            if frame >= self.source_frame_count as u64 {
                return Ok(None);
            }
            Ok(Some(frame as u32))
        } else {
            if col != 0 || row != 0 {
                return Err(BioFormatsError::UnsupportedFormat(
                    "DICOM compressed extraction exposes one frame-sized tile per plane".into(),
                ));
            }
            Ok(Some(plane_index))
        }
    }
}

impl Default for DicomReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for DicomReader {
    fn axis_orientations(&self) -> [Option<crate::common::orientation::Orientation>; 5] {
        use crate::common::orientation::{AnatomicalOrientation::*, Orientation, OrientationType};
        let Some(meta) = &self.meta else {
            return [None; 5];
        };
        let kind = match meta.series_metadata.get("AnatomicalOrientationType") {
            Some(MetadataValue::String(s)) => s.as_str(),
            _ => "BIPED",
        };
        let terms = match kind {
            "BIPED" => [RightToLeft, AnteriorToPosterior, InferiorToSuperior],
            "QUADRUPED" => [RightToLeft, VentralToDorsal, CaudalToCranial],
            _ => return [None; 5],
        };
        let mut base = terms.map(|t| Some(Orientation::new(OrientationType::Anatomical, t)));
        let mut result = [None; 5];
        if let Some(MetadataValue::String(value)) =
            meta.series_metadata.get("ImageOrientationPatient")
        {
            let matrix: Vec<f64> = value
                .split(['\\', '_'])
                .filter_map(|v| v.parse().ok())
                .collect();
            if matrix.len() != 6 {
                return result;
            }
            let use_axis = |row: usize, component: usize| {
                let magnitude = matrix[row * 3 + component].abs();
                magnitude > 1e-6 && (0..3).all(|i| matrix[row * 3 + i].abs() <= magnitude)
            };
            for i in 0..3 {
                if use_axis(0, i) {
                    result[0] = base[i].map(|v| if matrix[i] > 0.0 { v } else { v.flip() });
                    base[i] = None;
                }
            }
            for i in 0..3 {
                if use_axis(1, i) {
                    result[1] = base[i].map(|v| if matrix[3 + i] > 0.0 { v } else { v.flip() });
                    base[i] = None;
                    break;
                }
            }
            result[3] = base.into_iter().flatten().next();
        } else {
            result[0] = base[0];
            result[1] = base[1];
            result[3] = base[2];
        }
        result
    }

    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(
            ext.as_deref(),
            Some("dcm") | Some("dicom") | Some("dic") | Some("j2ki") | Some("j2kr")
        )
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        looks_like_dicom_header(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("DICOMDIR"))
        {
            // initFile/makeFileList: one series per DICOMDIR series number
            // (sorted), each listing its IMAGE files in directory order. Files
            // with another pixel layout get their own series, as in
            // build_dicom_file_list. Missing or unreadable files are skipped.
            let referenced = dicomdir_referenced_files(path)?;
            let single_series = referenced.len() == 1;
            // (edf, ImageType, layout, files) of each series in order.
            let mut groups: Vec<(bool, String, DicomLayout, Vec<(f64, PathBuf)>)> = Vec::new();
            for (_, files) in referenced {
                let mut layouts: Vec<(bool, String, DicomLayout, Vec<(f64, PathBuf)>)> = Vec::new();
                for file in files {
                    if file
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("DICOMDIR"))
                    {
                        continue;
                    }
                    let abs = std::fs::canonicalize(&file).unwrap_or(file);
                    if self.file_planes.contains_key(&abs) {
                        continue;
                    }
                    let Ok(attrs) = parse_dicom(&abs) else {
                        continue;
                    };
                    let key = group_key_from_attrs(&attrs);
                    // DicomReader: edf = ExtendedDepthOfField (0048,0012) is "yes".
                    let edf = attrs
                        .extra
                        .get("(0048,0012)")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("yes"));
                    let image_type = attrs.image_type.clone().unwrap_or_default();
                    self.file_planes.insert(abs.clone(), attrs.into());
                    match layouts
                        .iter_mut()
                        .find(|(_, _, layout, _)| *layout == key.layout)
                    {
                        Some((.., files)) => files.push((key.z_offset, abs)),
                        None => {
                            layouts.push((edf, image_type, key.layout, vec![(key.z_offset, abs)]))
                        }
                    }
                }
                groups.extend(layouts);
            }
            if groups.is_empty() {
                self.close()?;
                return Err(BioFormatsError::UnsupportedFormat(
                    "DICOMDIR: no referenced image file".into(),
                ));
            }
            if single_series {
                // A single DICOMDIR series is sorted by DicomFileInfo.compareTo:
                // EDF images last, ImageType tokens 2..n-2 in descending order
                // (VOLUME before THUMBNAIL, OVERVIEW, LABEL), larger images
                // first, then zOffset. Each image layout then becomes a series
                // (Java: a series or a flattened resolution) in that order.
                groups.sort_by(|a, b| {
                    dicom_file_info_compare((a.0, &a.1, &a.2), (b.0, &b.1, &b.2))
                });
                for (.., files) in &mut groups {
                    files.sort_by(|a, b| a.0.total_cmp(&b.0));
                }
            }
            self.series_files = groups
                .into_iter()
                .map(|(.., files)| files.into_iter().map(|(_, path)| path).collect())
                .collect();
            if let Err(err) = self.load_series(0, None) {
                self.close()?;
                return Err(err);
            }
            return Ok(());
        }
        // Parse the selected file first to derive its grouping key.
        let mut attrs = parse_dicom(path)?;
        let key = group_key_from_attrs(&attrs);

        // Scan the directory and group companion files into series (DicomReader
        // makeFileList / scanDirectory). When grouping yields nothing extra we
        // fall back to a single series containing just the selected file.
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.file_planes.insert(
            abs.clone(),
            FilePlanes {
                count: logical_plane_count(&attrs),
                concatenation: attrs
                    .concatenation_uid
                    .clone()
                    .map(|uid| (uid, attrs.concatenation_offset, attrs.number_of_frames)),
                positions: [
                    std::mem::take(&mut attrs.position_x),
                    std::mem::take(&mut attrs.position_y),
                    std::mem::take(&mut attrs.position_z),
                ],
            },
        );
        self.series_files = build_dicom_file_list(abs.clone(), &key, &mut self.file_planes);
        let first = self.series_files.first().and_then(|files| files.first()) == Some(&abs);
        let result = self.load_series(0, first.then_some(attrs));
        if let Err(err) = result {
            self.close()?;
            return Err(err);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.image_type = None;
        self.content_date = None;
        self.content_time = None;
        self.pixel_size_x = None;
        self.pixel_size_y = None;
        self.pixel_size_z = None;
        self.channel_names.clear();
        self.slide = SlideIndex::default();
        self.companion = Default::default();
        self.encapsulated_frames.clear();
        self.file_planes.clear();
        self.plane_ends.clear();
        self.parts.clear();
        self.series_files.clear();
        self.current_series = 0;
        Ok(())
    }

    fn series_count(&self) -> usize {
        self.series_files.len()
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.series_files.is_empty() || s >= self.series_files.len() {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        if s != self.current_series {
            self.load_series(s, None)?;
        }
        Ok(())
    }

    fn series(&self) -> usize {
        self.current_series
    }

    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane));
        }
        if let Some(grid) = self.with_companion(plane, |reader, local| reader.tile_grid(local))? {
            return Ok(grid);
        }

        let codec = if !self.encapsulated {
            crate::TileCodec::Passthrough
        } else {
            match classify_transfer_syntax(&self.transfer_syntax) {
                EncapsulatedSyntax::Jpeg => crate::TileCodec::Jpeg,
                EncapsulatedSyntax::Jpeg2000 => crate::TileCodec::Jpeg2000,
                EncapsulatedSyntax::Rle
                    if meta.pixel_type.bytes_per_sample() == 1 && !meta.is_rgb =>
                {
                    crate::TileCodec::DicomRle
                }
                _ => {
                    return Err(BioFormatsError::UnsupportedFormat(
                        "DICOM tile codec unavailable".into(),
                    ))
                }
            }
        };
        let (width, height) = if self.is_tiled_wsi() {
            (self.source_tile_width, self.source_tile_height)
        } else {
            (meta.size_x, meta.size_y)
        };
        if width == 0 || height == 0 {
            return Err(BioFormatsError::Format("Zero DICOM tile size".into()));
        }
        Ok(crate::TileGrid {
            last_size: None,
            columns: meta.size_x.div_ceil(width),
            rows: meta.size_y.div_ceil(height),
            first: crate::TileBounds {
                x: 0,
                y: 0,
                width,
                height,
            },
            codec,
        })
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        if let Some(bytes) = self.with_companion(plane, |reader, local| {
            reader.open_compressed_bytes(local, col, row)
        })? {
            return Ok(bytes);
        }
        let mut data = Vec::new();
        let size = self.read_tile_payload(plane, col, row, |length| {
            data.resize(length, 0);
            Ok(&mut data)
        })?;
        Ok(size.map(|_| data))
    }

    fn open_compressed_bytes_into(
        &mut self,
        plane: u32,
        col: u32,
        row: u32,
        buf: &mut [u8],
    ) -> Result<Option<usize>> {
        if let Some(bytes) = self.with_companion(plane, |reader, local| {
            reader.open_compressed_bytes_into(local, col, row, buf)
        })? {
            return Ok(bytes);
        }
        self.read_tile_payload(plane, col, row, |length| {
            buf.get_mut(..length).ok_or_else(|| {
                BioFormatsError::Format("Compressed tile buffer is too small".into())
            })
        })
    }

    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if level != 0 {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!("DICOM resolution level {level} is not available"),
            });
        }
        if let Some(mut support) = self.with_companion(plane_index, |reader, local| {
            reader.compressed_level_info(local, level)
        })? {
            if let CompressedExtractionSupport::Supported(info) = &mut support {
                info.plane_index = plane_index;
            }
            return Ok(support);
        }

        if !self.encapsulated {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "DICOM pixel data is not encapsulated".into(),
            });
        }
        let Some(codec) = self.compressed_codec() else {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!(
                    "DICOM transfer syntax {} is not exposed by the compressed extraction API",
                    self.transfer_syntax
                ),
            });
        };
        let (tile_width, tile_height, tiles_across, tiles_down) = if self.is_tiled_wsi() {
            (
                self.source_tile_width,
                self.source_tile_height,
                meta.size_x.div_ceil(self.source_tile_width.max(1)) as u64,
                meta.size_y.div_ceil(self.source_tile_height.max(1)) as u64,
            )
        } else {
            (meta.size_x, meta.size_y, 1, 1)
        };
        let mut constraints = Vec::new();
        if self
            .encapsulated_frames
            .iter()
            .any(|frame| frame.fragments.len() > 1)
        {
            constraints.push(CompressedExtractionConstraint::FragmentedSource);
        }
        if self.is_tiled_wsi()
            && (meta.size_x % tile_width.max(1) != 0 || meta.size_y % tile_height.max(1) != 0)
        {
            constraints.push(CompressedExtractionConstraint::EdgeTilesMayBePartial);
        }
        Ok(CompressedExtractionSupport::Supported(
            CompressedLevelInfo {
                plane_index,
                level,
                width: meta.size_x as u64,
                height: meta.size_y as u64,
                tile_width,
                tile_height,
                tiles_across,
                tiles_down,
                codec,
                modes: vec![CompressedTileMode::OriginalBytes],
                constraints,
            },
        ))
    }

    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if level != 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "DICOM compressed extraction exposes only level 0".into(),
            ));
        }
        if !mode_allowed(preferred_modes, CompressedTileMode::OriginalBytes) {
            return Err(BioFormatsError::UnsupportedFormat(
                "DICOM encapsulated frames are available only as original bytes".into(),
            ));
        }
        if let Some(mut tile) = self.with_companion(plane_index, |reader, local| {
            reader.read_compressed_tile(local, level, col, row, preferred_modes)
        })? {
            tile.plane_index = plane_index;
            return Ok(tile);
        }

        let Some(codec) = self.compressed_codec() else {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "DICOM transfer syntax {} is not exposed by the compressed extraction API",
                self.transfer_syntax
            )));
        };
        let no_frame = || {
            BioFormatsError::UnsupportedFormat(
                "DICOM: requested compressed tile has no source frame".into(),
            )
        };
        let mut frame_index = self
            .compressed_frame_index(plane_index, col, row)?
            .ok_or_else(no_frame)?;
        let mut source = None;
        if !self.parts.is_empty() {
            let part = self.parts.partition_point(|p| p.0 + p.1 <= frame_index);
            let (first, _, path) = self
                .parts
                .get(part)
                .filter(|p| p.0 <= frame_index)
                .ok_or_else(no_frame)?;
            frame_index -= first;
            if Some(path) != self.path.as_ref() {
                source = Some(self.with_file(path, |reader| {
                    Ok((
                        reader
                            .encapsulated_frames
                            .get(frame_index as usize)
                            .cloned(),
                        reader.path.clone(),
                    ))
                })?);
            }
        }
        let (frame, path) = match &source {
            Some((frame, path)) => (frame.as_ref(), path.as_ref()),
            None => (
                self.encapsulated_frames.get(frame_index as usize),
                self.path.as_ref(),
            ),
        };
        let frame = frame
            .ok_or_else(|| BioFormatsError::Format("DICOM: missing pixel fragments".into()))?;
        let path = path.ok_or(BioFormatsError::NotInitialized)?;
        let bytes = if frame.fragments.len() == 1 {
            let fragment = &frame.fragments[0];
            CompressedBytes::FileRange {
                path: path.clone(),
                offset: fragment.offset,
                length: fragment.length,
            }
        } else {
            CompressedBytes::FileRanges {
                ranges: frame
                    .fragments
                    .iter()
                    .map(|fragment| CompressedFileRange {
                        path: path.clone(),
                        offset: fragment.offset,
                        length: fragment.length,
                    })
                    .collect(),
            }
        };
        let (origin_x, origin_y, width, height, nominal_tile_width, nominal_tile_height) =
            if self.is_tiled_wsi() {
                let origin_x = col * self.source_tile_width as u64;
                let origin_y = row * self.source_tile_height as u64;
                (
                    origin_x,
                    origin_y,
                    self.source_tile_width
                        .min(meta.size_x.saturating_sub(origin_x as u32)),
                    self.source_tile_height
                        .min(meta.size_y.saturating_sub(origin_y as u32)),
                    self.source_tile_width,
                    self.source_tile_height,
                )
            } else {
                (0, 0, meta.size_x, meta.size_y, meta.size_x, meta.size_y)
            };
        Ok(CompressedTile {
            plane_index,
            level,
            col,
            row,
            origin_x,
            origin_y,
            width,
            height,
            nominal_tile_width,
            nominal_tile_height,
            codec,
            mode: CompressedTileMode::OriginalBytes,
            bytes,
        })
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        {
            let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
            if plane_index >= meta.image_count {
                return Err(BioFormatsError::PlaneOutOfRange(plane_index));
            }
        }

        if let Some(data) =
            self.with_companion(plane_index, |reader, local| reader.open_bytes(local))?
        {
            return Ok(data);
        }

        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        if self.is_tiled_wsi() {
            return self.stitch_tiled_wsi(plane_index, 0, 0, meta.size_x, meta.size_y);
        }

        if self.encapsulated {
            return self.read_encapsulated_frame_as_pixels(
                &mut File::open(path)?,
                plane_index,
                meta,
            );
        }

        self.read_native_region(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if let Some(data) = self.with_companion(plane_index, |reader, local| {
            reader.open_bytes_region(local, x, y, w, h)
        })? {
            return Ok(data);
        }
        if self.is_tiled_wsi() {
            if plane_index >= self.metadata().image_count {
                return Err(BioFormatsError::PlaneOutOfRange(plane_index));
            }
            return self.stitch_tiled_wsi(plane_index, x, y, w, h);
        }
        if !self.encapsulated
            && !self.ow_swapped
            && matches!(
                java_effective_bits_allocated(self.bits_allocated),
                8 | 16 | 32
            )
        {
            return self.read_native_region(plane_index, x, y, w, h);
        }
        let full = self.open_bytes(plane_index)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if meta.is_rgb && !meta.is_interleaved {
            return crop_planar_full_plane("DICOM", &full, meta, x, y, w, h);
        }
        crop_full_plane("DICOM", &full, meta, meta.size_c as usize, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeChannel, OmeMetadata, OmePlane};
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let img = &mut ome.images[0];
        // DICOM tag (0028,0030) PixelSpacing → pixelSizeX/Y; (0018,0088)
        // SpacingBetweenSlices → pixelSizeZ. Java stores these via
        // FormatTools.getPhysicalSize*(value, UNITS.MILLIMETER), i.e. the OME
        // Length keeps the raw millimetre value (DicomReader.getPixelSize*).
        if self.pixel_size_x.is_some() {
            img.physical_size_x = self.pixel_size_x;
            img.physical_size_x_unit = Some("mm".into());
        }
        if self.pixel_size_y.is_some() {
            img.physical_size_y = self.pixel_size_y;
            img.physical_size_y_unit = Some("mm".into());
        }
        if self.pixel_size_z.is_some() {
            img.physical_size_z = self.pixel_size_z;
            img.physical_size_z_unit = Some("mm".into());
        }
        // Acquisition date: DicomReader.getTimestamp() on Content Date
        // (0008,0023) and Content Time (0008,0033).
        let mut stamp = None;
        if let (Some(date), Some(time)) = (&self.content_date, &self.content_time) {
            stamp = crate::common::date_tools::format_date(
                &format!("{date} {time}"),
                "yyyy.MM.dd HH:mm:ss",
                Some("."),
            );
            // Java only accepts the retired ACR-NEMA "yyyy.MM.dd HH:mm:ss" form,
            // so standard DICOM DA/TM values ("20240115", "131415[.ffffff]")
            // give null (a bug); corrected by also accepting the standard form,
            // truncated to whole seconds.
            if stamp.is_none() {
                let time = time.split('.').next().unwrap_or(time);
                stamp = crate::common::date_tools::format_date(
                    &format!("{date} {time}"),
                    "yyyyMMdd HHmmss",
                    None,
                );
            }
        }
        if let Some(stamp) = stamp.filter(|stamp| !stamp.is_empty()) {
            img.acquisition_date = Some(stamp);
        }
        // Image name + description: Java uses the (0008,0008) ImageType value
        // split on '\', taking token index 2 (or the last token if fewer than
        // three) for the name and the full string for the description. When
        // ImageType is absent it leaves the default name (the file name).
        if let Some(s) = self.image_type.as_deref() {
            let tokens: Vec<&str> = s.split('\\').collect();
            let idx = if tokens.len() > 2 {
                2
            } else {
                tokens.len().saturating_sub(1)
            };
            if let Some(tok) = tokens.get(idx) {
                img.name = Some(tok.trim().to_string());
            }
            img.description = Some(s.to_string());
        } else if let Some(p) = self.path.as_ref() {
            img.name = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
        }
        // Channel names from Optical Path Description (0048,0107).
        for (c, name) in self.channel_names.iter().enumerate() {
            if c >= img.channels.len() {
                img.channels.push(OmeChannel {
                    samples_per_pixel: 1,
                    ..Default::default()
                });
            }
            img.channels[c].name = Some(name.clone());
        }
        // Per-plane positions from Image Position (Patient) (0020,0032), in mm.
        // Java sets store.setPlanePosition*(value, series, plane) for each plane
        // index p < positionX.size(). Mirror that with one OmePlane per plane.
        let plane_count = meta.image_count as usize;
        if plane_count > 0 {
            // Java DicomReader calls MetadataTools.populatePixels(..., true),
            // which creates one Plane entry per image plane even if no
            // per-plane position values are later populated.
            let size_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
            let size_z = meta.size_z.max(1);
            img.planes = (0..plane_count as u32)
                .map(|p| OmePlane {
                    the_c: p % size_c,
                    the_z: (p / size_c) % size_z,
                    the_t: p / (size_c * size_z),
                    ..Default::default()
                })
                .collect();
            // DicomReader.java:1118/1126/1134: new Length(.., UNITS.MILLIMETER)
            // Keep each file's positions sparse until the planes themselves
            // are requested. A missing position must not shift later files.
            let mut start = 0;
            if let Some(files) = self.series_files.get(self.current_series) {
                for file in files {
                    let Some(info) = self.file_planes.get(file) else {
                        break;
                    };
                    let end = (start + info.count as usize).min(plane_count);
                    let [xs, ys, zs] = &info.positions;
                    for (i, plane) in img.planes[start..end].iter_mut().enumerate() {
                        plane.position_x = xs.get(i).copied().flatten();
                        plane.position_y = ys.get(i).copied().flatten();
                        plane.position_z = zs.get(i).copied().flatten();
                        plane.position_x_unit = plane.position_x.map(|_| "mm".to_string());
                        plane.position_y_unit = plane.position_y.map(|_| "mm".to_string());
                        plane.position_z_unit = plane.position_z.map(|_| "mm".to_string());
                    }
                    start = end;
                }
            }
        }
        // DicomReader.initFile fills every series' Image from its own
        // DicomFileInfo (metadataInfo.get(seriesToCoreIndex(i))), not only the
        // series currently selected here: describe each other series from its
        // own representative file.
        if self.series_files.len() > 1 {
            let mut images = Vec::with_capacity(self.series_files.len());
            for (s, files) in self.series_files.iter().enumerate() {
                if s == self.current_series {
                    images.push(ome.images[0].clone());
                    continue;
                }
                let mut other = DicomReader::new();
                other.path = files.first().cloned();
                other.series_files = vec![files.clone()];
                other.file_planes = files
                    .iter()
                    .filter_map(|f| self.file_planes.get(f).map(|p| (f.clone(), p.clone())))
                    .collect();
                let image = other
                    .load_series(0, None)
                    .ok()
                    .and_then(|_| other.ome_metadata())
                    .and_then(|o| o.images.into_iter().next());
                let Some(image) = image else {
                    return Some(ome);
                };
                images.push(image);
            }
            ome.images = images;
        }
        Some(ome)
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// DICOM Writer — Secondary Capture
// ═══════════════════════════════════════════════════════════════════════════════

use std::io::{BufWriter, Write};

/// How a supplementary tag interacts with an existing dataset element.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResolutionStrategy {
    Append,
    Ignore,
    Replace,
}

/// Explicit VR little-endian value. SQ values contain encoded items.
#[derive(Clone)]
pub struct DicomTag {
    pub group: u16,
    pub element: u16,
    pub vr: [u8; 2],
    pub value: Vec<u8>,
    pub strategy: ResolutionStrategy,
}

fn vr_width(vr: &[u8; 2]) -> Result<usize> {
    Ok(match vr {
        b"SS" | b"US" | b"OW" => 2,
        b"AT" | b"SL" | b"UL" | b"OL" | b"FL" | b"OF" => 4,
        b"SV" | b"UV" | b"OV" | b"FD" | b"OD" => 8,
        b"AE" | b"AS" | b"CS" | b"DA" | b"DS" | b"DT" | b"IS" | b"LO" | b"LT" | b"OB" | b"PN"
        | b"SH" | b"SQ" | b"ST" | b"TM" | b"UC" | b"UI" | b"UN" | b"UR" | b"UT" => 1,
        _ => return Err(BioFormatsError::Format("Unknown DICOM VR".into())),
    })
}

/// SQ contains items, each of which is an explicit little-endian dataset.
/// Limit nesting and validate each child's bounds before creating the file.
fn validate_sequence_contents(
    data: &mut &[u8],
    sequence: bool,
    undefined: bool,
    depth: u8,
) -> Result<()> {
    let invalid = || BioFormatsError::Format("Malformed supplementary DICOM sequence".into());
    if depth > 64 {
        return Err(invalid());
    }
    while !data.is_empty() {
        let (group, element) = read_tag(data, true)?;
        if undefined && group == 0xfffe && element == if sequence { 0xe0dd } else { 0xe00d } {
            if read_u32_le(data)? != 0 {
                return Err(invalid());
            }
            return Ok(());
        }
        let (nested, length) = if sequence {
            if (group, element) != (0xfffe, 0xe000) {
                return Err(invalid());
            }
            (true, read_u32_le(data)? as u64)
        } else {
            if group == 0xfffe {
                return Err(invalid());
            }
            let (vr, len) = read_element_length_after_tag(data, true, true)?;
            let width = vr_width(&vr)?;
            if &vr != b"SQ" && !(len as usize).is_multiple_of(width) {
                return Err(invalid());
            }
            (&vr == b"SQ", len)
        };
        if nested && length == u32::MAX as u64 {
            validate_sequence_contents(data, !sequence, true, depth + 1)?;
        } else {
            if length % 2 != 0 {
                return Err(invalid());
            }
            let (mut value, remaining) =
                data.split_at_checked(length as usize).ok_or_else(invalid)?;
            if nested {
                validate_sequence_contents(&mut value, !sequence, false, depth + 1)?;
            }
            *data = remaining;
        }
    }
    if undefined {
        return Err(invalid());
    }
    Ok(())
}

impl DicomTag {
    pub fn new(group: u16, element: u16, vr: [u8; 2], value: impl Into<Vec<u8>>) -> Self {
        Self {
            group,
            element,
            vr,
            value: value.into(),
            strategy: if &vr == b"SQ" {
                ResolutionStrategy::Append
            } else {
                ResolutionStrategy::Replace
            },
        }
    }
    fn prepare(&mut self) -> Result<()> {
        let width = vr_width(&self.vr)?;
        if &self.vr == b"SQ" {
            validate_sequence_contents(&mut self.value.as_slice(), true, false, 0)?;
        }
        if !self.value.len().is_multiple_of(width) {
            return Err(BioFormatsError::Format(
                "Misaligned binary DICOM value".into(),
            ));
        }
        if self.value.len() % 2 != 0 {
            self.value
                .push(if matches!(&self.vr, b"UI" | b"OB" | b"UN") {
                    0
                } else {
                    b' '
                });
        }
        if self.value.len() > u32::MAX as usize
            || (!vr_has_long_length(&self.vr) && self.value.len() > u16::MAX as usize)
        {
            return Err(BioFormatsError::Format(
                "Invalid supplementary DICOM VR or length".into(),
            ));
        }
        Ok(())
    }
    fn write(&self, w: &mut impl Write) -> Result<()> {
        write_elem(w, self.group, self.element, &self.vr, &self.value)?;
        Ok(())
    }
}

/// Java ITagProvider. Providers are evaluated in registration order at write time.
pub trait DicomTagProvider: Send + Sync {
    fn tags(&self) -> Result<Vec<DicomTag>>;
}
impl<F: Fn() -> Result<Vec<DicomTag>> + Send + Sync> DicomTagProvider for F {
    fn tags(&self) -> Result<Vec<DicomTag>> {
        self()
    }
}

#[derive(Clone)]
struct DicomJsonProvider(Vec<DicomTag>);
impl DicomTagProvider for DicomJsonProvider {
    fn tags(&self) -> Result<Vec<DicomTag>> {
        Ok(self.0.clone())
    }
}

impl DicomJsonProvider {
    fn read_tags(root: &serde_json::Value) -> Result<Vec<DicomTag>> {
        let invalid = || BioFormatsError::Format("Invalid DICOM JSON metadata".into());
        let mut tags = Vec::new();
        for (name, obj) in root.as_object().ok_or_else(invalid)? {
            if !obj.is_object() {
                return Err(invalid());
            }
            let (g, e) = if let Some(tag) = obj.get("Tag") {
                let (g, e) = tag
                    .as_str()
                    .ok_or_else(invalid)?
                    .trim_matches(['(', ')'])
                    .split_once(',')
                    .ok_or_else(invalid)?;
                (
                    u16::from_str_radix(g.trim(), 16).map_err(|_| invalid())?,
                    u16::from_str_radix(e.trim(), 16).map_err(|_| invalid())?,
                )
            } else {
                *DICOM_DICTIONARY
                    .by_name
                    .get(&normalized_tag_name(name))
                    .ok_or_else(invalid)?
            };
            let vr: [u8; 2] = obj["VR"]
                .as_str()
                .or_else(|| dicom_tag_info(g, e).map(|t| t.1))
                .ok_or_else(invalid)?
                .as_bytes()
                .try_into()
                .map_err(|_| invalid())?;
            let mut tag = DicomTag::new(g, e, vr, Vec::new());
            if let Some(strategy) = obj.get("ResolutionStrategy") {
                tag.strategy = match strategy.as_str() {
                    Some("APPEND") => ResolutionStrategy::Append,
                    Some("IGNORE") => ResolutionStrategy::Ignore,
                    Some("REPLACE") => ResolutionStrategy::Replace,
                    _ => return Err(invalid()),
                };
            }
            if &vr == b"SQ" {
                if let Some(sequence) = obj.get("Sequence") {
                    let mut children = Self::read_tags(sequence)?;
                    children.sort_by_key(|t| (t.group, t.element));
                    let mut item = Vec::new();
                    for t in &mut children {
                        t.prepare()?;
                        t.write(&mut item)?;
                    }
                    tag.value.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
                    tag.value.extend_from_slice(
                        &u32::try_from(item.len())
                            .map_err(|_| invalid())?
                            .to_le_bytes(),
                    );
                    tag.value.extend(item);
                }
            } else if let Some(value) = obj.get("Value") {
                let text = match value {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Number(n) => n.to_string(),
                    _ => return Err(invalid()),
                };
                macro_rules! numbers {
                    ($ty:ty) => {
                        for v in text.split(',') {
                            tag.value.extend_from_slice(
                                &v.trim()
                                    .parse::<$ty>()
                                    .map_err(|_| invalid())?
                                    .to_le_bytes(),
                            );
                        }
                    };
                }
                match &vr {
                    b"AT" | b"US" | b"OW" => numbers!(u16),
                    b"SS" => numbers!(i16),
                    b"SL" => numbers!(i32),
                    b"SV" => numbers!(i64),
                    b"UV" | b"OV" => numbers!(u64),
                    b"UL" | b"OL" => numbers!(u32),
                    b"FD" | b"OD" => numbers!(f64),
                    b"FL" | b"OF" => numbers!(f32),
                    b"OB" => numbers!(u8),
                    _ => tag.value = text.into_bytes(),
                }
            }
            tags.push(tag);
        }
        Ok(tags)
    }
}

/// DICOM Secondary Capture writer.
///
/// Produces valid DICOM files with Explicit VR Little Endian transfer syntax.
/// Generates minimal UIDs for patient/study/series/instance.
pub struct DicomWriter {
    providers: Vec<Box<dyn DicomTagProvider>>,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl DicomWriter {
    pub fn add_tag_provider(&mut self, provider: impl DicomTagProvider + 'static) -> Result<()> {
        if self.path.is_some() {
            return Err(BioFormatsError::Format(
                "Set extra metadata before set_id".into(),
            ));
        }
        self.providers.push(Box::new(provider));
        Ok(())
    }
    pub fn set_extra_metadata(&mut self, path: &Path) -> Result<()> {
        if self.path.is_some()
            || !path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("json"))
        {
            return Err(BioFormatsError::Format(
                "Expected DICOM JSON before set_id".into(),
            ));
        }
        let bytes = std::fs::read(path)?;
        let root = serde_json::from_slice(&bytes).map_err(|e| {
            BioFormatsError::Format(format!("Invalid DICOM JSON in {}: {e}", path.display()))
        })?;
        let tags = DicomJsonProvider::read_tags(&root)?;
        self.add_tag_provider(DicomJsonProvider(tags))
    }

    pub fn new() -> Self {
        DicomWriter {
            providers: Vec::new(),
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for DicomWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Write an Explicit VR LE data element.
fn write_elem(
    w: &mut impl Write,
    group: u16,
    elem: u16,
    vr: &[u8; 2],
    data: &[u8],
) -> std::io::Result<()> {
    w.write_all(&group.to_le_bytes())?;
    w.write_all(&elem.to_le_bytes())?;
    w.write_all(vr)?;
    if vr_has_long_length(vr) {
        w.write_all(&[0u8; 2])?; // reserved
        w.write_all(&(data.len() as u32).to_le_bytes())?;
    } else {
        w.write_all(&(data.len() as u16).to_le_bytes())?;
    }
    w.write_all(data)?;
    // Pad odd-length values
    if data.len() % 2 != 0 {
        w.write_all(&[0x20])?; // space padding for strings
    }
    Ok(())
}

fn write_elem_str(
    w: &mut impl Write,
    group: u16,
    elem: u16,
    vr: &[u8; 2],
    s: &str,
) -> std::io::Result<()> {
    let mut data = s.as_bytes().to_vec();
    if data.len() % 2 != 0 {
        data.push(if vr == b"UI" { 0x00 } else { 0x20 });
    } // pad to even
    write_elem(w, group, elem, vr, &data)
}

fn dicom_writer_bits(meta: &ImageMetadata) -> (u16, u16) {
    let allocated = match meta.pixel_type {
        PixelType::Bit => 1,
        _ => (meta.pixel_type.bytes_per_sample() * 8) as u16,
    };
    let requested = meta.bits_per_pixel;
    let stored = if requested == 0 || requested > allocated || (requested == 8 && allocated != 8) {
        allocated
    } else {
        requested
    };
    (allocated, stored)
}

/// Generate a simple UID based on timestamp + counter.
fn generate_uid(suffix: u32) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    // Root: 1.2.826.0.1 (dummy OID prefix for generated UIDs)
    format!("1.2.826.0.1.{ts}.{}.{seq}.{suffix}", std::process::id())
}

impl crate::common::writer::FormatWriter for DicomWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("dcm") | Some("dicom"))
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if matches!(
            meta.pixel_type,
            PixelType::Bit | PixelType::Float32 | PixelType::Float64
        ) {
            return Err(BioFormatsError::Format(format!(
                "DICOM writer does not support PixelType::{:?}",
                meta.pixel_type
            )));
        }
        self.meta = Some(meta.clone());
        self.planes.clear();
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "DICOM",
            meta,
            self.planes.len(),
            plane_index,
            data.len(),
        )?;
        let mut plane = data.to_vec();
        let width = meta.pixel_type.bytes_per_sample();
        if !meta.is_little_endian && width > 1 {
            for sample in plane.chunks_exact_mut(width) {
                sample.reverse();
            }
        }
        self.planes.push(plane);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("DICOM", meta, self.planes.len())?;
        if meta.size_x > u16::MAX as u32 || meta.size_y > u16::MAX as u32 {
            return Err(BioFormatsError::Format(format!(
                "DICOM writer: dimensions {}x{} exceed 16-bit Rows/Columns limit",
                meta.size_x, meta.size_y
            )));
        }
        let uid_study = generate_uid(1);
        let uid_series = generate_uid(2);
        let uid_instance = generate_uid(3);
        let uid_sop_class = "1.2.840.10008.5.1.4.1.1.7"; // Secondary Capture

        let mut tags = vec![
            // Patient module
            DicomTag::new(0x0010, 0x0010, *b"PN", "Anonymous"),
            DicomTag::new(0x0010, 0x0020, *b"LO", "0"),
            // Study module
            DicomTag::new(0x0020, 0x000D, *b"UI", uid_study),
            DicomTag::new(0x0020, 0x0010, *b"SH", "1"),
            // Series module
            DicomTag::new(0x0020, 0x000E, *b"UI", uid_series),
            DicomTag::new(0x0020, 0x0011, *b"IS", "1"),
            // SOP Common
            DicomTag::new(0x0008, 0x0016, *b"UI", uid_sop_class),
            DicomTag::new(0x0008, 0x0018, *b"UI", uid_instance),
        ];
        // Image module
        let (bits_allocated, bits_stored) = dicom_writer_bits(meta);
        let spp = if meta.is_rgb { meta.size_c as u16 } else { 1 };
        let photometric = if meta.is_rgb { "RGB" } else { "MONOCHROME2" };
        let pixel_rep: u16 = match meta.pixel_type {
            PixelType::Int8 | PixelType::Int16 | PixelType::Int32 => 1,
            _ => 0,
        };

        tags.push(DicomTag::new(0x0028, 0x0002, *b"US", (spp).to_le_bytes())); // SamplesPerPixel
        tags.push(DicomTag::new(0x0028, 0x0004, *b"CS", photometric));
        if meta.is_rgb {
            let planar_configuration: u16 = if meta.is_interleaved { 0 } else { 1 };
            tags.push(DicomTag::new(
                0x0028,
                0x0006,
                *b"US",
                (planar_configuration).to_le_bytes(),
            )); // PlanarConfiguration
        }
        tags.push(DicomTag::new(
            0x0028,
            0x0010,
            *b"US",
            (meta.size_y as u16).to_le_bytes(),
        )); // Rows
        tags.push(DicomTag::new(
            0x0028,
            0x0011,
            *b"US",
            (meta.size_x as u16).to_le_bytes(),
        )); // Columns
        tags.push(DicomTag::new(
            0x0028,
            0x0100,
            *b"US",
            (bits_allocated).to_le_bytes(),
        )); // BitsAllocated
        tags.push(DicomTag::new(
            0x0028,
            0x0101,
            *b"US",
            (bits_stored).to_le_bytes(),
        )); // BitsStored
        tags.push(DicomTag::new(
            0x0028,
            0x0102,
            *b"US",
            (bits_stored - 1).to_le_bytes(),
        )); // HighBit
        tags.push(DicomTag::new(
            0x0028,
            0x0103,
            *b"US",
            (pixel_rep).to_le_bytes(),
        )); // PixelRepresentation

        if self.planes.len() > 1 {
            tags.push(DicomTag::new(
                0x0028,
                0x0008,
                *b"IS",
                self.planes.len().to_string(),
            )); // NumberOfFrames
        }

        let mut tags: std::collections::BTreeMap<_, _> = tags
            .into_iter()
            .map(|tag| ((tag.group, tag.element), tag))
            .collect();
        for provider in &self.providers {
            for tag in provider.tags()? {
                let key = (tag.group, tag.element);
                if tag.strategy == ResolutionStrategy::Ignore && tags.contains_key(&key) {
                    continue;
                }
                // The writer controls file meta, SOP class, pixel layout and pixel data.
                if tag.group <= 2
                    || tag.group >= 0x7fe0
                    || matches!(
                        key,
                        (8, 0x16)
                            | (0x48, 6 | 7 | 0x105 | 0x302 | 0x303)
                            | (0x5200, 0x9230)
                            | (0x28, 2 | 4 | 6 | 8 | 0x10 | 0x11 | 0x100..=0x103)
                    )
                {
                    return Err(BioFormatsError::Format(
                        "Supplementary tag conflicts with DICOM layout".into(),
                    ));
                }
                if key == (8, 0x18) && (tag.vr != *b"UI" || tag.value.is_empty()) {
                    return Err(BioFormatsError::Format("Invalid SOP Instance UID".into()));
                }
                if tag.strategy == ResolutionStrategy::Append {
                    if let Some(existing) = tags.get_mut(&key) {
                        if &tag.vr != b"SQ" || tag.vr != existing.vr {
                            return Err(BioFormatsError::Format(
                                "Only DICOM sequences can be appended".into(),
                            ));
                        }
                        existing.value.extend(tag.value);
                        continue;
                    }
                }
                tags.insert(key, tag);
            }
        }
        // Resolve provider failures before opening or truncating the destination.
        for tag in tags.values_mut() {
            tag.prepare()?;
        }
        let total_bytes: usize = self.planes.iter().map(|p| p.len()).sum();
        let padded_total_bytes = u32::try_from(total_bytes)
            .ok()
            .and_then(|n| n.checked_add(n % 2))
            .ok_or_else(|| {
                BioFormatsError::Format("DICOM pixel data exceeds explicit length".into())
            })?;
        let f = File::create(path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        // 128-byte preamble + DICM magic
        w.write_all(&[0u8; 128]).map_err(BioFormatsError::Io)?;
        w.write_all(b"DICM").map_err(BioFormatsError::Io)?;

        // File Meta Information (group 0002)
        // First write meta elements to a buffer to compute group length
        let mut meta_buf: Vec<u8> = Vec::new();
        write_elem(&mut meta_buf, 0x0002, 0x0001, b"OB", &[0x00, 0x01]).unwrap(); // FileMetaVersion
        write_elem_str(&mut meta_buf, 0x0002, 0x0002, b"UI", uid_sop_class).unwrap(); // MediaStorageSOPClassUID
        write_elem(
            &mut meta_buf,
            0x0002,
            0x0003,
            b"UI",
            &tags[&(8, 0x18)].value,
        )
        .unwrap(); // MediaStorageSOPInstanceUID
        write_elem_str(&mut meta_buf, 0x0002, 0x0010, b"UI", "1.2.840.10008.1.2.1").unwrap(); // TransferSyntax = Explicit VR LE
        write_elem_str(&mut meta_buf, 0x0002, 0x0012, b"UI", "1.2.826.0.1").unwrap(); // ImplementationClassUID

        // Group length element
        write_elem(
            &mut w,
            0x0002,
            0x0000,
            b"UL",
            &(meta_buf.len() as u32).to_le_bytes(),
        )
        .map_err(BioFormatsError::Io)?;
        w.write_all(&meta_buf).map_err(BioFormatsError::Io)?;

        for tag in tags.values() {
            tag.write(&mut w)?;
        }
        // Pixel Data (7FE0,0010)
        w.write_all(&0x7FE0u16.to_le_bytes())
            .map_err(BioFormatsError::Io)?;
        w.write_all(&0x0010u16.to_le_bytes())
            .map_err(BioFormatsError::Io)?;
        let pixel_data_vr = if bits_allocated <= 8 { b"OB" } else { b"OW" };
        w.write_all(pixel_data_vr).map_err(BioFormatsError::Io)?;
        w.write_all(&[0u8; 2]).map_err(BioFormatsError::Io)?; // reserved
        w.write_all(&padded_total_bytes.to_le_bytes())
            .map_err(BioFormatsError::Io)?;
        for plane in &self.planes {
            w.write_all(plane).map_err(BioFormatsError::Io)?;
        }
        if total_bytes % 2 != 0 {
            w.write_all(&[0]).map_err(BioFormatsError::Io)?;
        }

        w.flush().map_err(BioFormatsError::Io)?;
        self.meta = None;
        self.path = None;
        self.providers.clear();
        self.planes.clear();
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dicom_binary_frames_share_bytes_and_only_pad_at_end() {
        let path = std::env::temp_dir().join(format!("bf-packed-{}.dcm", std::process::id()));
        let mut data = vec![0; 128];
        data.extend_from_slice(b"DICM");
        write_elem(&mut data, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0").unwrap();
        write_elem(&mut data, 40, 2, b"US", &1u16.to_le_bytes()).unwrap();
        write_elem(&mut data, 40, 4, b"CS", b"MONOCHROME2 ").unwrap();
        write_elem(&mut data, 40, 8, b"IS", b"3 ").unwrap();
        for (tag, n) in [(16, 1u16), (17, 5), (256, 1), (257, 1), (258, 0), (259, 0)] {
            write_elem(&mut data, 40, tag, b"US", &n.to_le_bytes()).unwrap();
        }
        // Three five-bit frames with values 21, 10 and 31.
        write_elem(
            &mut data,
            0x7fe0,
            16,
            b"OB",
            &(21u16 | (10 << 5) | (31 << 10)).to_le_bytes(),
        )
        .unwrap();
        std::fs::write(&path, data).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 0, 1, 0, 1]);
        assert_eq!(reader.open_bytes(1).unwrap(), [0, 1, 0, 1, 0]);
        assert_eq!(reader.open_bytes_region(2, 1, 0, 3, 1).unwrap(), [1, 1, 1]);
        assert_eq!(
            reader.open_compressed_bytes(1, 0, 0).unwrap().unwrap(),
            [10]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dicom_partial_signed_word_preserves_native_endianness() {
        for width in [1usize, 2, 4] {
            for is_little_endian in [true, false] {
                let meta = ImageMetadata {
                    size_x: 1,
                    size_y: 1,
                    is_little_endian,
                    ..Default::default()
                };
                let mut source = vec![0xff; width];
                source[if is_little_endian { width - 1 } else { 0 }] = 0x0f;
                let bits = width as u16 * 8;
                let actual = normalize_native_pixels(
                    source,
                    &meta,
                    1,
                    bits,
                    bits - 4,
                    bits - 5,
                    1,
                    &PaletteLut::default(),
                );
                assert_eq!(actual, vec![0xff; width]);
            }
        }
    }

    #[test]
    fn dicom_writer_integer_endianness_and_extended_metadata() {
        use crate::common::writer::FormatWriter;
        let dir = std::env::temp_dir().join(format!("bf_dcm_integer_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.dcm");
        let mut uids = std::collections::HashSet::new();
        for pixel_type in [PixelType::Uint16, PixelType::Uint32, PixelType::Int32] {
            let width = pixel_type.bytes_per_sample();
            let be = &[0x12, 0x34, 0xab, 0xcd, 0xfe, 0xdc, 0xba, 0x98][..width * 2];
            let le = be
                .chunks_exact(width)
                .flat_map(|b| b.iter().rev().copied())
                .collect::<Vec<_>>();
            for is_little_endian in [true, false] {
                let mut writer = DicomWriter::new();
                writer
                    .set_metadata(&ImageMetadata {
                        size_x: 2,
                        size_y: 1,
                        pixel_type,
                        is_little_endian,
                        ..Default::default()
                    })
                    .unwrap();
                writer
                    .add_tag_provider(|| {
                        Ok(vec![
                            DicomTag::new(0x11, 0x1010, *b"AT", [0x28, 0, 0x10, 0]),
                            DicomTag::new(0x11, 0x1011, *b"SV", i64::MIN.to_le_bytes()),
                            DicomTag::new(0x11, 0x1012, *b"UV", u64::MAX.to_le_bytes()),
                        ])
                    })
                    .unwrap();
                writer.set_id(&path).unwrap();
                writer
                    .save_bytes(0, if is_little_endian { &le } else { be })
                    .unwrap();
                writer.close().unwrap();
                let mut reader = DicomReader::new();
                reader.set_id(&path).unwrap();
                assert_eq!(reader.metadata().pixel_type, pixel_type);
                assert!(reader.metadata().is_little_endian);
                assert_eq!(reader.open_bytes(0).unwrap(), le);
                assert_eq!(
                    reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
                    le[width..]
                );
                let attrs = parse_dicom(&path).unwrap();
                assert!(uids.insert(attrs.extra["SOPInstanceUID"].clone()));
                assert_eq!(attrs.extra["(0011,1010)"], "(0028,0010)");
                assert_eq!(attrs.extra["(0011,1011)"], i64::MIN.to_string());
                assert_eq!(attrs.extra["(0011,1012)"], u64::MAX.to_string());
            }
        }
        let before = std::fs::read(&path).unwrap();
        for pixel_type in [PixelType::Float32, PixelType::Float64, PixelType::Bit] {
            let mut writer = DicomWriter::new();
            writer.set_id(&path).unwrap();
            assert!(writer
                .set_metadata(&ImageMetadata {
                    pixel_type,
                    ..Default::default()
                })
                .is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn dicom_grouping_layout_uids_and_planar_rgb_positions() {
        let dir = std::env::temp_dir().join(format!("bf_dcm_layout_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for (i, (width, bits, study, series)) in [
            (2u16, 8u16, b"1.2 ", b"1.4 "),
            (2, 8, b"1.2 ", b"1.4 "),
            (2, 16, b"1.2 ", b"1.4 "),
            (4, 8, b"1.2 ", b"1.4 "),
            (6, 8, b"1.2 ", b"1.4 "),
            (2, 8, b"1.8 ", b"1.4 "),
            (2, 8, b"1.2 ", b"1.9 "),
        ]
        .into_iter()
        .enumerate()
        {
            let mut bytes = Vec::new();
            elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
            elem_explicit(&mut bytes, 8, 0x22, b"DA", b"20261220");
            elem_explicit(&mut bytes, 8, 0x32, b"TM", b"131415");
            elem_explicit(&mut bytes, 0x20, 0xd, b"UI", study);
            elem_explicit(&mut bytes, 0x20, 0xe, b"UI", series);
            elem_explicit(
                &mut bytes,
                0x20,
                0x13,
                b"IS",
                format!("{} ", 101 + i).as_bytes(),
            );
            elem_explicit(
                &mut bytes,
                0x20,
                0x32,
                b"DS",
                format!("0\\0\\{i} ").as_bytes(),
            );
            elem_explicit(&mut bytes, 0x28, 4, b"CS", b"RGB ");
            for (tag, value) in [
                (2, 3),
                (6, 1),
                (0x10, 2),
                (0x11, width),
                (0x100, bits),
                (0x101, bits),
                (0x103, 0),
            ] {
                elem_explicit(&mut bytes, 0x28, tag, b"US", &value.to_le_bytes());
            }
            let data = (0..(width * 6 * bits / 8) as u8)
                .map(|p| p + i as u8)
                .collect::<Vec<_>>();
            elem_explicit(&mut bytes, 0x7fe0, 0x10, b"OW", &data);
            paths.push(dir.join(format!("{i}.dcm")));
            std::fs::write(&paths[i], bytes).unwrap();
        }
        let mut reader = DicomReader::new();
        reader.set_id(&paths[1]).unwrap();
        assert_eq!(reader.series_count(), 4);
        // DicomFileInfo.compareTo orders layouts by descending width, so the
        // opened 2x6 8-bit pair is the third series, not the first.
        let widths: Vec<_> = (0..4)
            .map(|s| {
                reader.set_series(s).unwrap();
                (reader.metadata().size_x, reader.metadata().image_count)
            })
            .collect();
        assert_eq!(widths, [(6, 1), (4, 1), (2, 2), (2, 1)]);
        reader.set_series(2).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let planes = &ome.images[2].planes;
        for i in 0..2 {
            let plane = &planes[i as usize];
            assert_eq!(
                (plane.the_c, plane.the_z, plane.position_z),
                (0, i, Some(i as f64))
            );
            assert_eq!(
                reader.open_bytes_region(i, 1, 0, 1, 2).unwrap(),
                [1, 3, 5, 7, 9, 11].map(|v| v + i as u8)
            );
        }
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn supplemental_dictionary_resolves_names_and_explicit_numbers() {
        let tags = DicomJsonProvider::read_tags(&serde_json::json!({
            "Patient'sAge":{"Value":"030Y"},
            "privateLabel":{"Tag":"(0018,1030)", "Value":"Example"},
            "INSTITUTION ADDRESS":{"Value":"Example"}
        }))
        .unwrap();
        assert_eq!(tags.len(), 3);
        assert!(tags
            .iter()
            .any(|t| t.group == 0x10 && t.element == 0x1010 && t.vr == *b"AS"));
        assert!(tags
            .iter()
            .any(|t| t.group == 0x18 && t.element == 0x1030 && t.vr == *b"LO"));
        assert!(tags
            .iter()
            .any(|t| t.group == 8 && t.element == 0x81 && t.vr == *b"ST"));
    }

    #[test]
    fn grouped_dicom_routes_compressed_tiles_to_their_file() {
        let dir = std::env::temp_dir().join(format!("bf_grouped_tiles_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = [dir.join("a.dcm"), dir.join("b.dcm")];
        for (i, path) in paths.iter().enumerate() {
            let mut bytes = Vec::new();
            elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.4.50\0");
            elem_explicit(&mut bytes, 8, 0x22, b"DA", b"20261220");
            elem_explicit(&mut bytes, 8, 0x32, b"TM", b"131415");
            elem_explicit(
                &mut bytes,
                0x20,
                0x13,
                b"IS",
                if i == 0 { b"1 " } else { b"2 " },
            );
            elem_explicit(
                &mut bytes,
                0x28,
                8,
                b"IS",
                if i == 0 { b"1 " } else { b"2 " },
            );
            for (element, value) in [
                (0x10, 2u16),
                (0x11, 2),
                (2, 1),
                (0x100, 8),
                (0x101, 8),
                (0x103, 0),
            ] {
                elem_explicit(&mut bytes, 0x28, element, b"US", &value.to_le_bytes());
            }
            let fragments = (0..=i)
                .map(|local| vec![0xff, 0xd8, i as u8, local as u8])
                .collect::<Vec<_>>();
            elem_encapsulated_pixel_data(&mut bytes, &fragments);
            std::fs::write(path, bytes).unwrap();
        }
        let mut reader = DicomReader::new();
        reader.set_id(&paths[0]).unwrap();
        assert_eq!(reader.metadata().image_count, 3);
        assert_eq!(reader.tile_grid(1).unwrap().columns, 1);
        let mut out = [0; 4];
        assert_eq!(
            reader
                .open_compressed_bytes_into(1, 0, 0, &mut out)
                .unwrap(),
            Some(4)
        );
        assert_eq!(out, [255, 216, 1, 0]);
        let CompressedExtractionSupport::Supported(info) =
            reader.compressed_level_info(1, 0).unwrap()
        else {
            panic!()
        };
        assert_eq!(info.plane_index, 1);
        let tile = reader
            .read_compressed_tile(1, 0, 0, 0, &[CompressedTileMode::OriginalBytes])
            .unwrap();
        assert_eq!(tile.plane_index, 1);
        assert!(matches!(tile.bytes,CompressedBytes::FileRange{path,..} if path==paths[1]));
        assert_eq!(
            reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
            [255, 216, 0, 0]
        );
        assert_eq!(
            reader.open_compressed_bytes(2, 0, 0).unwrap().unwrap(),
            [255, 216, 1, 1]
        );
        assert!(reader.open_compressed_bytes(3, 0, 0).is_err());
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn supplemental_tags_cannot_corrupt_layout_or_truncate_destination() {
        use crate::common::writer::FormatWriter;
        let path = std::env::temp_dir().join(format!("bf_bad_tags_{}.dcm", std::process::id()));
        std::fs::write(&path, b"preserve").unwrap();
        let mut duplicate = DicomTag::new(0x10, 0x10, *b"PN", "Duplicate");
        duplicate.strategy = ResolutionStrategy::Append;
        for tag in [
            duplicate,
            DicomTag::new(0x28, 0x10, *b"US", 99u16.to_le_bytes()),
            DicomTag::new(0x7fe0, 0x10, *b"OB", [1, 2]),
            DicomTag::new(0x48, 6, *b"UL", 2u32.to_le_bytes()),
            DicomTag::new(0x48, 7, *b"UL", 2u32.to_le_bytes()),
            DicomTag::new(0x48, 0x303, *b"UL", 2u32.to_le_bytes()),
            DicomTag::new(0x11, 0x10, *b"ZZ", "Invalid"),
            DicomTag::new(0x11, 0x10, *b"UL", [1, 2]),
            DicomTag::new(0x11, 0x10, *b"SQ", [1]),
            DicomTag::new(0x11, 0x10, *b"SQ", [254, 255, 0, 224, 2, 0, 0, 0, 1, 2]),
        ] {
            let mut writer = DicomWriter::new();
            writer
                .add_tag_provider(move || Ok(vec![tag.clone()]))
                .unwrap();
            writer
                .set_metadata(&ImageMetadata {
                    size_x: 2,
                    size_y: 1,
                    ..Default::default()
                })
                .unwrap();
            writer.set_id(&path).unwrap();
            writer.save_bytes(0, &[3, 7]).unwrap();
            assert!(writer.close().is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn compressed_frames_exclude_item_headers_delimiters_and_trailing_elements() {
        let path = std::env::temp_dir().join(format!("bf_fragment_{}.dcm", std::process::id()));
        let mut bytes = Vec::new();
        elem_encapsulated_pixel_data(&mut bytes, &[vec![1, 2], vec![3, 4], vec![5, 6]]);
        bytes.extend_from_slice(b"trailing elements");
        std::fs::write(&path, &bytes).unwrap();
        let fragments = [20, 30, 40].map(|start| {
            (
                start,
                PixelFragment {
                    offset: start + 8,
                    length: 2,
                },
            )
        });
        let mut reader = DicomReader::new();
        reader.path = Some(path.clone());
        reader.meta = Some(ImageMetadata {
            size_x: 2,
            size_y: 1,
            image_count: 2,
            ..Default::default()
        });
        reader.transfer_syntax = "1.2.840.10008.1.2.4.50".into();
        reader.encapsulated = true;
        reader.encapsulated_frames = frames_from_fragments(&fragments, &[0, 20], 2).unwrap();
        assert_eq!(
            reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
            [1, 2, 3, 4]
        );
        let mut buf = [23; 3];
        assert!(reader
            .open_compressed_bytes_into(0, 0, 0, &mut buf)
            .is_err());
        assert_eq!(buf, [23; 3]);
        assert_eq!(
            reader
                .open_compressed_bytes_into(1, 0, 0, &mut buf)
                .unwrap(),
            Some(2)
        );
        assert_eq!(buf, [5, 6, 23]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn supplemental_json_and_provider_resolve_in_registration_order() {
        use crate::common::writer::FormatWriter;
        let path = std::env::temp_dir().join(format!("bf_tags_{}.dcm", std::process::id()));
        let json = path.with_extension("json");
        let mut writer = DicomWriter::new();
        assert!(writer.set_extra_metadata(&path).is_err());
        std::fs::write(&json, b"{").unwrap();
        assert!(writer.set_extra_metadata(&json).is_err());
        std::fs::write(&json, r#"{"PatientName":{"Value":"First"},"BodyPartExamined":{"Value":"BRAIN"},"ContributingEquipmentSequence":{"Sequence":{"Manufacturer":{"Value":"Example"}}}}"#).unwrap();
        writer.set_extra_metadata(&json).unwrap();
        writer
            .add_tag_provider(|| {
                let mut id = DicomTag::new(0x10, 0x20, *b"LO", "Ignored");
                id.strategy = ResolutionStrategy::Ignore;
                Ok(vec![
                    id,
                    DicomTag::new(0x10, 0x10, *b"PN", "Second"),
                    DicomTag::new(8, 0x18, *b"UI", "1.2.3456789"),
                ])
            })
            .unwrap();
        writer
            .set_metadata(&ImageMetadata {
                size_x: 2,
                size_y: 1,
                ..Default::default()
            })
            .unwrap();
        writer.set_id(&path).unwrap();
        assert!(writer.set_extra_metadata(&json).is_err());
        writer.save_bytes(0, &[3, 7]).unwrap();
        writer.close().unwrap();
        let data = std::fs::read(&path).unwrap();
        // Both the file meta header and dataset must use the final SOP instance UID.
        assert_eq!(
            data.windows(12).filter(|w| *w == b"1.2.3456789\0").count(),
            2
        );
        for word in ["Second", "BRAIN ", "Example "] {
            assert!(data.windows(word.len()).any(|w| w == word.as_bytes()));
        }
        for word in ["First", "Ignored", "Anonymous"] {
            assert!(!data.windows(word.len()).any(|w| w == word.as_bytes()));
        }
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [3, 7]);
        std::fs::remove_file(json).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    fn elem_explicit(bytes: &mut Vec<u8>, group: u16, element: u16, vr: &[u8; 2], value: &[u8]) {
        bytes.extend_from_slice(&group.to_le_bytes());
        bytes.extend_from_slice(&element.to_le_bytes());
        bytes.extend_from_slice(vr);
        if vr_has_long_length(vr) {
            bytes.extend_from_slice(&0u16.to_le_bytes());
            bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
        } else {
            bytes.extend_from_slice(&(value.len() as u16).to_le_bytes());
        }
        bytes.extend_from_slice(value);
    }

    fn elem_encapsulated_pixel_data(bytes: &mut Vec<u8>, fragments: &[Vec<u8>]) {
        bytes.extend_from_slice(&0x7FE0u16.to_le_bytes());
        bytes.extend_from_slice(&0x0010u16.to_le_bytes());
        bytes.extend_from_slice(b"OB");
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE000u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());

        for fragment in fragments {
            let mut padded = fragment.clone();
            if padded.len() % 2 == 1 {
                padded.push(0);
            }
            bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
            bytes.extend_from_slice(&0xE000u16.to_le_bytes());
            bytes.extend_from_slice(&(padded.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&padded);
        }

        bytes.extend_from_slice(&0xFFFEu16.to_le_bytes());
        bytes.extend_from_slice(&0xE0DDu16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }

    fn rle_header(offsets: &[u32]) -> Vec<u8> {
        // 64-byte RLE header: segment count + 15 offsets, all little-endian u32.
        let mut h = vec![0u8; 64];
        h[0..4].copy_from_slice(&(offsets.len() as u32).to_le_bytes());
        for (i, &off) in offsets.iter().enumerate() {
            let o = 4 + i * 4;
            h[o..o + 4].copy_from_slice(&off.to_le_bytes());
        }
        h
    }

    #[test]
    fn dicom_orientation_permutates_and_flips_patient_axes() {
        use crate::common::orientation::AnatomicalOrientation::*;
        let mut reader = DicomReader::new();
        reader.meta = Some(ImageMetadata::default());
        let terms = |reader: &DicomReader| reader.axis_orientations().map(|o| o.map(|v| v.term));
        assert_eq!(
            terms(&reader),
            [
                Some(RightToLeft),
                Some(AnteriorToPosterior),
                None,
                Some(InferiorToSuperior),
                None
            ]
        );
        reader.meta.as_mut().unwrap().series_metadata.insert(
            "ImageOrientationPatient".into(),
            MetadataValue::String("0\\-1\\0\\1\\0\\0".into()),
        );
        assert_eq!(
            terms(&reader),
            [
                Some(PosteriorToAnterior),
                Some(RightToLeft),
                None,
                Some(InferiorToSuperior),
                None
            ]
        );
        reader.meta.as_mut().unwrap().series_metadata.insert(
            "AnatomicalOrientationType".into(),
            MetadataValue::String("QUADRUPED".into()),
        );
        assert_eq!(
            terms(&reader),
            [
                Some(DorsalToVentral),
                Some(RightToLeft),
                None,
                Some(CaudalToCranial),
                None
            ]
        );
    }

    #[test]
    fn dicom_rle_decodes_single_segment_8bit() {
        // 2x2 grayscale, one PackBits segment with literal run [10,20,30,40].
        let mut data = rle_header(&[64]);
        data.extend_from_slice(&[3, 10, 20, 30, 40]); // PackBits: literal of 4 bytes
        let out = decode_dicom_rle(&data, 2, 2, 1, 1).expect("RLE decode");
        assert_eq!(out, vec![10, 20, 30, 40]);
    }

    #[test]
    fn dicom_rle_decodes_16bit_two_segments() {
        // 1x2 (2 pixels) 16-bit, two segments: MSB plane then LSB plane.
        // Pixel values: 0x0102, 0x0304 (little-endian native output).
        let seg_start_0 = 64u32;
        // MSB segment: literal [0x01, 0x03]
        let msb = [1u8, 0x01, 0x03];
        let seg_start_1 = seg_start_0 + msb.len() as u32;
        // LSB segment: literal [0x02, 0x04]
        let lsb = [1u8, 0x02, 0x04];
        let mut data = rle_header(&[seg_start_0, seg_start_1]);
        data.extend_from_slice(&msb);
        data.extend_from_slice(&lsb);
        let out = decode_dicom_rle(&data, 1, 2, 1, 2).expect("RLE 16-bit decode");
        // Little-endian native: low byte first, then high byte.
        assert_eq!(out, vec![0x02, 0x01, 0x04, 0x03]);
    }

    #[test]
    fn dicom_rle_decodes_rgb_three_segments() {
        // 1x1 RGB 8-bit: 3 segments (R, G, B), interleaved on output.
        let s0 = 64u32;
        let r = [0u8, 255]; // PackBits literal of 1 byte: 255
        let s1 = s0 + r.len() as u32;
        let g = [0u8, 128];
        let s2 = s1 + g.len() as u32;
        let b = [0u8, 64];
        let mut data = rle_header(&[s0, s1, s2]);
        data.extend_from_slice(&r);
        data.extend_from_slice(&g);
        data.extend_from_slice(&b);
        let out = decode_dicom_rle(&data, 1, 1, 3, 1).expect("RLE RGB decode");
        assert_eq!(out, vec![255, 128, 64]);
    }

    #[test]
    fn dicom_jpeg_trim_appends_eoi() {
        // No EOI marker present; one should be appended. Needs 0xFF at index 2.
        let input = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x00, 0x00];
        let out = trim_dicom_jpeg(input);
        assert_eq!(&out[out.len() - 2..], &[0xff, 0xd9]);
    }

    #[test]
    fn dicom_jpeg_trim_truncates_after_eoi() {
        let input = vec![0xff, 0xd8, 0xff, 0xd9, 0x11, 0x22, 0x33, 0x44];
        let out = trim_dicom_jpeg(input);
        assert_eq!(out, vec![0xff, 0xd8, 0xff, 0xd9]);
    }

    #[test]
    fn dicom_wsi_sparse_focal_and_optical_positions_keep_frame_numbers() {
        fn delimiter(out: &mut Vec<u8>, element: u16) {
            out.extend(0xfffeu16.to_le_bytes());
            out.extend(element.to_le_bytes());
            out.extend(if element == 0xe000 { u32::MAX } else { 0 }.to_le_bytes());
        }
        fn sequence(out: &mut Vec<u8>, group: u16, element: u16) {
            elem_explicit(out, group, element, b"SQ", &[]);
            let n = out.len();
            out[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!("bf_wsi_paths_{}.dcm", std::process::id()));
        let mut bytes = Vec::new();
        elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x28, 8, b"IS", b"6 ");
        for (tag, n) in [(0x10, 1u16), (0x11, 1), (0x100, 8), (0x101, 8)] {
            elem_explicit(&mut bytes, 0x28, tag, b"US", &n.to_le_bytes());
        }
        for (tag, n) in [(6, 2u32), (7, 1), (0x302, 2), (0x303, 2)] {
            elem_explicit(&mut bytes, 0x48, tag, b"UL", &n.to_le_bytes());
        }
        sequence(&mut bytes, 0x5200, 0x9230);
        // XY reversed, second frame missing its position, repeated XY at
        // different focal planes and optical paths.
        for (col, z, channel) in [
            (2i32, 0, "A"),
            (0, 0, "A"),
            (1, 0, "A"),
            (1, 1, "A"),
            (2, 1, "A"),
            (1, 0, "B"),
        ] {
            delimiter(&mut bytes, 0xe000);
            if col != 0 {
                sequence(&mut bytes, 0x48, 0x021a);
                delimiter(&mut bytes, 0xe000);
                elem_explicit(&mut bytes, 0x40, 0x74a, b"DS", format!("{z} ").as_bytes());
                elem_explicit(&mut bytes, 0x48, 0x21e, b"SL", &col.to_le_bytes());
                elem_explicit(&mut bytes, 0x48, 0x21f, b"SL", &1i32.to_le_bytes());
                delimiter(&mut bytes, 0xe00d);
                delimiter(&mut bytes, 0xe0dd);
            }
            sequence(&mut bytes, 0x48, 0x207);
            delimiter(&mut bytes, 0xe000);
            elem_explicit(
                &mut bytes,
                0x48,
                0x106,
                b"SH",
                format!("{channel} ").as_bytes(),
            );
            delimiter(&mut bytes, 0xe00d);
            delimiter(&mut bytes, 0xe0dd);
            delimiter(&mut bytes, 0xe00d);
        }
        delimiter(&mut bytes, 0xe0dd);
        elem_explicit(&mut bytes, 0x7fe0, 0x10, b"OB", &[11, 99, 10, 20, 21, 30]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let m = reader.metadata();
        assert_eq!(
            (m.size_z, m.size_c, m.image_count, m.is_rgb),
            (2, 2, 4, false)
        );
        for (p, expected) in [[10, 11], [30, 0], [20, 21], [0, 0]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(reader.open_bytes(p as u32).unwrap(), expected);
            for (x, v) in expected.into_iter().enumerate() {
                assert_eq!(
                    reader
                        .open_bytes_region(p as u32, x as u32, 0, 1, 1)
                        .unwrap(),
                    [v]
                );
                assert_eq!(
                    reader.open_compressed_bytes(p as u32, x as u32, 0).unwrap(),
                    (v != 0).then_some(vec![v])
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dicom_wsi_dense_focal_planes_and_unsupported_layouts() {
        let path = std::env::temp_dir().join(format!("bf_wsi_dense_{}.dcm", std::process::id()));
        let mut bytes = Vec::new();
        elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x28, 8, b"IS", b"4 ");
        for (tag, n) in [(0x10, 1u16), (0x11, 1), (0x100, 8), (0x101, 8)] {
            elem_explicit(&mut bytes, 0x28, tag, b"US", &n.to_le_bytes());
        }
        for (tag, n) in [(6, 2u32), (7, 1), (0x303, 2)] {
            elem_explicit(&mut bytes, 0x48, tag, b"UL", &n.to_le_bytes());
        }
        let depth_offset = bytes.len() - 4;
        elem_explicit(&mut bytes, 0x7fe0, 0x10, b"OB", &[10, 11, 20, 21]);
        std::fs::write(&path, &bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_z, 2);
        for (p, pixels) in [[10, 11], [20, 21]].into_iter().enumerate() {
            assert_eq!(reader.open_bytes(p as u32).unwrap(), pixels);
            assert_eq!(
                reader
                    .open_compressed_bytes(p as u32, 0, 0)
                    .unwrap()
                    .unwrap(),
                [pixels[0]]
            );
        }
        bytes[depth_offset] = 1;
        std::fs::write(&path, &bytes).unwrap();
        assert!(reader.set_id(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dicom_fragmented_jpeg_without_basic_offsets() {
        let mut bytes = Vec::new();
        elem_encapsulated_pixel_data(
            &mut bytes,
            &[
                vec![0xff, 0xd8],
                vec![0xff, 0xd9],
                vec![0xff, 0xd8],
                vec![1, 0xff, 0xd9],
            ],
        );
        let parse = |data: &[u8], offsets: Vec<u64>| {
            let mut r = std::io::Cursor::new(data);
            r.set_position(12);
            parse_encapsulated_pixel_data(
                &mut r,
                2,
                EncapsulatedSyntax::Jpeg,
                offsets,
                data.len() as u64,
            )
        };
        let frames = parse(&bytes, vec![]).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].fragments.len(), 2);
        assert_eq!(frames[1].fragments[0].offset, 48);
        bytes[39] = 0;
        assert!(parse(&bytes, vec![]).is_err());
        assert!(parse(&bytes, vec![0, 21]).is_err());
        assert_eq!(parse(&bytes, vec![0, 20]).unwrap()[1].fragments.len(), 2);
    }
    #[test]
    fn dicom_wsi_planar_rgb_crop_preserves_channel_planes() {
        let path = std::env::temp_dir().join(format!("bf_planar_{}.dcm", std::process::id()));
        std::fs::write(&path, [1, 2, 11, 12, 21, 22, 3, 4, 13, 14, 23, 24]).unwrap();
        let mut reader = DicomReader::new();
        reader.path = Some(path.clone());
        reader.meta = Some(ImageMetadata {
            size_x: 4,
            size_y: 1,
            size_c: 3,
            image_count: 1,
            is_rgb: true,
            is_interleaved: false,
            ..Default::default()
        });
        reader.source_frame_count = 2;
        reader.source_tile_width = 2;
        reader.source_tile_height = 1;
        reader.source_samples_per_pixel = 3;
        reader.bits_allocated = 8;
        reader.bits_stored = 8;
        reader.planar_configuration = 1;
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 1).unwrap(),
            [2, 3, 12, 13, 22, 23]
        );
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            [1, 2, 3, 4, 11, 12, 13, 14, 21, 22, 23, 24]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dicom_wsi_stitches_encapsulated_jpeg_tiles() {
        let dir = std::env::temp_dir().join(format!("bf_dicom_wsi_jpeg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wsi_jpeg_tiles.dcm");
        let mut bytes = Vec::new();
        let mut tile0 = Vec::new();
        let mut tile1 = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut tile0, 100)
            .encode_image(&image::GrayImage::from_raw(2, 2, vec![16; 4]).unwrap())
            .unwrap();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut tile1, 100)
            .encode_image(&image::GrayImage::from_raw(2, 2, vec![240; 4]).unwrap())
            .unwrap();

        elem_explicit(
            &mut bytes,
            0x0002,
            0x0010,
            b"UI",
            b"1.2.840.10008.1.2.4.50\0",
        );
        elem_explicit(
            &mut bytes,
            0x0008,
            0x0016,
            b"UI",
            b"1.2.840.10008.5.1.4.1.1.77.1.6\0",
        );
        elem_explicit(&mut bytes, 0x0028, 0x0002, b"US", &1u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0004, b"CS", b"MONOCHROME2 ");
        elem_explicit(&mut bytes, 0x0028, 0x0008, b"IS", b"2");
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &2u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0011, b"US", &2u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0100, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0101, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0103, b"US", &0u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0048, 0x0006, b"UL", &4u32.to_le_bytes());
        elem_explicit(&mut bytes, 0x0048, 0x0007, b"UL", &2u32.to_le_bytes());
        elem_encapsulated_pixel_data(&mut bytes, &[tile0, tile1]);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 2));
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.tile_grid(0).unwrap().columns, 2);
        assert_eq!(reader.tile_bounding_box(0, 1, 0).unwrap().x, 2);
        assert!(reader
            .open_compressed_bytes(0, 1, 0)
            .unwrap()
            .unwrap()
            .starts_with(&[0xff, 0xd8]));
        let pixels = reader.open_bytes(0).unwrap();
        assert_eq!(pixels.len(), 8);
        for &px in &[pixels[0], pixels[1], pixels[4], pixels[5]] {
            assert!(px <= 24, "left tile pixel {px} should decode near 16");
        }
        for &px in &[pixels[2], pixels[3], pixels[6], pixels[7]] {
            assert!(px >= 232, "right tile pixel {px} should decode near 240");
        }

        assert_eq!(
            reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(),
            &pixels[5..7]
        );
        // A non-overlapping corrupt frame must not prevent a valid crop.
        reader.encapsulated_frames[0].fragments[0].offset = u64::MAX;
        assert_eq!(
            reader.open_bytes_region(0, 2, 0, 2, 1).unwrap(),
            &pixels[2..4]
        );
        assert!(reader.open_bytes_region(0, 0, 0, 1, 1).is_err());

        reader.slide.rows.insert((0, 0), vec![(0, 1), (2, 0)]);
        assert_eq!(reader.compressed_frame_index(0, 0, 0).unwrap(), Some(1));
        assert_eq!(
            reader.open_bytes_region(0, 0, 0, 2, 1).unwrap(),
            &pixels[2..4]
        );
        reader.slide.rows.insert((0, 0), vec![(0, 1)]);
        let mut untouched = [17u8; 32];
        assert_eq!(
            reader
                .open_compressed_bytes_into(0, 1, 0, &mut untouched)
                .unwrap(),
            None
        );
        assert_eq!(untouched, [17u8; 32]);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn parse_pixel_spacing_splits_row_then_col() {
        // DicomReader.parsePixelSpacing: pixelSizeY = first, pixelSizeX = last.
        let (x, y) = parse_pixel_spacing("0.5\\0.25");
        assert_eq!(x, Some(0.25));
        assert_eq!(y, Some(0.5));
        // No separator → nothing parsed.
        assert_eq!(parse_pixel_spacing("0.5"), (None, None));
    }

    #[test]
    fn parse_image_position_splits_three_axes() {
        let (x, y, z) = parse_image_position("1.5\\2.5\\3.5");
        assert_eq!((x, y, z), (Some(1.5), Some(2.5), Some(3.5)));
        // Missing z component.
        let (x, y, z) = parse_image_position("1.5\\2.5");
        assert_eq!((x, y, z), (Some(1.5), Some(2.5), None));
        // Non-numeric component yields None for that axis only.
        let (x, y, z) = parse_image_position("abc\\2.5\\3.5");
        assert_eq!((x, y, z), (None, Some(2.5), Some(3.5)));
    }

    #[test]
    fn content_timestamp_accepts_standard_da_tm() {
        // DicomReader.getTimestamp: DateTools.formatDate(date + " " + time,
        // "yyyy.MM.dd HH:mm:ss", ".") rejects standard DA/TM (Java null); the
        // corrected fallback parses "yyyyMMdd HHmmss" without the fraction.
        let stamp = |d: &str, t: &str| {
            crate::common::date_tools::format_date(&format!("{d} {t}"), "yyyy.MM.dd HH:mm:ss", Some("."))
                .or_else(|| {
                    let t = t.split('.').next().unwrap_or(t);
                    crate::common::date_tools::format_date(&format!("{d} {t}"), "yyyyMMdd HHmmss", None)
                })
        };
        assert_eq!(stamp("20240115", "131415").as_deref(), Some("2024-01-15T13:14:15"));
        assert_eq!(stamp("20240115", "131415.500000").as_deref(), Some("2024-01-15T13:14:15"));
        assert_eq!(stamp("2024.01.15", "13:14:15.5").as_deref(), Some("2024-01-15T13:14:15.005"));
    }

    #[test]
    fn find_nested_string_reads_optical_path_description() {
        // Build an Optical Path Sequence value blob (implicit VR LE) containing a
        // single item with an Optical Path Description (0048,0107) element.
        let mut blob = Vec::new();
        // Item start (FFFE,E000) with undefined-ish defined length covering child.
        let mut child = Vec::new();
        // (0048,0107) implicit VR: 4-byte length + value "DAPI".
        child.extend_from_slice(&0x0048u16.to_le_bytes());
        child.extend_from_slice(&0x0107u16.to_le_bytes());
        child.extend_from_slice(&4u32.to_le_bytes());
        child.extend_from_slice(b"DAPI");
        blob.extend_from_slice(&0xFFFEu16.to_le_bytes());
        blob.extend_from_slice(&0xE000u16.to_le_bytes());
        blob.extend_from_slice(&(child.len() as u32).to_le_bytes());
        blob.extend_from_slice(&child);

        let got = find_nested_string(&blob, false, true, (0x0048, 0x0107));
        assert_eq!(got.as_deref(), Some("DAPI"));
        // Absent tag → None.
        assert_eq!(
            find_nested_string(&blob, false, true, (0x0048, 0x0106)),
            None
        );
    }

    #[test]
    fn parse_dicom_captures_data_fields() {
        // Minimal implicit-VR-LE dataset exercising the newly captured fields.
        fn elem(out: &mut Vec<u8>, g: u16, e: u16, v: &[u8]) {
            out.extend_from_slice(&g.to_le_bytes());
            out.extend_from_slice(&e.to_le_bytes());
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v);
        }
        let mut bytes = Vec::new();
        elem(&mut bytes, 0x0008, 0x0008, b"DERIVED\\SECONDARY\\VOLUME ");
        elem(&mut bytes, 0x0008, 0x0023, b"20240115");
        elem(&mut bytes, 0x0008, 0x0033, b"131415");
        elem(&mut bytes, 0x0018, 0x0088, b"0.75");
        elem(&mut bytes, 0x0020, 0x0032, b"1.5\\2.5\\3.5");
        elem(&mut bytes, 0x0028, 0x0030, b"0.5\\0.25");
        elem(&mut bytes, 0x0028, 0x0002, &1u16.to_le_bytes());
        elem(&mut bytes, 0x0028, 0x0010, &2u16.to_le_bytes());
        elem(&mut bytes, 0x0028, 0x0011, &2u16.to_le_bytes());
        elem(&mut bytes, 0x0028, 0x0100, &8u16.to_le_bytes());
        elem(&mut bytes, 0x0028, 0x0101, &8u16.to_le_bytes());
        elem(&mut bytes, 0x0028, 0x0103, &0u16.to_le_bytes());
        elem(&mut bytes, 0x7FE0, 0x0010, &[1, 2, 3, 4]);

        let dir = std::env::temp_dir().join(format!("bf_dicom_fields_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fields.dcm");
        std::fs::write(&path, &bytes).unwrap();

        let attrs = parse_dicom(&path).unwrap();
        assert_eq!(
            attrs.image_type.as_deref(),
            Some("DERIVED\\SECONDARY\\VOLUME")
        );
        assert_eq!(attrs.content_date.as_deref(), Some("20240115"));
        assert_eq!(attrs.content_time.as_deref(), Some("131415"));
        assert_eq!(attrs.pixel_size_x, Some(0.25));
        assert_eq!(attrs.pixel_size_y, Some(0.5));
        assert_eq!(attrs.pixel_size_z, Some(0.75));
        assert_eq!(attrs.position_x, vec![Some(1.5)]);
        assert_eq!(attrs.position_y, vec![Some(2.5)]);
        assert_eq!(attrs.position_z, vec![Some(3.5)]);

        // DicomReader.java:1118-1134: Image Position (Patient) is in millimetres.
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let plane = &ome.images[0].planes[0];
        assert_eq!(plane.position_x, Some(1.5));
        assert_eq!(plane.position_x_unit.as_deref(), Some("mm"));
        assert_eq!(plane.position_z_unit.as_deref(), Some("mm"));
        // DicomReader.getPixelSize*: FormatTools.getPhysicalSize*(v, UNITS.MILLIMETER),
        // so Pixel Spacing stays in millimetres (not micrometres).
        let image = &ome.images[0];
        assert_eq!(image.physical_size_x, Some(0.25));
        assert_eq!(image.physical_size_x_unit.as_deref(), Some("mm"));
        assert_eq!(image.physical_size_y_unit.as_deref(), Some("mm"));
        assert_eq!(image.physical_size_z_unit.as_deref(), Some("mm"));

        let _ = std::fs::remove_file(&path);

        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn dicom_grouping_rejects_specimen_mismatch() {
        let original = DicomGroupKey {
            date: Some("20240115".into()),
            time: Some("120000".into()),
            instance: Some(1),
            series: 7,
            instance_uid: Some("1.2.3.4.5.1".into()),
            specimen: Some("block-A".into()),
            ..Default::default()
        };
        let candidate = DicomGroupKey {
            time: Some("120030".into()),
            instance: Some(2),
            instance_uid: Some("1.2.3.4.5.2".into()),
            specimen: Some("block-B".into()),
            ..original.clone()
        };

        assert_eq!(grouped_series(&original, &candidate), None);
    }

    #[test]
    fn dicom_wsi_grouping_allows_matching_study_time_beyond_acquisition_window() {
        let original = DicomGroupKey {
            date: Some("20240115".into()),
            time: Some("120000".into()),
            study_time: Some("090000".into()),
            instance: Some(1),
            series: 7,
            instance_uid: Some("1.2.3.4.5.1".into()),
            specimen: Some("block-A".into()),
            is_wsi: true,
            ..Default::default()
        };
        let candidate = DicomGroupKey {
            time: Some("130000".into()),
            study_time: Some("090000".into()),
            instance: Some(2),
            instance_uid: Some("1.2.3.4.5.2".into()),
            ..original.clone()
        };

        assert_eq!(grouped_series(&original, &candidate), Some(7));
    }

    #[test]
    fn dicom_name_detection_matches_java_sufficient_suffixes() {
        let reader = DicomReader::new();

        for name in [
            "scan.dcm",
            "scan.dicom",
            "scan.dic",
            "scan.j2ki",
            "scan.j2kr",
        ] {
            assert!(reader.is_this_type_by_name(Path::new(name)), "{name}");
        }

        for name in ["scan.jp2", "scan.raw", "scan.ima"] {
            assert!(!reader.is_this_type_by_name(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn dicom_rle_ignores_even_length_segment_padding() {
        // PS3.5 G.3 pads odd-length segments with one zero byte. Java's
        // PackbitsCodec stops at maxBytes and never reads that padding.
        let mut data = rle_header(&[64, 68]);
        data.extend_from_slice(&[1, 0x01, 0x03, 0]);
        data.extend_from_slice(&[1, 0x02, 0x04, 0]);
        assert_eq!(
            decode_dicom_rle(&data, 1, 2, 1, 2).unwrap(),
            vec![0x02, 0x01, 0x04, 0x03]
        );
        let mut short = rle_header(&[64]);
        short.extend_from_slice(&[0, 7]);
        assert!(decode_dicom_rle(&short, 2, 1, 1, 1).is_err());
    }

    fn native_dicom_file(
        name: &str,
        tags: &[(u16, u16, [u8; 2], Vec<u8>)],
        pixels: &[u8],
    ) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bf_dicom_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.dcm"));
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        for (group, element, vr, value) in tags {
            elem_explicit(&mut bytes, *group, *element, vr, value);
        }
        if !pixels.is_empty() {
            elem_explicit(&mut bytes, 0x7fe0, 0x0010, b"OW", pixels);
        }
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn dicom_high_bit_selects_stored_sample_bits() {
        // BitsStored=12 with HighBit=15 keeps the samples in the top bits.
        let mut pixels = Vec::new();
        for v in [0xABC0u16, 0xFFF0, 0x0010, 0x0005] {
            pixels.extend_from_slice(&v.to_le_bytes());
        }
        let tags = |representation: u16, high: u16| {
            vec![
                (0x0002, 0x0010, *b"UI", b"1.2.840.10008.1.2.1\0".to_vec()),
                (0x0028, 0x0002, *b"US", 1u16.to_le_bytes().to_vec()),
                (0x0028, 0x0004, *b"CS", b"MONOCHROME2 ".to_vec()),
                (0x0028, 0x0010, *b"US", 1u16.to_le_bytes().to_vec()),
                (0x0028, 0x0011, *b"US", 4u16.to_le_bytes().to_vec()),
                (0x0028, 0x0100, *b"US", 16u16.to_le_bytes().to_vec()),
                (0x0028, 0x0101, *b"US", 12u16.to_le_bytes().to_vec()),
                (0x0028, 0x0102, *b"US", high.to_le_bytes().to_vec()),
                (
                    0x0028,
                    0x0103,
                    *b"US",
                    representation.to_le_bytes().to_vec(),
                ),
            ]
        };
        let words = |bytes: Vec<u8>| -> Vec<u16> {
            bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect()
        };
        let path = native_dicom_file("highbit", &tags(0, 15), &pixels);
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            words(reader.open_bytes(0).unwrap()),
            [0x0ABC, 0x0FFF, 0x0001, 0]
        );
        assert_eq!(
            words(reader.open_bytes_region(0, 1, 0, 2, 1).unwrap()),
            [0x0FFF, 0x0001]
        );
        let path = native_dicom_file("highbit_signed", &tags(1, 15), &pixels);
        reader.set_id(&path).unwrap();
        assert_eq!(
            words(reader.open_bytes(0).unwrap()),
            [0xFABC, 0xFFFF, 0x0001, 0]
        );
        // HighBit=BitsStored-1 keeps masking the low bits.
        let path = native_dicom_file("highbit_low", &tags(0, 11), &pixels);
        reader.set_id(&path).unwrap();
        assert_eq!(
            words(reader.open_bytes(0).unwrap()),
            [0x0BC0, 0x0FF0, 0x0010, 5]
        );
        reader.close().unwrap();
        for name in ["highbit", "highbit_signed", "highbit_low"] {
            let dir = std::env::temp_dir().join(format!("bf_dicom_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn dicom_planar_jpeg_rgb_matches_declared_layout() {
        let mut jpeg = Vec::new();
        let rgb: Vec<u8> = (0..64).flat_map(|_| [250u8, 128, 5]).collect();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode_image(&image::RgbImage::from_raw(8, 8, rgb).unwrap())
            .unwrap();
        let dir = std::env::temp_dir().join(format!("bf_dicom_planar_jpeg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("planar_jpeg.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(
            &mut bytes,
            0x0002,
            0x0010,
            b"UI",
            b"1.2.840.10008.1.2.4.50\0",
        );
        elem_explicit(&mut bytes, 0x0028, 0x0002, b"US", &3u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0004, b"CS", b"RGB ");
        elem_explicit(&mut bytes, 0x0028, 0x0006, b"US", &1u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0011, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0100, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0101, b"US", &8u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0103, b"US", &0u16.to_le_bytes());
        elem_encapsulated_pixel_data(&mut bytes, &[jpeg]);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().is_rgb && !reader.metadata().is_interleaved);
        let pixels = reader.open_bytes(0).unwrap();
        assert_eq!(pixels.len(), 192);
        for (channel, expected) in [250i32, 128, 5].into_iter().enumerate() {
            for &px in &pixels[channel * 64..(channel + 1) * 64] {
                assert!(
                    (i32::from(px) - expected).abs() <= 8,
                    "channel {channel}: {px}"
                );
            }
        }
        let crop = reader.open_bytes_region(0, 2, 2, 2, 2).unwrap();
        assert!(crop[..4].iter().all(|&v| v > 240) && crop[8..].iter().all(|&v| v < 16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_implicit_dataset_and_trailing_pixel_padding() {
        // The meta group declares Explicit VR Little Endian, but the dataset
        // is implicit (pydicom SC_rgb_jpeg.dcm). Pixel Data also carries
        // trailing padding (pydicom MR_small_padded.dcm).
        fn implicit(out: &mut Vec<u8>, group: u16, element: u16, value: &[u8]) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
        }
        let dir = std::env::temp_dir().join(format!("bf_dicom_implicit_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("implicit.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1\0");
        implicit(&mut bytes, 0x0028, 0x0002, &1u16.to_le_bytes());
        implicit(&mut bytes, 0x0028, 0x0004, b"MONOCHROME2 ");
        implicit(&mut bytes, 0x0028, 0x0010, &2u16.to_le_bytes());
        implicit(&mut bytes, 0x0028, 0x0011, &2u16.to_le_bytes());
        implicit(&mut bytes, 0x0028, 0x0100, &8u16.to_le_bytes());
        implicit(&mut bytes, 0x0028, 0x0101, &8u16.to_le_bytes());
        implicit(&mut bytes, 0x0028, 0x0103, &0u16.to_le_bytes());
        implicit(&mut bytes, 0x7fe0, 0x0010, &[1, 2, 3, 4, 0, 0, 0, 0]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_undefined_length_sequences_keep_channels_and_spacing() {
        fn tag(out: &mut Vec<u8>, group: u16, element: u16, length: u32) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(&length.to_le_bytes());
        }
        fn sequence(out: &mut Vec<u8>, group: u16, element: u16) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(b"SQ\0\0");
            out.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        let mut tags = Vec::new();
        // Two undefined-length optical path items, each starting with an
        // undefined-length code sequence before the identifier.
        sequence(&mut tags, 0x0048, 0x0105);
        for (id, name) in [(b"1 ", b"DAPI"), (b"2 ", b"FITC")] {
            tag(&mut tags, 0xfffe, 0xe000, u32::MAX);
            sequence(&mut tags, 0x0022, 0x0016);
            tag(&mut tags, 0xfffe, 0xe000, u32::MAX);
            elem_explicit(&mut tags, 0x0008, 0x0100, b"SH", b"111741");
            tag(&mut tags, 0xfffe, 0xe00d, 0);
            tag(&mut tags, 0xfffe, 0xe0dd, 0);
            elem_explicit(&mut tags, 0x0048, 0x0106, b"SH", id);
            elem_explicit(&mut tags, 0x0048, 0x0107, b"ST", name);
            tag(&mut tags, 0xfffe, 0xe00d, 0);
        }
        tag(&mut tags, 0xfffe, 0xe0dd, 0);
        sequence(&mut tags, 0x5200, 0x9229);
        tag(&mut tags, 0xfffe, 0xe000, u32::MAX);
        sequence(&mut tags, 0x0028, 0x9110);
        tag(&mut tags, 0xfffe, 0xe000, u32::MAX);
        elem_explicit(&mut tags, 0x0028, 0x0030, b"DS", b"0.25\\0.5");
        tag(&mut tags, 0xfffe, 0xe00d, 0);
        tag(&mut tags, 0xfffe, 0xe0dd, 0);
        tag(&mut tags, 0xfffe, 0xe00d, 0);
        tag(&mut tags, 0xfffe, 0xe0dd, 0);

        let dir = std::env::temp_dir().join(format!("bf_dicom_undef_sq_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("undef.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &1u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0011, b"US", &2u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0100, b"US", &8u16.to_le_bytes());
        bytes.extend_from_slice(&tags);
        elem_explicit(&mut bytes, 0x7fe0, 0x0010, b"OB", &[7, 9]);
        std::fs::write(&path, bytes).unwrap();

        let attrs = parse_dicom(&path).unwrap();
        assert_eq!(attrs.channel_names, ["DAPI", "FITC"]);
        assert_eq!(attrs.optical_ids, ["1", "2"]);
        assert_eq!(
            (attrs.pixel_size_x, attrs.pixel_size_y),
            (Some(0.5), Some(0.25))
        );
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [7, 9]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_undefined_length_sequence_item_past_eof_is_rejected_before_allocating() {
        // A kept undefined-length sequence whose item claims ~4 GiB: the
        // skip seeks past EOF, which must not size a value buffer.
        let dir = std::env::temp_dir().join(format!("bf_dicom_sq_eof_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sq_eof.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &1u16.to_le_bytes());
        for word in [0x5200u16, 0x9229] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(b"SQ\0\0");
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        for word in [0xfffeu16, 0xe000] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(&0xffff_ff00u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        std::fs::write(&path, bytes).unwrap();

        let err = parse_dicom(&path).err().expect("item past EOF");
        assert!(matches!(err, BioFormatsError::InvalidData(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_deeply_nested_undefined_items_fail_without_exhausting_the_stack() {
        // 100,000 nested undefined-length items take 800 KB of input; an
        // unbounded skip aborted the process with a stack overflow.
        let dir = std::env::temp_dir().join(format!("bf_dicom_deep_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("deep.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &2u16.to_le_bytes());
        for word in [0x0009u16, 0x1010] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.extend_from_slice(b"SQ\0\0");
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        for _ in 0..100_000 {
            bytes.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 0xff, 0xff, 0xff, 0xff]);
        }
        std::fs::write(&path, bytes).unwrap();

        let err = parse_dicom(&path).err().expect("nesting limit");
        assert!(matches!(err, BioFormatsError::InvalidData(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn slice_file(path: &Path, instance: u32, slice_location: &str, width: u16, value: u8) {
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(
            &mut bytes,
            8,
            0x18,
            b"UI",
            format!("1.2.3.{instance}\0").as_bytes(),
        );
        elem_explicit(&mut bytes, 8, 0x22, b"DA", b"20261221");
        elem_explicit(&mut bytes, 8, 0x32, b"TM", b"101010");
        elem_explicit(&mut bytes, 0x20, 0x11, b"IS", b"1 ");
        elem_explicit(
            &mut bytes,
            0x20,
            0x13,
            b"IS",
            format!("{instance} ").as_bytes(),
        );
        if !slice_location.is_empty() {
            elem_explicit(&mut bytes, 0x20, 0x1041, b"DS", slice_location.as_bytes());
        }
        elem_explicit(&mut bytes, 0x28, 4, b"CS", b"MONOCHROME2 ");
        for (tag, v) in [
            (2, 1),
            (0x10, 2),
            (0x11, width),
            (0x100, 8),
            (0x101, 8),
            (0x103, 0),
        ] {
            elem_explicit(&mut bytes, 0x28, tag, b"US", &v.to_le_bytes());
        }
        elem_explicit(
            &mut bytes,
            0x7fe0,
            0x10,
            b"OB",
            &vec![value; 2 * width as usize],
        );
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn dicom_grouped_planes_follow_slice_location_like_java() {
        // Java DicomFileInfo.compareTo sorts single-frame files by
        // SliceLocation (zero when absent) before instance order. Java read
        // equivalent 32 x 32 files as 3, 1, 2, 4. The 3-wide file keeps its
        // own series, first because compareTo sorts wider images first.
        let dir = std::env::temp_dir().join(format!("bf_dicom_sliceloc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (i, (instance, location, width)) in [
            (1, "", 2),
            (2, "5 ", 2),
            (3, "-4", 2),
            (4, "5 ", 2),
            (5, "1 ", 3),
        ]
        .into_iter()
        .enumerate()
        {
            slice_file(
                &dir.join(format!("{i}.dcm")),
                instance,
                location,
                width,
                i as u8 + 1,
            );
        }
        let mut reader = DicomReader::new();
        reader.set_id(&dir.join("0.dcm")).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.metadata().size_x, 3);
        reader.set_series(1).unwrap();
        let planes = (0..4)
            .map(|p| reader.open_bytes(p).unwrap()[0])
            .collect::<Vec<_>>();
        assert_eq!(planes, [3, 1, 2, 4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicomdir_exposes_each_referenced_series() {
        // Java lists IMAGE records under the preceding SERIES record's
        // number: series 1 (two files) and series 2 (one file).
        let dir = std::env::temp_dir().join(format!("bf_dicomdir_series_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("A")).unwrap();
        std::fs::create_dir_all(dir.join("B")).unwrap();
        slice_file(&dir.join("A").join("I1"), 1, "", 2, 11);
        slice_file(&dir.join("A").join("I2"), 2, "", 2, 12);
        slice_file(&dir.join("B").join("I1"), 1, "", 3, 21);
        let item = |content: Vec<u8>| {
            let mut v = vec![0xfe, 0xff, 0x00, 0xe0];
            v.extend_from_slice(&(content.len() as u32).to_le_bytes());
            v.extend(content);
            v
        };
        let record = |kind: &[u8], tag: (u16, u16, &[u8; 2]), value: &[u8]| {
            let mut v = Vec::new();
            elem_explicit(&mut v, 4, 0x1430, b"CS", kind);
            elem_explicit(&mut v, tag.0, tag.1, tag.2, value);
            item(v)
        };
        let mut records = Vec::new();
        records.extend(record(b"SERIES", (0x20, 0x11, b"IS"), b"1 "));
        records.extend(record(b"IMAGE ", (4, 0x1500, b"CS"), b"A\\I1"));
        records.extend(record(b"IMAGE ", (4, 0x1500, b"CS"), b"A\\I2"));
        records.extend(record(b"SERIES", (0x20, 0x11, b"IS"), b"2 "));
        records.extend(record(b"IMAGE ", (4, 0x1500, b"CS"), b"B\\I1"));
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 4, 0x1220, b"SQ", &records);
        std::fs::write(dir.join("DICOMDIR"), bytes).unwrap();

        let mut reader = DicomReader::new();
        reader.set_id(&dir.join("DICOMDIR")).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), [12; 4]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [21; 6]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicomdir_single_series_layouts_follow_java_size_order() {
        // DicomFileInfo.compareTo sorts one DICOMDIR series by size, largest
        // first, before splitting layouts into series (WSI DICOMDIRs list the
        // thumbnail between pyramid levels).
        let dir = std::env::temp_dir().join(format!("bf_dicomdir_order_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        slice_file(&dir.join("I1"), 1, "", 2, 12);
        slice_file(&dir.join("I2"), 2, "", 4, 14);
        slice_file(&dir.join("I3"), 3, "", 3, 13);
        let mut records = Vec::new();
        for (kind, tag, value) in [
            (&b"SERIES"[..], (0x20, 0x11, b"IS"), &b"1 "[..]),
            (b"IMAGE ", (4, 0x1500, b"CS"), b"I1"),
            (b"IMAGE ", (4, 0x1500, b"CS"), b"I2"),
            (b"IMAGE ", (4, 0x1500, b"CS"), b"I3"),
        ] {
            let mut v = Vec::new();
            elem_explicit(&mut v, 4, 0x1430, b"CS", kind);
            elem_explicit(&mut v, tag.0, tag.1, tag.2, value);
            records.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
            records.extend_from_slice(&(v.len() as u32).to_le_bytes());
            records.extend(v);
        }
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 4, 0x1220, b"SQ", &records);
        std::fs::write(dir.join("DICOMDIR"), bytes).unwrap();

        let mut reader = DicomReader::new();
        reader.set_id(&dir.join("DICOMDIR")).unwrap();
        assert_eq!(reader.series_count(), 3);
        for (series, width) in [(0, 4), (1, 3), (2, 2)] {
            reader.set_series(series).unwrap();
            assert_eq!(reader.metadata().size_x, width, "series {series}");
            assert_eq!(reader.open_bytes(0).unwrap()[0], 10 + width as u8);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_jpeg2000_unsigned_codestream_with_signed_representation() {
        // pydicom J2K_pixelrep_mismatch.dcm: 13 stored bits encoded as an
        // unsigned codestream while PixelRepresentation is 1.
        let values: [i16; 4] = [-2000, -1, 0, 4095];
        let raw: Vec<u8> = values
            .iter()
            .flat_map(|&v| ((v as u16) & 0x1fff).to_le_bytes())
            .collect();
        let j2k = crate::common::codec::encode_jpeg2000(&raw, 2, 2, 1, 13, false).unwrap();
        let dir = std::env::temp_dir().join(format!("bf_dicom_j2k_sign_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("j2k.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(
            &mut bytes,
            0x0002,
            0x0010,
            b"UI",
            b"1.2.840.10008.1.2.4.90\0",
        );
        elem_explicit(&mut bytes, 0x0028, 0x0002, b"US", &1u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0004, b"CS", b"MONOCHROME2 ");
        elem_explicit(&mut bytes, 0x0028, 0x0010, b"US", &2u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0011, b"US", &2u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0100, b"US", &16u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0101, b"US", &13u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0102, b"US", &12u16.to_le_bytes());
        elem_explicit(&mut bytes, 0x0028, 0x0103, b"US", &1u16.to_le_bytes());
        elem_encapsulated_pixel_data(&mut bytes, &[j2k]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let got: Vec<i16> = reader
            .open_bytes(0)
            .unwrap()
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(got, values);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_wsi_concatenation_places_parts_by_frame_offset() {
        // Two TILED_FULL parts of one 4 x 2 matrix with 2 x 2 tiles.
        let dir = std::env::temp_dir().join(format!("bf_dicom_concat_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = [dir.join("a.dcm"), dir.join("b.dcm")];
        for (i, path) in paths.iter().enumerate() {
            let mut bytes = vec![0u8; 128];
            bytes.extend_from_slice(b"DICM");
            elem_explicit(&mut bytes, 2, 0x10, b"UI", b"1.2.840.10008.1.2.1\0");
            elem_explicit(&mut bytes, 8, 0x22, b"DA", b"20261220");
            elem_explicit(&mut bytes, 8, 0x32, b"TM", b"131415");
            elem_explicit(&mut bytes, 0x20, 0x0e, b"UI", b"1.2.3.4\0");
            elem_explicit(&mut bytes, 0x20, 0x13, b"IS", b"1 ");
            elem_explicit(&mut bytes, 0x20, 0x9161, b"UI", b"1.2.3.5\0");
            elem_explicit(&mut bytes, 0x20, 0x9228, b"UL", &(i as u32).to_le_bytes());
            elem_explicit(&mut bytes, 0x28, 8, b"IS", b"1 ");
            for (element, value) in [(0x10, 2u16), (0x11, 2), (2, 1), (0x100, 8), (0x101, 8)] {
                elem_explicit(&mut bytes, 0x28, element, b"US", &value.to_le_bytes());
            }
            elem_explicit(&mut bytes, 0x48, 6, b"UL", &4u32.to_le_bytes());
            elem_explicit(&mut bytes, 0x48, 7, b"UL", &2u32.to_le_bytes());
            elem_explicit(&mut bytes, 0x7fe0, 0x10, b"OB", &[10 * (i as u8 + 1); 4]);
            std::fs::write(path, bytes).unwrap();
        }
        for path in &paths {
            let mut reader = DicomReader::new();
            reader.set_id(path).unwrap();
            let meta = reader.metadata();
            assert_eq!((meta.size_x, meta.size_y, meta.image_count), (4, 2, 1));
            assert_eq!(
                reader.open_bytes(0).unwrap(),
                [10, 10, 20, 20, 10, 10, 20, 20]
            );
            assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [10, 20]);
            assert_eq!(
                reader.open_compressed_bytes(0, 1, 0).unwrap().unwrap(),
                [20; 4]
            );
            assert_eq!(
                reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
                [10; 4]
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_segmented_and_offset_palettes_map_pixel_values() {
        let words = |v: &[u16]| v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        let descriptor = |entries: u16, first: u16| words(&[entries, first, 16]);
        // Discrete 10,20,30; linear to 50 over two entries; indirect replay
        // of the first segment (gdcm-US-ALOKA-16.dcm uses such tables).
        let segmented = words(&[0, 3, 10, 20, 30, 1, 2, 50, 2, 1, 0, 0]);
        let tags = vec![
            (0x0002, 0x0010, *b"UI", b"1.2.840.10008.1.2.1\0".to_vec()),
            (0x0028, 0x0002, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0004, *b"CS", b"PALETTE COLOR ".to_vec()),
            (0x0028, 0x0010, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0011, *b"US", 2u16.to_le_bytes().to_vec()),
            (0x0028, 0x0100, *b"US", 8u16.to_le_bytes().to_vec()),
            (0x0028, 0x0101, *b"US", 8u16.to_le_bytes().to_vec()),
            (0x0028, 0x0103, *b"US", 0u16.to_le_bytes().to_vec()),
            (0x0028, 0x1101, *b"US", descriptor(8, 0)),
            (0x0028, 0x1102, *b"US", descriptor(8, 0)),
            (0x0028, 0x1103, *b"US", descriptor(2, 3)),
            (0x0028, 0x1203, *b"OW", words(&[7, 9])),
            (0x0028, 0x1221, *b"OW", segmented.clone()),
            (0x0028, 0x1222, *b"OW", segmented),
        ];
        let path = native_dicom_file("segmented_palette", &tags, &[0, 4]);
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let lut = reader.metadata().lookup_table.clone().unwrap();
        assert_eq!(lut.red, [10, 20, 30, 40, 50, 10, 20, 30]);
        assert_eq!(lut.green, lut.red);
        // FirstMapped=3: values 0..=3 map to the first entry.
        assert_eq!(lut.blue, [7, 7, 7, 7, 9]);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 4]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dicom_undefined_length_un_holds_implicit_vr_items() {
        // PS3.5 6.2.2: UN with undefined length is encoded as an Implicit VR
        // Little Endian sequence, even in an explicit-VR dataset.
        let dir = std::env::temp_dir().join(format!("bf_dicom_un_seq_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("un.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.1\0");
        elem_explicit(&mut bytes, 0x0009, 0x0010, b"LO", b"PRIVATE ");
        bytes.extend_from_slice(&[
            0x09, 0, 0x01, 0x10, b'U', b'N', 0, 0, 0xff, 0xff, 0xff, 0xff,
        ]);
        bytes.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 0xff, 0xff, 0xff, 0xff]);
        // Implicit VR element (0008,0100) length 4.
        bytes.extend_from_slice(&[0x08, 0, 0x00, 0x01, 4, 0, 0, 0]);
        bytes.extend_from_slice(b"ABCD");
        bytes.extend_from_slice(&[0xfe, 0xff, 0x0d, 0xe0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        for (element, vr, value) in [
            (0x0002u16, b"US", 1u16.to_le_bytes().to_vec()),
            (0x0004, b"CS", b"MONOCHROME2 ".to_vec()),
            (0x0010, b"US", 1u16.to_le_bytes().to_vec()),
            (0x0011, b"US", 2u16.to_le_bytes().to_vec()),
            (0x0100, b"US", 8u16.to_le_bytes().to_vec()),
            (0x0101, b"US", 8u16.to_le_bytes().to_vec()),
            (0x0103, b"US", 0u16.to_le_bytes().to_vec()),
        ] {
            elem_explicit(&mut bytes, 0x0028, element, vr, &value);
        }
        elem_explicit(&mut bytes, 0x7fe0, 0x0010, b"OB", &[7, 9]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), [7, 9]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dicom_original_metadata_uses_java_keys() {
        let tags = vec![
            (0x0002, 0x0010, *b"UI", b"1.2.840.10008.1.2.1\0".to_vec()),
            (0x0008, 0x103e, *b"LO", b"  Series A ".to_vec()),
            (0x0009, 0x1001, *b"LO", b"private".to_vec()),
            (0x0028, 0x0002, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0004, *b"CS", b"MONOCHROME2 ".to_vec()),
            (0x0028, 0x0010, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0011, *b"US", 2u16.to_le_bytes().to_vec()),
            (0x0028, 0x0100, *b"US", 8u16.to_le_bytes().to_vec()),
            (0x0028, 0x0101, *b"US", 8u16.to_le_bytes().to_vec()),
            (0x0028, 0x0103, *b"US", 0u16.to_le_bytes().to_vec()),
        ];
        let path = native_dicom_file("java_keys", &tags, &[1, 2]);
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let meta = &reader.metadata().series_metadata;
        let get = |key: &str| match meta.get(key) {
            Some(MetadataValue::String(v)) => v.clone(),
            other => panic!("{key}: {other:?}"),
        };
        // DicomAttribute.formatTag (lower-case hex) + dictionary description.
        assert_eq!(get("0002,0010 Transfer Syntax UID"), "1.2.840.10008.1.2.1");
        assert_eq!(get("0008,103e Series Description"), "Series A");
        assert_eq!(get("0009,1001"), "private");
        assert_eq!(get("0028,0011 Columns"), "2");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dicom_unsigned_palette_first_mapped_above_32767() {
        let words = |v: &[u16]| v.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
        let mut tags = vec![
            (0x0002, 0x0010, *b"UI", b"1.2.840.10008.1.2.1\0".to_vec()),
            (0x0028, 0x0002, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0004, *b"CS", b"PALETTE COLOR ".to_vec()),
            (0x0028, 0x0010, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0011, *b"US", 1u16.to_le_bytes().to_vec()),
            (0x0028, 0x0100, *b"US", 16u16.to_le_bytes().to_vec()),
            (0x0028, 0x0101, *b"US", 16u16.to_le_bytes().to_vec()),
            (0x0028, 0x0103, *b"US", 0u16.to_le_bytes().to_vec()),
        ];
        for element in 0x1101..=0x1103 {
            tags.push((0x0028, element, *b"US", words(&[2, 40_000, 16])));
        }
        for element in 0x1201..=0x1203 {
            tags.push((0x0028, element, *b"OW", words(&[7, 9])));
        }
        let path = native_dicom_file("palette_first_mapped_unsigned", &tags, &[0x41, 0x9c]);
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        let lut = reader.metadata().lookup_table.clone().unwrap();
        // FirstMapped is US for unsigned data: 40000 maps to the first entry.
        assert_eq!(lut.red.len(), 40_002);
        assert_eq!((lut.red[0], lut.red[40_000], lut.red[40_001]), (7, 7, 9));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dicom_big_endian_ow_bytes_are_swapped_within_words() {
        // pydicom SC_rgb_small_odd_big_endian.dcm and OBXXXX1A_expb.dcm store
        // 8-bit samples as OW in Explicit VR Big Endian.
        fn be(out: &mut Vec<u8>, group: u16, element: u16, vr: &[u8; 2], value: &[u8]) {
            out.extend_from_slice(&group.to_be_bytes());
            out.extend_from_slice(&element.to_be_bytes());
            out.extend_from_slice(vr);
            if vr_has_long_length(vr) {
                out.extend_from_slice(&[0, 0]);
                out.extend_from_slice(&(value.len() as u32).to_be_bytes());
            } else {
                out.extend_from_slice(&(value.len() as u16).to_be_bytes());
            }
            out.extend_from_slice(value);
        }
        let dir = std::env::temp_dir().join(format!("bf_dicom_be_ow_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("be.dcm");
        let mut bytes = vec![0u8; 128];
        bytes.extend_from_slice(b"DICM");
        elem_explicit(&mut bytes, 0x0002, 0x0010, b"UI", b"1.2.840.10008.1.2.2\0");
        be(&mut bytes, 0x0028, 0x0002, b"US", &1u16.to_be_bytes());
        be(&mut bytes, 0x0028, 0x0004, b"CS", b"MONOCHROME2 ");
        be(&mut bytes, 0x0028, 0x0008, b"IS", b"2 ");
        be(&mut bytes, 0x0028, 0x0010, b"US", &1u16.to_be_bytes());
        be(&mut bytes, 0x0028, 0x0011, b"US", &3u16.to_be_bytes());
        be(&mut bytes, 0x0028, 0x0100, b"US", &8u16.to_be_bytes());
        be(&mut bytes, 0x0028, 0x0101, b"US", &8u16.to_be_bytes());
        be(&mut bytes, 0x0028, 0x0103, b"US", &0u16.to_be_bytes());
        be(&mut bytes, 0x7fe0, 0x0010, b"OW", &[2, 1, 4, 3, 6, 5]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = DicomReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3]);
        assert_eq!(reader.open_bytes(1).unwrap(), [4, 5, 6]);
        assert_eq!(reader.open_bytes_region(1, 1, 0, 2, 1).unwrap(), [5, 6]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_transfer_syntax_uses_complete_uids() {
        for suffix in ["4.80", "4.100", "4.900", "50"] {
            assert_eq!(
                classify_transfer_syntax(&format!("1.2.840.10008.1.2.{suffix}")),
                EncapsulatedSyntax::Unknown
            );
        }
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.1.99"),
            EncapsulatedSyntax::Deflate
        );
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.4.90"),
            EncapsulatedSyntax::Jpeg2000
        );
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.4.50"),
            EncapsulatedSyntax::Jpeg
        );
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.4.70"),
            EncapsulatedSyntax::Jpeg
        );
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.5"),
            EncapsulatedSyntax::Rle
        );
        assert_eq!(
            classify_transfer_syntax("1.2.840.10008.1.2.1"),
            EncapsulatedSyntax::Unknown
        );
    }
}
