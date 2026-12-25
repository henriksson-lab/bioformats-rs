//! Adobe Photoshop PSD/PSB format reader.
//!
//! Supports PSD (version 1) and PSB Large Document (version 2) files.
//! Returns the merged composite image data.

use crate::common::io::InputFile as File;
use byteorder::{BigEndian, ReadBytesExt};
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

const PSD_RESOURCE_TEXT_MAX: usize = 4096;
const PSD_ALPHA_CHANNEL_NAMES_MAX: usize = 256;
// Pascal names use one length byte and at most 255 text bytes. One more
// byte is enough to detect a first name beyond the record limit.
const PSD_ALPHA_CHANNEL_BYTES_MAX: usize = PSD_ALPHA_CHANNEL_NAMES_MAX * 256 + 1;
const PSD_DISPLAY_INFO_RECORD_BYTES: usize = 14;
const PSD_DISPLAY_INFO_MAX_RECORDS: usize = 64;
const PSD_XMP_MAX_BYTES: usize = 65_536;
const PSD_XMP_MAX_SCALARS: usize = 128;
const PSD_XMP_MAX_DEPTH: usize = 16;
const PSD_XMP_MAX_VALUE_CHARS: usize = 1024;

pub struct PsdReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixels: Option<Composite>,
    cmyk: bool,
    level: MetadataLevel,
}

// Raw and PackBits composites support random access by channel and row.
// ZIP is a single zlib stream shared by every channel.
enum Composite {
    Raw {
        // Absolute seeks between cropped rows would discard buffered read-ahead.
        file: File,
        start: u64,
    },
    PackBits {
        file: BufReader<File>,
        offsets: Vec<u64>,
    },
    Zip(Vec<u8>),
}

impl PsdReader {
    pub fn new() -> Self {
        PsdReader {
            path: None,
            meta: None,
            pixels: None,
            cmyk: false,
            level: MetadataLevel::All,
        }
    }
}

impl Default for PsdReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate the entire PackBits row, appending only the requested byte range.
/// A crop may start or end in the middle of either kind of run.
fn decode_packbits(
    src: &[u8],
    expected_bytes: usize,
    range: std::ops::Range<usize>,
    out: &mut Vec<u8>,
) -> Result<()> {
    decode_packbits_ranges(src, expected_bytes, std::iter::once(range), out)
}

/// Append sorted, nonoverlapping byte windows in a single pass. Keep the
/// active window across runs, including runs splitting a multibyte sample.
fn decode_packbits_ranges(
    src: &[u8],
    expected_bytes: usize,
    mut ranges: impl Iterator<Item = std::ops::Range<usize>>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut active = ranges.next();
    let mut src = src;
    let mut pos = 0usize;
    while let Some((&control, tail)) = src.split_first() {
        src = tail;
        if control == 128 {
            continue;
        }
        let literal = control < 128;
        let count = if literal {
            1 + control as usize
        } else {
            257 - control as usize
        };
        let encoded = if literal { count } else { 1 };
        if encoded > src.len() {
            return Err(BioFormatsError::InvalidData(
                "PSD PackBits row is truncated".into(),
            ));
        }
        if count > expected_bytes - pos {
            return Err(BioFormatsError::InvalidData(
                "PSD PackBits run exceeds row".into(),
            ));
        }
        while let Some(range) = &active {
            if range.start >= pos + count {
                break;
            }
            let start = range.start.max(pos);
            let end = range.end.min(pos + count);
            if literal {
                out.extend_from_slice(&src[start - pos..end - pos]);
            } else {
                out.resize(out.len() + (end - start), src[0]);
            }
            if range.end > pos + count {
                break;
            }
            active = ranges.next();
        }
        pos += count;
        src = &src[encoded..];
    }
    if pos < expected_bytes {
        return Err(BioFormatsError::InvalidData(
            "PSD PackBits row is shorter than expected".into(),
        ));
    }
    Ok(())
}

fn pixel_type_from_depth(depth: u16) -> Result<PixelType> {
    match depth {
        8 => Ok(PixelType::Uint8),
        16 => Ok(PixelType::Uint16),
        32 => Ok(PixelType::Float32),
        64 => Ok(PixelType::Float64),
        _ => Err(BioFormatsError::UnsupportedFormat(format!(
            "PSD unsupported bit depth {depth}"
        ))),
    }
}

fn psd_color_mode_name(mode: u16) -> &'static str {
    match mode {
        0 => "Bitmap",
        1 => "Grayscale",
        2 => "Indexed",
        3 => "RGB",
        4 => "CMYK",
        7 => "Multichannel",
        8 => "Duotone",
        9 => "Lab",
        _ => "Unknown",
    }
}

fn psd_resource_name(id: u16) -> &'static str {
    match id {
        1005 => "ResolutionInfo",
        1006 => "AlphaChannelNames",
        1007 => "DisplayInfo",
        1011 => "PrintFlags",
        1034 => "CopyrightFlag",
        1035 => "Url",
        1037 => "GlobalAngle",
        1039 => "ICCProfile",
        1057 => "VersionInfo",
        1060 => "XmpMetadata",
        1064 => "PixelAspectRatio",
        1065 => "LayerComps",
        2999 => "ClippingPathName",
        7000 => "ImageReadyVariables",
        7001 => "ImageReadyDataSets",
        10000 => "PrintFlagsInformation",
        _ => "Unknown",
    }
}

fn psd_clean_resource_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > PSD_RESOURCE_TEXT_MAX {
        return None;
    }
    let text = String::from_utf8_lossy(bytes)
        .chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect::<String>();
    let cleaned = text.trim().to_string();
    if cleaned.is_empty()
        || cleaned
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t')
    {
        None
    } else {
        Some(cleaned)
    }
}

fn psd_read_be_u32(payload: &[u8], offset: &mut usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes = payload.get(*offset..end)?;
    *offset = end;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn psd_read_be_u16(payload: &[u8], offset: &mut usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes = payload.get(*offset..end)?;
    *offset = end;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn psd_read_unicode_string(payload: &[u8], offset: &mut usize) -> Option<String> {
    let length = psd_read_be_u32(payload, offset)? as usize;
    if length > 1024 {
        return None;
    }
    let byte_len = length.checked_mul(2)?;
    let end = offset.checked_add(byte_len)?;
    let bytes = payload.get(*offset..end)?;
    *offset = end;

    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    String::from_utf16(&units).ok()
}

fn decode_psd_display_info(
    payload: &[u8],
    declared_size: usize,
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    let available_records = declared_size / PSD_DISPLAY_INFO_RECORD_BYTES;
    let record_count = available_records.min(PSD_DISPLAY_INFO_MAX_RECORDS);
    metadata.insert(
        "psd.image_resource.1007.display_info_count".into(),
        crate::common::metadata::MetadataValue::Int(record_count as i64),
    );

    let mut offset = 0usize;
    for index in 0..record_count {
        let Some(color_space) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(color0) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(color1) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(color2) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(color3) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(opacity) = psd_read_be_u16(payload, &mut offset) else {
            break;
        };
        let Some(&kind) = payload.get(offset) else {
            break;
        };
        offset += 2; // kind byte plus reserved padding byte

        let prefix = format!("psd.image_resource.1007.display_info.{index}");
        metadata.insert(
            format!("{prefix}.color_space"),
            crate::common::metadata::MetadataValue::Int(color_space as i64),
        );
        metadata.insert(
            format!("{prefix}.color_components"),
            crate::common::metadata::MetadataValue::String(format!(
                "{color0},{color1},{color2},{color3}"
            )),
        );
        metadata.insert(
            format!("{prefix}.opacity"),
            crate::common::metadata::MetadataValue::Int(opacity as i64),
        );
        metadata.insert(
            format!("{prefix}.kind"),
            crate::common::metadata::MetadataValue::Int(kind as i64),
        );
    }

    let trailing = declared_size % PSD_DISPLAY_INFO_RECORD_BYTES;
    if trailing != 0 {
        metadata.insert(
            "psd.image_resource.1007.parse_status".into(),
            crate::common::metadata::MetadataValue::String(format!("trailing_{trailing}_bytes")),
        );
    } else if available_records > PSD_DISPLAY_INFO_MAX_RECORDS {
        metadata.insert(
            "psd.image_resource.1007.parse_status".into(),
            crate::common::metadata::MetadataValue::String("too_many_records".into()),
        );
    }
}

fn decode_psd_print_flags(
    payload: &[u8],
    declared_size: usize,
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    const FLAG_NAMES: [&str; 9] = [
        "labels",
        "crop_marks",
        "color_bars",
        "registration_marks",
        "negative",
        "flip",
        "interpolate",
        "caption",
        "print_flags",
    ];

    for (index, name) in FLAG_NAMES.iter().enumerate() {
        let Some(&flag) = payload.get(index) else {
            metadata.insert(
                "psd.image_resource.1011.parse_status".into(),
                crate::common::metadata::MetadataValue::String("truncated".into()),
            );
            return;
        };
        metadata.insert(
            format!("psd.image_resource.1011.{name}"),
            crate::common::metadata::MetadataValue::Bool(flag != 0),
        );
    }

    if declared_size > FLAG_NAMES.len() {
        metadata.insert(
            "psd.image_resource.1011.parse_status".into(),
            crate::common::metadata::MetadataValue::String(format!(
                "trailing_{}_bytes",
                declared_size - FLAG_NAMES.len()
            )),
        );
    }
}

fn decode_psd_print_flags_information(
    payload: &[u8],
    declared_size: usize,
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    if payload.len() < 10 {
        metadata.insert(
            "psd.image_resource.10000.parse_status".into(),
            crate::common::metadata::MetadataValue::String("truncated".into()),
        );
        return;
    }

    let version = u16::from_be_bytes([payload[0], payload[1]]);
    let center_crop_marks = payload[2] != 0;
    let reserved = payload[3];
    let bleed_width = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let bleed_width_scale = u16::from_be_bytes([payload[8], payload[9]]);

    metadata.insert(
        "psd.image_resource.10000.version".into(),
        crate::common::metadata::MetadataValue::Int(version as i64),
    );
    metadata.insert(
        "psd.image_resource.10000.center_crop_marks".into(),
        crate::common::metadata::MetadataValue::Bool(center_crop_marks),
    );
    metadata.insert(
        "psd.image_resource.10000.reserved".into(),
        crate::common::metadata::MetadataValue::Int(reserved as i64),
    );
    metadata.insert(
        "psd.image_resource.10000.bleed_width".into(),
        crate::common::metadata::MetadataValue::Int(bleed_width as i64),
    );
    metadata.insert(
        "psd.image_resource.10000.bleed_width_scale".into(),
        crate::common::metadata::MetadataValue::Int(bleed_width_scale as i64),
    );

    if declared_size > 10 {
        metadata.insert(
            "psd.image_resource.10000.parse_status".into(),
            crate::common::metadata::MetadataValue::String(format!(
                "trailing_{}_bytes",
                declared_size - 10
            )),
        );
    }
}

fn decode_psd_version_info(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    let mut offset = 0usize;
    let Some(version) = psd_read_be_u32(payload, &mut offset) else {
        return;
    };
    let Some(&has_real_merged_data) = payload.get(offset) else {
        return;
    };
    offset += 1;
    let Some(writer_name) = psd_read_unicode_string(payload, &mut offset) else {
        return;
    };
    let Some(reader_name) = psd_read_unicode_string(payload, &mut offset) else {
        return;
    };
    let Some(file_version) = psd_read_be_u32(payload, &mut offset) else {
        return;
    };

    metadata.insert(
        "psd.image_resource.1057.version".into(),
        crate::common::metadata::MetadataValue::Int(version as i64),
    );
    metadata.insert(
        "psd.image_resource.1057.has_real_merged_data".into(),
        crate::common::metadata::MetadataValue::Bool(has_real_merged_data != 0),
    );
    if !writer_name.is_empty() {
        metadata.insert(
            "psd.image_resource.1057.writer_name".into(),
            crate::common::metadata::MetadataValue::String(writer_name),
        );
    }
    if !reader_name.is_empty() {
        metadata.insert(
            "psd.image_resource.1057.reader_name".into(),
            crate::common::metadata::MetadataValue::String(reader_name),
        );
    }
    metadata.insert(
        "psd.image_resource.1057.file_version".into(),
        crate::common::metadata::MetadataValue::Int(file_version as i64),
    );
}

fn decode_psd_pixel_aspect_ratio(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    if payload.len() < 12 {
        return;
    }

    let version = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let ratio = f64::from_bits(u64::from_be_bytes([
        payload[4],
        payload[5],
        payload[6],
        payload[7],
        payload[8],
        payload[9],
        payload[10],
        payload[11],
    ]));
    if !ratio.is_finite() {
        return;
    }

    metadata.insert(
        "psd.image_resource.1064.version".into(),
        crate::common::metadata::MetadataValue::Int(version as i64),
    );
    metadata.insert(
        "psd.image_resource.1064.aspect_ratio".into(),
        crate::common::metadata::MetadataValue::Float(ratio),
    );
}

fn decode_psd_resolution_info(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    if payload.len() < 16 {
        return;
    }

    let fixed_16_16 = |offset: usize| -> f64 {
        let raw = u32::from_be_bytes([
            payload[offset],
            payload[offset + 1],
            payload[offset + 2],
            payload[offset + 3],
        ]);
        raw as f64 / 65536.0
    };
    let u16_at = |offset: usize| -> i64 {
        u16::from_be_bytes([payload[offset], payload[offset + 1]]) as i64
    };

    let horizontal_resolution = fixed_16_16(0);
    let vertical_resolution = fixed_16_16(8);
    if !horizontal_resolution.is_finite() || !vertical_resolution.is_finite() {
        return;
    }

    metadata.insert(
        "psd.image_resource.1005.horizontal_resolution".into(),
        crate::common::metadata::MetadataValue::Float(horizontal_resolution),
    );
    metadata.insert(
        "psd.image_resource.1005.horizontal_resolution_unit".into(),
        crate::common::metadata::MetadataValue::Int(u16_at(4)),
    );
    metadata.insert(
        "psd.image_resource.1005.width_unit".into(),
        crate::common::metadata::MetadataValue::Int(u16_at(6)),
    );
    metadata.insert(
        "psd.image_resource.1005.vertical_resolution".into(),
        crate::common::metadata::MetadataValue::Float(vertical_resolution),
    );
    metadata.insert(
        "psd.image_resource.1005.vertical_resolution_unit".into(),
        crate::common::metadata::MetadataValue::Int(u16_at(12)),
    );
    metadata.insert(
        "psd.image_resource.1005.height_unit".into(),
        crate::common::metadata::MetadataValue::Int(u16_at(14)),
    );
}

fn decode_psd_alpha_channel_names(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    let mut offset = 0usize;
    let mut names = Vec::new();
    let mut status = "ok";
    let mut records = 0;

    while offset < payload.len() {
        // Empty and non-text names still consume a channel slot.
        if records >= PSD_ALPHA_CHANNEL_NAMES_MAX {
            status = "too_many_names";
            break;
        }
        records += 1;

        let name_len = payload[offset] as usize;
        offset += 1;
        let Some(end) = offset.checked_add(name_len) else {
            status = "truncated";
            break;
        };
        let Some(name_bytes) = payload.get(offset..end) else {
            status = "truncated";
            break;
        };
        offset = end;

        if let Some(name) = psd_clean_resource_text(name_bytes) {
            names.push(name);
        }
    }

    metadata.insert(
        "psd.image_resource.1006.alpha_channel_count".into(),
        crate::common::metadata::MetadataValue::Int(names.len() as i64),
    );
    if !names.is_empty() {
        metadata.insert(
            "psd.image_resource.1006.alpha_channel_names".into(),
            crate::common::metadata::MetadataValue::String(names.join("|")),
        );
    }
    if status != "ok" {
        metadata.insert(
            "psd.image_resource.1006.parse_status".into(),
            crate::common::metadata::MetadataValue::String(status.into()),
        );
    }
}

fn decode_psd_copyright_flag(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    let Some(&flag) = payload.first() else {
        return;
    };

    metadata.insert(
        "psd.image_resource.1034.copyrighted".into(),
        crate::common::metadata::MetadataValue::Bool(flag != 0),
    );
}

fn decode_psd_global_angle(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    if payload.len() < 4 {
        return;
    }

    let angle = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    metadata.insert(
        "psd.image_resource.1037.angle".into(),
        crate::common::metadata::MetadataValue::Int(angle as i64),
    );
}

fn decode_psd_icc_profile(
    payload: &[u8],
    size: usize,
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    metadata.insert(
        "psd.image_resource.1039.profile_bytes".into(),
        crate::common::metadata::MetadataValue::Int(size as i64),
    );
    metadata.insert(
        "psd.image_resource.1039.profile_applied".into(),
        crate::common::metadata::MetadataValue::Bool(false),
    );

    if payload.len() < 128 {
        metadata.insert(
            "psd.image_resource.1039.parse_status".into(),
            crate::common::metadata::MetadataValue::String("truncated_header".into()),
        );
        return;
    }

    let declared_size = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let version_major = payload[8];
    let version_minor = payload[9] >> 4;
    let profile_class = String::from_utf8_lossy(&payload[12..16]).to_string();
    let color_space = String::from_utf8_lossy(&payload[16..20]).to_string();
    let pcs = String::from_utf8_lossy(&payload[20..24]).to_string();
    let signature = String::from_utf8_lossy(&payload[36..40]).to_string();

    metadata.insert(
        "psd.image_resource.1039.declared_size".into(),
        crate::common::metadata::MetadataValue::Int(declared_size as i64),
    );
    metadata.insert(
        "psd.image_resource.1039.version".into(),
        crate::common::metadata::MetadataValue::String(format!("{version_major}.{version_minor}")),
    );
    metadata.insert(
        "psd.image_resource.1039.profile_class".into(),
        crate::common::metadata::MetadataValue::String(profile_class),
    );
    metadata.insert(
        "psd.image_resource.1039.color_space".into(),
        crate::common::metadata::MetadataValue::String(color_space),
    );
    metadata.insert(
        "psd.image_resource.1039.pcs".into(),
        crate::common::metadata::MetadataValue::String(pcs),
    );
    metadata.insert(
        "psd.image_resource.1039.signature".into(),
        crate::common::metadata::MetadataValue::String(signature),
    );

    if declared_size as usize != size {
        metadata.insert(
            "psd.image_resource.1039.parse_status".into(),
            crate::common::metadata::MetadataValue::String("declared_size_mismatch".into()),
        );
    }
}

fn psd_xmp_name(name: &[u8]) -> String {
    String::from_utf8_lossy(name)
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch
            } else if ch == ':' || ch == '-' || ch == '_' {
                '.'
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('.')
        .to_string()
}

fn psd_clean_xmp_text(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > PSD_XMP_MAX_BYTES {
        return None;
    }
    let text = String::from_utf8_lossy(bytes)
        .chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect::<String>();
    let cleaned = text.trim().to_string();
    if cleaned.is_empty()
        || cleaned
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t')
    {
        None
    } else {
        Some(cleaned)
    }
}

fn psd_xmp_is_container(name: &str) -> bool {
    matches!(
        name.rsplit('.').next().unwrap_or(name),
        "xmpmeta" | "RDF" | "Description" | "Alt" | "Seq" | "Bag" | "li"
    )
}

fn psd_xmp_text_key(stack: &[String]) -> Option<&str> {
    stack
        .iter()
        .rev()
        .find(|name| !psd_xmp_is_container(name.as_str()))
        .map(String::as_str)
}

fn psd_xmp_insert_scalar(
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
    key: &str,
    value: &str,
    inserted: &mut usize,
) {
    if *inserted >= PSD_XMP_MAX_SCALARS {
        return;
    }
    let value = value.trim_matches(char::from(0)).trim();
    if key.is_empty()
        || value.is_empty()
        || value.chars().count() > PSD_XMP_MAX_VALUE_CHARS
        || value
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t')
    {
        return;
    }

    metadata.insert(
        format!("psd.image_resource.1060.xmp.{key}"),
        crate::common::metadata::MetadataValue::String(value.to_string()),
    );
    *inserted += 1;
}

fn decode_psd_xmp_metadata(
    payload: &[u8],
    metadata: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    if payload.is_empty() || payload.len() > PSD_XMP_MAX_BYTES {
        return;
    }
    let Some(xml) = psd_clean_xmp_text(payload) else {
        return;
    };
    if !(xml.contains("<x:xmpmeta") || xml.contains("<rdf:RDF") || xml.contains("<xmpmeta")) {
        return;
    }

    let mut reader = quick_xml::Reader::from_str(&xml);
    reader.config_mut().trim_text(false);
    let mut stack = Vec::new();
    let mut text = String::new();
    let mut inserted = 0usize;
    let mut parse_error = false;

    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element)) => {
                if stack.len() >= PSD_XMP_MAX_DEPTH {
                    parse_error = true;
                    break;
                }
                stack.push(psd_xmp_name(element.name().as_ref()));
                text.clear();
                for attr in element.attributes().flatten() {
                    if inserted >= PSD_XMP_MAX_SCALARS {
                        break;
                    }
                    let key = psd_xmp_name(attr.key.as_ref());
                    if key.is_empty()
                        || key == "rdf.about"
                        || key == "about"
                        || key.starts_with("xml.")
                        || key.starts_with("xmlns")
                    {
                        continue;
                    }
                    let Ok(value) = attr.decoded_and_normalized_value(
                        quick_xml::XmlVersion::Implicit1_0,
                        reader.decoder(),
                    ) else {
                        continue;
                    };
                    psd_xmp_insert_scalar(metadata, &key, value.as_ref(), &mut inserted);
                }
            }
            Ok(quick_xml::events::Event::Empty(element)) => {
                if stack.len() >= PSD_XMP_MAX_DEPTH {
                    parse_error = true;
                    break;
                }
                for attr in element.attributes().flatten() {
                    if inserted >= PSD_XMP_MAX_SCALARS {
                        break;
                    }
                    let key = psd_xmp_name(attr.key.as_ref());
                    if key.is_empty()
                        || key == "rdf.about"
                        || key == "about"
                        || key.starts_with("xml.")
                        || key.starts_with("xmlns")
                    {
                        continue;
                    }
                    let Ok(value) = attr.decoded_and_normalized_value(
                        quick_xml::XmlVersion::Implicit1_0,
                        reader.decoder(),
                    ) else {
                        continue;
                    };
                    psd_xmp_insert_scalar(metadata, &key, value.as_ref(), &mut inserted);
                }
            }
            Ok(quick_xml::events::Event::Text(event)) => {
                if let Some(value) = crate::common::xml::decode_xml_text(&event) {
                    if text.chars().count() < PSD_XMP_MAX_VALUE_CHARS {
                        text.push_str(&value);
                    }
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(event)) => {
                if let Some(value) = crate::common::xml::decode_xml_ref(&event) {
                    if text.chars().count() < PSD_XMP_MAX_VALUE_CHARS {
                        text.push_str(&value);
                    }
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                if let Some(key) = psd_xmp_text_key(&stack) {
                    psd_xmp_insert_scalar(metadata, key, &text, &mut inserted);
                }
                text.clear();
                stack.pop();
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => {
                parse_error = true;
                break;
            }
            _ => {}
        }
        if inserted >= PSD_XMP_MAX_SCALARS {
            break;
        }
    }

    if inserted > 0 {
        metadata.insert(
            "psd.image_resource.1060.xmp.scalar_count".into(),
            crate::common::metadata::MetadataValue::Int(inserted as i64),
        );
    }
    if parse_error {
        metadata.insert(
            "psd.image_resource.1060.xmp.parse_status".into(),
            crate::common::metadata::MetadataValue::String("parse_error".into()),
        );
    }
}

// A merged ZIP stream has no per-row offsets. Decode a large composite
// once into a temporary seekable file so subsequent crops use the raw
// reader without retaining every channel in RAM.
const PSD_ZIP_MEMORY_LIMIT: usize = 64 * 1024 * 1024;

fn spool_zip(
    mut decoder: impl Read,
    total_bytes: usize,
    row_bytes: usize,
    bps: usize,
    predict: bool,
) -> Result<Composite> {
    use std::io::Write;
    let mut file = tempfile::tempfile()?;
    let rows = (1024 * 1024 / row_bytes).max(1);
    let mut chunk = vec![0; total_bytes.min(rows * row_bytes)];
    let mut remaining = total_bytes;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        decoder.read_exact(&mut chunk[..n])?;
        if predict {
            undo_prediction(&mut chunk[..n], row_bytes, bps)?;
        }
        file.write_all(&chunk[..n])?;
        remaining -= n;
    }
    if decoder.read(&mut [0])? != 0 {
        return Err(BioFormatsError::InvalidData(
            "PSD incorrect ZIP composite length".into(),
        ));
    }
    Ok(Composite::Raw {
        file: file.into(),
        start: 0,
    })
}

fn load_psd(path: &Path, level: MetadataLevel) -> Result<(ImageMetadata, Composite, bool)> {
    let mut r = BufReader::new(File::open(path)?);
    let file_len = r.get_ref().len()?;
    let mut magic = [0; 4];
    r.read_exact(&mut magic)?;
    if &magic != b"8BPS" {
        return Err(BioFormatsError::Format("Not a PSD file".into()));
    }
    let version = r.read_u16::<BigEndian>()?;
    if !matches!(version, 1 | 2) {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "PSD unsupported version {version}"
        )));
    }
    let psb = version == 2;

    r.seek(SeekFrom::Current(6))?;
    let channels = r.read_u16::<BigEndian>()? as u32;
    let height = r.read_u32::<BigEndian>()?;
    let width = r.read_u32::<BigEndian>()?;
    let depth = r.read_u16::<BigEndian>()?;
    let color_mode = r.read_u16::<BigEndian>()?;
    if channels == 0 {
        return Err(BioFormatsError::UnsupportedFormat(
            "PSD channel count is non-positive".into(),
        ));
    }
    if (color_mode == 3 && channels < 3) || (color_mode == 4 && channels < 4) {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "PSD RGB/CMYK channel count is too small ({channels})"
        )));
    }
    if width == 0 || height == 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "PSD dimensions are non-positive ({width}x{height})"
        )));
    }
    let max_dimension = if psb { 300_000 } else { 30_000 };
    if channels > 56 || width > max_dimension || height > max_dimension {
        return Err(BioFormatsError::UnsupportedFormat(
            "PSD channel count or dimensions exceed document limits".into(),
        ));
    }
    let pixel_type = pixel_type_from_depth(depth)?;

    // Color Mode Data section. For palette images (mode 2) this holds a
    // 768-byte (3 x 256) RGB lookup table, stored plane-by-plane.
    let mode_data_len = r.read_u32::<BigEndian>()?;
    let mut lookup_table = None;
    if color_mode == 2 && mode_data_len >= 768 {
        let mut lut = [0; 768];
        r.read_exact(&mut lut)?;
        let channel = |i: usize| lut[i..i + 256].iter().map(|&v| v as u16).collect();
        lookup_table = Some(crate::common::metadata::LookupTable {
            red: channel(0),
            green: channel(256),
            blue: channel(512),
        });
        r.seek(SeekFrom::Current(i64::from(mode_data_len) - 768))?;
    } else {
        r.seek(SeekFrom::Current(i64::from(mode_data_len)))?;
    }

    let image_resources_len = r.read_u32::<BigEndian>()?;
    let image_resources_end = r.stream_position()? + u64::from(image_resources_len);
    if image_resources_end > file_len {
        return Err(BioFormatsError::InvalidData(
            "PSD truncated image resources".into(),
        ));
    }
    let mut image_resource_count = 0usize;
    let mut image_resource_ids = Vec::new();
    let mut image_resource_metadata = HashMap::new();
    let mut payload = Vec::new();
    while level != MetadataLevel::Minimal && r.stream_position()? + 12 <= image_resources_end {
        r.read_exact(&mut magic)?;
        if &magic != b"8BIM" {
            break;
        }
        let tag = r.read_u16::<BigEndian>()?;
        image_resource_count += 1;
        image_resource_ids.push(tag.to_string());
        let name_len = r.read_u8()? as usize;
        let mut name = [0; 255];
        r.read_exact(&mut name[..name_len])?;
        if name_len % 2 == 0 {
            r.read_u8()?;
        }
        let resource_name = String::from_utf8_lossy(&name[..name_len])
            .trim()
            .to_string();
        if !resource_name.is_empty() {
            image_resource_metadata.insert(
                format!("psd.image_resource.{tag}.name"),
                crate::common::metadata::MetadataValue::String(resource_name),
            );
        }

        let size = r.read_u32::<BigEndian>()? as usize;
        let end = r.stream_position()? + size as u64 + (size % 2) as u64;
        if end > image_resources_end {
            return Err(BioFormatsError::InvalidData(
                "PSD image resource exceeds section".into(),
            ));
        }
        // A profile may be many megabytes. Only its header is inspected.
        // Oversized text and XMP resources are ignored by the bounded decoders.
        let read_len = match tag {
            1039 => size.min(128),
            1060 if size <= PSD_XMP_MAX_BYTES => size,
            1035 | 7000 | 7001 if size <= PSD_RESOURCE_TEXT_MAX => size,
            1005 => size.min(16),
            1006 => size.min(PSD_ALPHA_CHANNEL_BYTES_MAX),
            1007 => size.min(PSD_DISPLAY_INFO_RECORD_BYTES * PSD_DISPLAY_INFO_MAX_RECORDS),
            1011 => size.min(9),
            1034 => size.min(1),
            1037 => size.min(4),
            // Two bounded UTF-16 strings, lengths, versions and one flag.
            1057 => size.min(2 * 1024 * 2 + 17),
            1064 => size.min(12),
            10000 => size.min(10),
            _ => 0,
        };
        payload.clear();
        if read_len > 0 {
            r.by_ref().take(read_len as u64).read_to_end(&mut payload)?;
        }
        // Keep read-ahead for adjacent resources, including odd-byte padding.
        r.seek_relative((size - read_len) as i64 + (size % 2) as i64)?;
        image_resource_metadata.insert(
            format!("psd.image_resource.{tag}.type"),
            crate::common::metadata::MetadataValue::String(psd_resource_name(tag).into()),
        );
        image_resource_metadata.insert(
            format!("psd.image_resource.{tag}.bytes"),
            crate::common::metadata::MetadataValue::Int(size as i64),
        );
        if matches!(tag, 1035 | 1060 | 7000 | 7001) {
            if let Some(text) = psd_clean_resource_text(&payload) {
                image_resource_metadata.insert(
                    format!("psd.image_resource.{tag}.text"),
                    crate::common::metadata::MetadataValue::String(text),
                );
            }
        }
        if tag == 1034 {
            decode_psd_copyright_flag(&payload, &mut image_resource_metadata);
        }
        if tag == 1037 {
            decode_psd_global_angle(&payload, &mut image_resource_metadata);
        }
        if tag == 1039 {
            decode_psd_icc_profile(&payload, size, &mut image_resource_metadata);
        }
        if tag == 1007 {
            decode_psd_display_info(&payload, size, &mut image_resource_metadata);
        }
        if tag == 1011 {
            decode_psd_print_flags(&payload, size, &mut image_resource_metadata);
        }
        if tag == 10000 {
            decode_psd_print_flags_information(&payload, size, &mut image_resource_metadata);
        }
        if tag == 1064 {
            decode_psd_pixel_aspect_ratio(&payload, &mut image_resource_metadata);
        }
        if tag == 1005 {
            decode_psd_resolution_info(&payload, &mut image_resource_metadata);
        }
        if tag == 1006 {
            decode_psd_alpha_channel_names(&payload, &mut image_resource_metadata);
        }
        if tag == 1057 {
            decode_psd_version_info(&payload, &mut image_resource_metadata);
        }
        if tag == 1060 {
            decode_psd_xmp_metadata(&payload, &mut image_resource_metadata);
        }
    }
    r.seek(SeekFrom::Start(image_resources_end))?;
    // The entire layer/mask block has a declared size. Its internal layer
    // records (including negative layer counts) do not affect the composite.
    let layer_len = if psb {
        r.read_u64::<BigEndian>()?
    } else {
        u64::from(r.read_u32::<BigEndian>()?)
    };
    let composite = r
        .stream_position()?
        .checked_add(layer_len)
        .filter(|v| *v <= file_len)
        .ok_or_else(|| BioFormatsError::InvalidData("PSD truncated layer/mask section".into()))?;
    r.seek(SeekFrom::Start(composite))?;
    let compression = r.read_u16::<BigEndian>()?;
    let bytes_per_sample = pixel_type.bytes_per_sample();
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| BioFormatsError::Format("PSD row byte count overflows".into()))?;
    let plane_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| BioFormatsError::Format("PSD plane byte count overflows".into()))?;
    let total_bytes = plane_bytes
        .checked_mul(channels as usize)
        .ok_or_else(|| BioFormatsError::Format("PSD pixel byte count overflows".into()))?;

    let start = r.stream_position()?;
    let pixels = match compression {
        0 => {
            if file_len - start < total_bytes as u64 {
                return Err(BioFormatsError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                )));
            }
            Composite::Raw {
                file: r.into_inner(),
                start,
            }
        }
        1 => {
            let rows = channels as usize * height as usize;
            let table_bytes = rows as u64 * if psb { 4 } else { 2 };
            if table_bytes > file_len - start {
                return Err(BioFormatsError::InvalidData(
                    "PSD truncated PackBits table".into(),
                ));
            }
            let mut offsets = Vec::with_capacity(rows + 1);
            let mut pos = start + table_bytes;
            offsets.push(pos);
            for _ in 0..rows {
                let count = if psb {
                    r.read_u32::<BigEndian>()? as u64
                } else {
                    r.read_u16::<BigEndian>()? as u64
                };
                if count == 0 || count > file_len - pos {
                    return Err(BioFormatsError::InvalidData(
                        "PSD invalid PackBits row length".into(),
                    ));
                }
                pos += count;
                offsets.push(pos);
            }
            Composite::PackBits { file: r, offsets }
        }
        2 | 3 if total_bytes > PSD_ZIP_MEMORY_LIMIT => spool_zip(
            flate2::read::ZlibDecoder::new(r),
            total_bytes,
            row_bytes,
            bytes_per_sample,
            compression == 3,
        )?,
        2 | 3 => {
            let mut data = Vec::new();
            flate2::read::ZlibDecoder::new(r)
                .take((total_bytes as u64).saturating_add(1))
                .read_to_end(&mut data)?;
            if data.len() != total_bytes {
                return Err(BioFormatsError::InvalidData(
                    "PSD incorrect ZIP composite length".into(),
                ));
            }
            if compression == 3 {
                undo_prediction(&mut data, row_bytes, bytes_per_sample)?;
            }
            Composite::Zip(data)
        }
        _ => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "PSD unsupported compression {compression}"
            )))
        }
    };

    // Color-mode semantics per the Java PSDReader:
    //   RGB(3) / CMYK(4) -> rgb = true
    //   palette(2)       -> indexed
    // sizeC keeps the full channel count (RGB+alpha=4, CMYK=4, Lab=3, ...).
    let is_rgb = color_mode == 3 || color_mode == 4;
    let is_indexed = color_mode == 2;
    let output_channels = channels as usize;

    // Keep extra alpha/spot channels accessible even if they do not
    // form equally sized groups of three.
    let image_count = if !is_rgb {
        channels
    } else if color_mode == 3 && channels % 3 == 0 {
        channels / 3
    } else {
        1
    };

    let mut series_metadata = image_resource_metadata;
    if level != MetadataLevel::Minimal {
        // PSDReader.initFile global metadata keys and values.
        series_metadata.insert(
            "Version".into(),
            crate::common::metadata::MetadataValue::Int(version as i64),
        );
        series_metadata.insert(
            "Bits per pixel".into(),
            crate::common::metadata::MetadataValue::Int(depth as i64),
        );
        let mode_string = match color_mode {
            0 => Some("monochrome"),
            1 => Some("gray-scale"),
            2 => Some("palette color"),
            3 => Some("RGB"),
            4 => Some("CMYK"),
            6 | 8 => Some("Duotone"),
            7 => Some("Multichannel color"),
            9 => Some("LAB color"),
            _ => None,
        };
        if let Some(mode_string) = mode_string {
            series_metadata.insert(
                "Color mode".into(),
                crate::common::metadata::MetadataValue::String(mode_string.into()),
            );
        }
        series_metadata.insert(
            "psd.version".into(),
            crate::common::metadata::MetadataValue::Int(version as i64),
        );
        series_metadata.insert(
            "psd.channels".into(),
            crate::common::metadata::MetadataValue::Int(channels as i64),
        );
        series_metadata.insert(
            "psd.depth".into(),
            crate::common::metadata::MetadataValue::Int(depth as i64),
        );
        series_metadata.insert(
            "psd.color_mode".into(),
            crate::common::metadata::MetadataValue::String(psd_color_mode_name(color_mode).into()),
        );
        series_metadata.insert(
            "psd.compression".into(),
            crate::common::metadata::MetadataValue::String(
                match compression {
                    0 => "Raw",
                    1 => "PackBits",
                    2 => "ZIP",
                    3 => "ZIP with prediction",
                    _ => unreachable!(),
                }
                .into(),
            ),
        );
        series_metadata.insert(
            "psd.image_resources.bytes".into(),
            crate::common::metadata::MetadataValue::Int(image_resources_len as i64),
        );
        series_metadata.insert(
            "psd.image_resources.count".into(),
            crate::common::metadata::MetadataValue::Int(image_resource_count as i64),
        );
        if !image_resource_ids.is_empty() {
            series_metadata.insert(
                "psd.image_resources.ids".into(),
                crate::common::metadata::MetadataValue::String(image_resource_ids.join(",")),
            );
        }
    }
    let meta = ImageMetadata {
        size_x: width,
        size_y: height,
        size_z: 1,
        size_c: output_channels as u32,
        size_t: 1,
        pixel_type,
        bits_per_pixel: (depth),
        image_count,
        dimension_order: DimensionOrder::XYCZT,
        is_rgb,
        is_interleaved: false,
        is_indexed,
        is_little_endian: false, // PSD is big-endian
        resolution_count: 1,
        thumbnail: false,
        false_color: false,
        series_metadata,
        lookup_table,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    };

    Ok((meta, pixels, color_mode == 4))
}

fn psd_samples_per_plane(meta: &ImageMetadata) -> usize {
    if meta.is_rgb {
        let effective_c = meta.image_count.max(1);
        (meta.size_c / effective_c).max(1) as usize
    } else {
        1
    }
}

fn undo_prediction(data: &mut [u8], row_bytes: usize, bps: usize) -> Result<()> {
    let mut scratch = Vec::new();
    for row in data.chunks_exact_mut(row_bytes) {
        match bps {
            1 | 4 => {
                for i in 1..row.len() {
                    row[i] = row[i].wrapping_add(row[i - 1]);
                }
                if bps == 4 {
                    // The four byte positions are delta-coded as a single
                    // sequence, most significant bytes of all samples first.
                    scratch.clear();
                    scratch.extend_from_slice(row);
                    let width = row.len() / 4;
                    for (i, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        for j in 0..4 {
                            pixel[j] = scratch[j * width + i];
                        }
                    }
                }
            }
            2 => {
                let mut value = 0u16;
                for sample in row.as_chunks_mut::<2>().0 {
                    value = value.wrapping_add(u16::from_be_bytes([sample[0], sample[1]]));
                    sample.copy_from_slice(&value.to_be_bytes());
                }
            }
            _ => {
                return Err(BioFormatsError::UnsupportedFormat(
                    "PSD unsupported predictor depth".into(),
                ))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::metadata::MetadataValue;
    use std::fs;

    #[test]
    fn thumbnail_scales_both_edges_of_each_plane() {
        let mut bytes = composite(1, 0, &[]);
        bytes[18..22].copy_from_slice(&512u32.to_be_bytes());
        bytes.extend([0; 1024]);
        for _ in 0..2 {
            bytes.extend([255; 4]);
            bytes.extend([0; 504]);
            bytes.extend([255; 4]);
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), bytes).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), [0; 128]);
        let thumb = reader.open_thumb_bytes(1).unwrap();
        assert_eq!(
            (thumb.len(), thumb[0], thumb[64], thumb[127]),
            (128, 255, 0, 255)
        );
    }

    #[test]
    fn java_global_metadata_keys() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), composite(1, 0, &[5; 12])).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(file.path()).unwrap();
        let m = &reader.metadata().series_metadata;
        assert_eq!(m["Version"].to_string(), "1");
        assert_eq!(m["Bits per pixel"].to_string(), "8");
        assert_eq!(m["Color mode"].to_string(), "gray-scale");
    }

    #[test]
    fn psd_and_psb_name_detection() {
        let reader = PsdReader::new();
        assert!(reader.is_this_type_by_name(Path::new("image.psd")));
        assert!(reader.is_this_type_by_name(Path::new("image.PSD")));
        assert!(reader.is_this_type_by_name(Path::new("image.psb")));
        assert!(reader.is_this_type_by_bytes(b"8BPS\x00\x02"));
    }

    #[test]
    fn icc_header_uses_complete_resource_size() {
        let mut header = [0u8; 128];
        header[..4].copy_from_slice(&4096u32.to_be_bytes());
        let mut metadata = HashMap::new();
        decode_psd_icc_profile(&header, 4096, &mut metadata);
        assert!(matches!(
            metadata.get("psd.image_resource.1039.profile_bytes"),
            Some(MetadataValue::Int(4096))
        ));
        assert!(!metadata.contains_key("psd.image_resource.1039.parse_status"));
    }

    #[test]
    fn packbits_sample_windows_cross_runs_and_validate_the_unsampled_tail() {
        let mut row = vec![2, 1, 2, 3, 244, 4, 128, 7, 5, 6, 7, 8, 9, 10, 11, 12];
        let windows = [0..4, 8..12, 12..16, 20..24];
        let mut out = Vec::new();
        decode_packbits_ranges(&row, 24, windows.into_iter(), &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 4, 4, 4, 4, 4, 4, 4, 4, 9, 10, 11, 12]);
        row.pop();
        assert!(decode_packbits_ranges(&row, 24, [0..4, 8..12].into_iter(), &mut out).is_err());
    }

    #[test]
    fn packbits_crop_clips_runs_and_checks_the_tail() {
        let mut out = vec![42];
        let row = [2, 10, 11, 12, 253, 13, 2, 14, 15, 16, 128];
        decode_packbits(&row, 10, 2..9, &mut out).unwrap();
        assert_eq!(out, [42, 12, 13, 13, 13, 13, 14, 15]);
        decode_packbits(&row, 10, 4..6, &mut out).unwrap();
        assert_eq!(&out[8..], &[13, 13]);
        assert!(decode_packbits(&[0, 5, 0, 6], 1, 0..1, &mut out).is_err());
    }

    #[test]
    fn packbits_rejects_truncated_literal_payload() {
        let err = decode_packbits(&[2, 10, 11], 3, 0..3, &mut Vec::new())
            .expect_err("short PackBits literal should be rejected");
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("truncated"))
        );
    }

    #[test]
    fn packbits_rejects_short_decoded_row() {
        let err = decode_packbits(&[0, 10], 2, 0..2, &mut Vec::new())
            .expect_err("short PackBits row should be rejected");
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("shorter"))
        );
    }

    #[test]
    fn alpha_channel_names_resource_decodes_pascal_strings() {
        let mut metadata = HashMap::new();
        decode_psd_alpha_channel_names(
            &[
                4, b'M', b'a', b's', b'k', 6, b'M', b'a', b't', b't', b'e', b'1',
            ],
            &mut metadata,
        );

        assert!(matches!(
            metadata.get("psd.image_resource.1006.alpha_channel_count"),
            Some(MetadataValue::Int(2))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1006.alpha_channel_names"),
            Some(MetadataValue::String(value)) if value == "Mask|Matte1"
        ));
        assert!(!metadata.contains_key("psd.image_resource.1006.parse_status"));
    }

    #[test]
    fn alpha_channel_names_resource_records_truncated_payload() {
        let mut metadata = HashMap::new();
        decode_psd_alpha_channel_names(&[5, b'M', b'a'], &mut metadata);

        assert!(matches!(
            metadata.get("psd.image_resource.1006.alpha_channel_count"),
            Some(MetadataValue::Int(0))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1006.parse_status"),
            Some(MetadataValue::String(value)) if value == "truncated"
        ));
    }

    #[test]
    fn display_info_resource_records_trailing_payload() {
        let mut metadata = HashMap::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&65535u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.extend_from_slice(&75u16.to_be_bytes());
        payload.push(2);
        payload.push(0);
        payload.push(99);

        decode_psd_display_info(&payload, payload.len(), &mut metadata);

        assert!(matches!(
            metadata.get("psd.image_resource.1007.display_info_count"),
            Some(MetadataValue::Int(1))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1007.display_info.0.color_space"),
            Some(MetadataValue::Int(1))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1007.display_info.0.color_components"),
            Some(MetadataValue::String(value)) if value == "65535,0,0,0"
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1007.display_info.0.opacity"),
            Some(MetadataValue::Int(75))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1007.display_info.0.kind"),
            Some(MetadataValue::Int(2))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1007.parse_status"),
            Some(MetadataValue::String(value)) if value == "trailing_1_bytes"
        ));
    }

    #[test]
    fn bounded_resource_reads_keep_declared_trailing_counts() {
        let mut metadata = HashMap::new();
        decode_psd_print_flags(&[1; 9], 45, &mut metadata);
        decode_psd_print_flags_information(&[0; 10], 20, &mut metadata);
        for (tag, extra) in [(1011, 36), (10000, 10)] {
            assert!(
                matches!(metadata.get(&format!("psd.image_resource.{tag}.parse_status")),Some(MetadataValue::String(s)) if s==&format!("trailing_{extra}_bytes"))
            );
        }
    }

    #[test]
    fn print_flags_resource_records_truncated_payload() {
        let mut metadata = HashMap::new();
        decode_psd_print_flags(&[1, 0, 1], 3, &mut metadata);

        assert!(matches!(
            metadata.get("psd.image_resource.1011.labels"),
            Some(MetadataValue::Bool(true))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1011.crop_marks"),
            Some(MetadataValue::Bool(false))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1011.color_bars"),
            Some(MetadataValue::Bool(true))
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1011.parse_status"),
            Some(MetadataValue::String(value)) if value == "truncated"
        ));
    }

    #[test]
    fn xmp_resource_extracts_bounded_semantic_scalars() {
        let mut metadata = HashMap::new();
        let payload = br#"<?xpacket begin=''?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
           xmlns:xmp="http://ns.adobe.com/xap/1.0/"
           xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/"
           xmlns:dc="http://purl.org/dc/elements/1.1/">
    <rdf:Description rdf:about=""
        xmp:CreatorTool="Photoshop 2026"
        photoshop:DateCreated="2026-05-04">
      <dc:creator><rdf:Seq><rdf:li>Ada Lovelace</rdf:li></rdf:Seq></dc:creator>
      <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Specimen A</rdf:li></rdf:Alt></dc:title>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>"#;

        decode_psd_xmp_metadata(payload, &mut metadata);

        assert!(matches!(
            metadata.get("psd.image_resource.1060.xmp.xmp.CreatorTool"),
            Some(MetadataValue::String(value)) if value == "Photoshop 2026"
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1060.xmp.photoshop.DateCreated"),
            Some(MetadataValue::String(value)) if value == "2026-05-04"
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1060.xmp.dc.creator"),
            Some(MetadataValue::String(value)) if value == "Ada Lovelace"
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1060.xmp.dc.title"),
            Some(MetadataValue::String(value)) if value == "Specimen A"
        ));
        assert!(matches!(
            metadata.get("psd.image_resource.1060.xmp.scalar_count"),
            Some(MetadataValue::Int(4))
        ));
    }

    #[test]
    fn xmp_resource_ignores_non_xmp_text_payloads() {
        let mut metadata = HashMap::new();
        decode_psd_xmp_metadata(b"CreatorTool=not xml", &mut metadata);

        assert!(!metadata
            .keys()
            .any(|key| key.starts_with("psd.image_resource.1060.xmp.")));
    }

    fn composite(version: u16, compression: u16, payload: &[u8]) -> Vec<u8> {
        let mut bytes = b"8BPS".to_vec();
        bytes.extend(version.to_be_bytes());
        bytes.extend([0; 6]);
        bytes.extend(2u16.to_be_bytes()); // two independent grayscale channels
        bytes.extend(2u32.to_be_bytes());
        bytes.extend(3u32.to_be_bytes());
        bytes.extend(8u16.to_be_bytes());
        bytes.extend(1u16.to_be_bytes());
        bytes.extend([0; 8]);
        if version == 2 {
            bytes.extend(12u64.to_be_bytes());
        } else {
            bytes.extend(8u32.to_be_bytes());
        }
        bytes.extend(vec![0; if version == 2 { 12 } else { 8 }]);
        bytes.extend(compression.to_be_bytes());
        bytes.extend(payload);
        bytes
    }

    #[test]
    fn oversized_alpha_names_skip_excess_empty_records_and_retain_pixels() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = composite(1, 0, &[5; 12]);
        let length = PSD_ALPHA_CHANNEL_BYTES_MAX + 2;
        let mut resource = b"8BIM\x03\xee\0\0".to_vec();
        resource.extend((length as u32).to_be_bytes());
        resource.extend([1, b'X']);
        resource.resize(12 + length + 1, 0); // odd payload plus padding
        bytes[30..34].copy_from_slice(&(resource.len() as u32).to_be_bytes());
        bytes.splice(34..34, resource);
        fs::write(file.path(), bytes).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(file.path()).unwrap();
        let meta = &reader.metadata().series_metadata;
        assert!(matches!(meta.get("psd.image_resource.1006.parse_status"),
            Some(MetadataValue::String(value)) if value == "too_many_names"));
        assert!(
            matches!(meta.get("psd.image_resource.1006.alpha_channel_names"),
            Some(MetadataValue::String(value)) if value == "X")
        );
        assert_eq!(reader.open_bytes(1).unwrap(), [5; 6]);
    }

    #[test]
    fn cmyk_thumbnail_keeps_black_ink_independent_of_color() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut reader = PsdReader::new();
        for level in [MetadataLevel::Minimal, MetadataLevel::All] {
            reader.set_metadata_options(MetadataOptions {
                level,
                ..Default::default()
            });
            for mode in [4u16, 3] {
                let mut bytes = composite(1, 0, &[]);
                bytes[12..14].copy_from_slice(&4u16.to_be_bytes());
                bytes[18..22].copy_from_slice(&256u32.to_be_bytes());
                bytes[24..26].copy_from_slice(&mode.to_be_bytes());
                for sample in [31u8, 77, 122, 0] {
                    bytes.extend([sample; 512]);
                }
                fs::write(file.path(), bytes).unwrap();
                reader.set_id(file.path()).unwrap();
                let thumb = reader.open_thumb_bytes(0).unwrap();
                let expected = if mode == 4 {
                    [31u8, 77, 122, 0]
                } else {
                    [0; 4]
                };
                assert_eq!(thumb.len(), 4 * 128);
                for (band, value) in thumb.as_chunks::<128>().0.iter().zip(expected) {
                    assert_eq!(band, &[value; 128]);
                }
                reader.close().unwrap();
            }
        }
    }

    #[test]
    fn minimal_skips_resources_without_changing_composite_offset() {
        let path = std::env::temp_dir().join(format!("psd_minimal_{}.psd", std::process::id()));
        let mut bytes = composite(1, 0, &[5; 12]);
        bytes[30..34].copy_from_slice(&12u32.to_be_bytes());
        bytes.splice(34..34, *b"8BIM\x04\x0a\0\0\0\0\0\0");
        fs::write(&path, bytes).unwrap();
        let mut reader = PsdReader::new();
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().series_metadata.is_empty());
        assert!(!reader.metadata().false_color);
        assert_eq!(reader.open_bytes(1).unwrap(), [5; 6]);
        reader.close().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn wide_psb_packbits_thumbnail_preserves_all_sampled_channels() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = composite(2, 1, &[]);
        let width = 270_336u32;
        bytes[12..14].copy_from_slice(&8u16.to_be_bytes());
        bytes[18..22].copy_from_slice(&width.to_be_bytes());
        bytes[22..24].copy_from_slice(&32u16.to_be_bytes());
        bytes[24..26].copy_from_slice(&3u16.to_be_bytes());
        let runs = width * 4 / 128;
        for _ in 0..8 {
            bytes.extend(1u32.to_be_bytes());
            bytes.extend((runs * 2).to_be_bytes());
        }
        let mut expected = Vec::new();
        for c in 0..8u32 {
            bytes.push(128); // unselected first row is deliberately incomplete
            for run in 0..runs {
                bytes.extend([129, (run + c) as u8]);
            }
            for dx in 0..128 {
                let run = ((2 * dx + 1) * width / 256) / 32;
                expected.extend([(run + c) as u8; 4]);
            }
        }
        fs::write(file.path(), bytes).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
        assert!(reader.open_thumb_bytes(1).is_err());
    }

    #[test]
    fn psb_packbits_offsets_skip_unrequested_corrupt_row() {
        let path = std::env::temp_dir().join(format!("psb_rows_{}.psb", std::process::id()));
        let mut payload = Vec::new();
        for n in [2u32, 2, 2, 4] {
            payload.extend(n.to_be_bytes());
        }
        payload.extend([2, 10, 254, 5, 254, 7, 2, 8, 9, 10]);
        fs::write(&path, composite(2, 1, &payload)).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 2, 2).unwrap(),
            [7, 7, 9, 10]
        );
        assert_eq!(reader.open_bytes_region(0, 0, 1, 3, 1).unwrap(), [5, 5, 5]);
        assert!(reader.open_bytes(0).is_err());
        reader.close().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn psd_composite_offsets_raw_zip_and_prediction() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("psd_layers_{}.psd", std::process::id()));
        let values: Vec<u8> = (1..=12).collect();
        for compression in [0, 2, 3] {
            let payload = if compression == 0 {
                values.clone()
            } else {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                if compression == 3 {
                    encoder
                        .write_all(&[1, 1, 1, 4, 1, 1, 7, 1, 1, 10, 1, 1])
                        .unwrap();
                } else {
                    encoder.write_all(&values).unwrap();
                }
                encoder.finish().unwrap()
            };
            fs::write(&path, composite(1, compression, &payload)).unwrap();
            let mut reader = PsdReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(1).unwrap(), values[6..]);
            assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [5, 6]);
            assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(), [8, 11]);
        }
        fs::write(&path, composite(1, 99, &values)).unwrap();
        assert!(PsdReader::new().set_id(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn zip_backing_file_preserves_predictor_rows_and_random_access() {
        let width = 300_000usize;
        let mut encoded = vec![1u8; width * 4];
        for i in 0..4 {
            encoded[i * width] = 10 * i as u8;
        }
        let pixels = spool_zip(encoded.as_slice(), encoded.len(), width, 1, true).unwrap();
        let mut reader = PsdReader::new();
        reader.pixels = Some(pixels);
        reader.meta = Some(ImageMetadata {
            size_x: width as u32,
            size_y: 2,
            size_c: 2,
            image_count: 2,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        });
        assert_eq!(
            reader.open_bytes_region(1, 1, 1, 3, 1).unwrap(),
            [31, 32, 33]
        );
        assert_eq!(
            reader.open_bytes_region(0, 0, 0, 2, 2).unwrap(),
            [0, 1, 10, 11]
        );
        assert!(spool_zip(&[1, 2, 3][..], 2, 2, 1, false).is_err());
    }

    #[test]
    fn hdr_samples_preserve_big_endian_floats() {
        let path = std::env::temp_dir().join(format!("psd_float_{}.psd", std::process::id()));
        let mut bytes = composite(1, 0, &[]);
        bytes[22..24].copy_from_slice(&32u16.to_be_bytes());
        for v in -6..6 {
            bytes.extend((v as f32 * 0.5).to_be_bytes());
        }
        fs::write(&path, bytes).unwrap();
        let mut reader = PsdReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().pixel_type, PixelType::Float32);
        assert!(!reader.metadata().is_little_endian);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            (-2.5f32).to_be_bytes()
        );
        assert_eq!(
            reader.open_bytes_region(1, 2, 1, 1, 1).unwrap(),
            2.5f32.to_be_bytes()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn psd_multibyte_prediction_wraps_and_unshuffles() {
        let mut words = [0xff, 0xff, 0, 2, 0, 3, 0, 2];
        undo_prediction(&mut words, 4, 2).unwrap();
        assert_eq!(words, [0xff, 0xff, 0, 1, 0, 3, 0, 5]);
        let mut bytes = [1, 1, 1, 1, 1, 1, 1, 1];
        undo_prediction(&mut bytes, 8, 4).unwrap();
        assert_eq!(bytes, [1, 3, 5, 7, 2, 4, 6, 8]);
    }

    #[test]
    fn multi_rgb_group_planes_use_distinct_channels() {
        let path = std::env::temp_dir().join(format!(
            "bioformats_rs_psd_multi_rgb_{}.psd",
            std::process::id()
        ));
        let mut data = Vec::new();
        data.extend_from_slice(b"8BPS");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0; 6]);
        data.extend_from_slice(&6u16.to_be_bytes()); // channels
        data.extend_from_slice(&1u32.to_be_bytes()); // height
        data.extend_from_slice(&1u32.to_be_bytes()); // width
        data.extend_from_slice(&8u16.to_be_bytes()); // depth
        data.extend_from_slice(&3u16.to_be_bytes()); // RGB
        data.extend_from_slice(&0u32.to_be_bytes()); // color mode data
        data.extend_from_slice(&0u32.to_be_bytes()); // image resources
        data.extend_from_slice(&0u32.to_be_bytes()); // layer/mask
        data.extend_from_slice(&0u16.to_be_bytes()); // raw compression
        data.extend_from_slice(&[1, 2, 3, 4, 5, 6]); // planar channels
        fs::write(&path, data).unwrap();

        let mut reader = PsdReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_c, meta.image_count), (6, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![4, 5, 6]);
        assert_eq!(reader.open_bytes_region(1, 0, 0, 1, 1).unwrap(), [4, 5, 6]);

        let _ = fs::remove_file(path);
    }
}

impl FormatReader for PsdReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("psd" | "psb"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(b"8BPS")
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.level = options.level;
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let (meta, pixels, cmyk) = load_psd(path, self.level)?;
        self.path = Some(path.to_path_buf());
        self.meta = Some(meta);
        self.pixels = Some(pixels);
        self.cmyk = cmyk;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.pixels = None;
        self.cmyk = false;
        Ok(())
    }

    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
        if s != 0 {
            Err(BioFormatsError::SeriesOutOfRange(s))
        } else {
            Ok(())
        }
    }
    fn series(&self) -> usize {
        0
    }

    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        self.open_bytes_region(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let pixels = self
            .pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        validate_region("PSD", meta.size_x, meta.size_y, x, y, w, h)?;

        let bps = meta.pixel_type.bytes_per_sample();
        let channels = psd_samples_per_plane(meta);
        let row_bytes = (meta.size_x as usize)
            .checked_mul(bps)
            .ok_or_else(|| BioFormatsError::Format("PSD row size overflows".into()))?;
        let out_row = (w as usize)
            .checked_mul(bps)
            .ok_or_else(|| BioFormatsError::Format("PSD output row size overflows".into()))?;

        let out_len = channels * h as usize * out_row;
        let mut out = Vec::new();
        out.try_reserve_exact(out_len)
            .map_err(|_| BioFormatsError::InvalidData("PSD region too large".into()))?;
        let start_x = x as usize * bps;
        let mut compressed = Vec::new();
        for c in 0..channels {
            let channel = plane_index as usize * channels + c;
            let first = channel * meta.size_y as usize + y as usize;
            let src = first * row_bytes + start_x;
            match pixels {
                Composite::Raw { file, start } => {
                    let pos = out.len();
                    out.resize(pos + h as usize * out_row, 0);
                    crate::common::io::read_raw_rows(
                        file,
                        *start + src as u64,
                        row_bytes as u64,
                        out_row,
                        &mut out[pos..],
                    )?;
                }
                Composite::PackBits { file, offsets } => {
                    file.seek(SeekFrom::Start(offsets[first]))?;
                    for row in first..first + h as usize {
                        compressed.resize((offsets[row + 1] - offsets[row]) as usize, 0);
                        file.read_exact(&mut compressed)?;
                        decode_packbits(
                            &compressed,
                            row_bytes,
                            start_x..start_x + out_row,
                            &mut out,
                        )?;
                    }
                }
                Composite::Zip(data) if out_row == row_bytes => {
                    out.extend_from_slice(&data[src..src + h as usize * row_bytes]);
                }
                Composite::Zip(data) => {
                    for row in 0..h as usize {
                        let pos = src + row * row_bytes;
                        out.extend_from_slice(&data[pos..pos + out_row]);
                    }
                }
            }
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        use crate::common::thumbnail::{
            source_center, thumbnail_dimensions, SPARSE_PREVIEW_ROW_BYTES,
        };
        if let (Some(meta), Some(Composite::PackBits { file, offsets })) =
            (&self.meta, &mut self.pixels)
        {
            if plane_index >= meta.image_count {
                return Err(BioFormatsError::PlaneOutOfRange(plane_index));
            }
            let channels = psd_samples_per_plane(meta);
            let bps = meta.pixel_type.bytes_per_sample();
            let (w, h) = (meta.size_x as usize, meta.size_y as usize);
            let row_bytes = w * bps;
            // Sparse crops would repeatedly scan every PackBits run for each
            // output pixel. Visit each selected channel row once and copy
            // sampled bytes directly, without expanding intervening runs.
            if channels * row_bytes > SPARSE_PREVIEW_ROW_BYTES
                && (self.cmyk || channels > 4 || (channels > 1 && bps >= 4))
            {
                let (tw, th) = thumbnail_dimensions(meta);
                let (tw, th) = (tw as usize, th as usize);
                let mut out = Vec::with_capacity(tw * th * channels * bps);
                let mut encoded = Vec::new();
                let windows: Vec<_> = (0..tw)
                    .map(|dx| {
                        let start = source_center(dx, w, tw) * bps;
                        start..start + bps
                    })
                    .collect();
                for c in 0..channels {
                    let first = (plane_index as usize * channels + c) * h;
                    for dy in 0..th {
                        let i = first + source_center(dy, h, th);
                        file.seek(SeekFrom::Start(offsets[i]))?;
                        encoded.resize((offsets[i + 1] - offsets[i]) as usize, 0);
                        file.read_exact(&mut encoded)?;
                        decode_packbits_ranges(
                            &encoded,
                            row_bytes,
                            windows.iter().cloned(),
                            &mut out,
                        )?;
                    }
                }
                return Ok(out);
            }
        }
        if self.cmyk {
            // CMYK shares RGBA's four-sample shape, but K is a fourth
            // independent ink channel. Premultiplication would erase CMY.
            return crate::common::thumbnail::native_region_thumbnail(self, plane_index);
        }
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }

    fn ome_metadata(&self) -> Option<OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        // Java sets the image name to the source file's basename.
        if let (Some(path), Some(image)) = (self.path.as_ref(), ome.images.first_mut()) {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                image.name = Some(name.to_string());
            }
        }
        Some(ome)
    }
}
