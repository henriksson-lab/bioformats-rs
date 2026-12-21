//! Gatan DM3 / DM4 format reader (electron microscopy).
//!
//! Supports DM3 (version 3) and DM4 (version 4) Digital Micrograph files.
//! Reads the tag tree to find the primary image data (last ImageList entry, as Java).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::io::read_raw_rows;
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions, MetadataValue,
};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

// ── DM image data types ───────────────────────────────────────────────────────
fn dm_pixel_type_and_bytes(dm_type: i32) -> Result<(PixelType, usize)> {
    match dm_type {
        1 => Ok((PixelType::Int16, 2)),
        2 => Ok((PixelType::Float32, 4)),
        // DataType 14 is a one-byte binary mask. Java has no case for it
        // and reads the payload through its one-byte default.
        6 | 14 => Ok((PixelType::Uint8, 1)),
        7 => Ok((PixelType::Int32, 4)),
        9 => Ok((PixelType::Int8, 1)),
        10 => Ok((PixelType::Uint16, 2)),
        11 => Ok((PixelType::Uint32, 4)),
        12 => Ok((PixelType::Float64, 8)),
        8 | 23 => Ok((PixelType::Uint8, 4)),
        other => Err(BioFormatsError::UnsupportedFormat(format!(
            "Gatan DM unsupported data type {other}"
        ))),
    }
}

/// Whether a DM DataType code denotes signed integer/float pixels.
///
/// The DM `DataType` codes encode signedness for the normal path: 1=Int16,
/// 9=Int8, 7=Int32 and 2/12 (float/double) are signed; 6=UInt8, 10=UInt16,
/// 11=UInt32 are unsigned. Java instead reads sign from the `LowLimit` tag
/// (`signed = LowLimit < 0`, GatanReader.java:719-720); gatan.rs does not
/// capture that tag; for reconciliation we also fall back to the DataType's own
/// signedness. For the RGB-ish DataType 23 (Java's `getNumBytes(23)==0`)
/// signedness is unknown, so we treat it as unsigned (matching the Uint8
/// default).
fn dm_data_type_is_signed(dm_type: i32) -> bool {
    matches!(dm_type, 1 | 2 | 7 | 9 | 12)
}

/// Map (bytes-per-pixel, signed) to a PixelType, mirroring
/// `FormatTools.pixelTypeFromBytes(bytes, signed, /*fp=*/false)`
/// (GatanReader.java:258). Used to reconcile the DataType-derived
/// bytes-per-pixel with the bpp implied by the stored payload length.
fn dm_pixel_type_from_bytes(bytes: usize, signed: bool) -> Result<PixelType> {
    let pt = match (bytes, signed) {
        (1, true) => PixelType::Int8,
        (1, false) => PixelType::Uint8,
        (2, true) => PixelType::Int16,
        (2, false) => PixelType::Uint16,
        (4, true) => PixelType::Int32,
        (4, false) => PixelType::Uint32,
        // 8 bytes: FormatTools maps to DOUBLE when fp, else to the widest
        // available integer. With fp=false and our PixelType set lacking a
        // 64-bit integer, fall back to Float64 to preserve the stride.
        (8, _) => PixelType::Float64,
        _ => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Gatan DM: cannot derive pixel type from {bytes} bytes/pixel (signed={signed})"
            )))
        }
    };
    Ok(pt)
}

// ── Tag value types (DM encoding) ─────────────────────────────────────────────
// info[0] encodes the tag data type:
const DM_TYPE_INT16: u32 = 2;
const DM_TYPE_INT32: u32 = 3;
const DM_TYPE_UINT16: u32 = 4;
const DM_TYPE_UINT32: u32 = 5;
const DM_TYPE_FLOAT32: u32 = 6;
const DM_TYPE_FLOAT64: u32 = 7;
const DM_TYPE_INT8: u32 = 8;
const DM_TYPE_UINT8: u32 = 9;
const DM_TYPE_CHAR: u32 = 10;
const DM_TYPE_INT64: u32 = 11;
const DM_TYPE_UINT64: u32 = 12;
const DM_TYPE_STRUCT: u32 = 15;
const DM_TYPE_STRING: u32 = 18;
const DM_TYPE_ARRAY: u32 = 20;

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum DmValue {
    Skipped,
    Int(i64),
    Uint(u64),
    Float(f64),
    Bool(bool),
    Str(String),
    Group(Vec<(String, DmValue)>),
    Array(Vec<DmValue>),
    Bytes { offset: u64, len: u64 }, // raw image data location
}

impl DmValue {
    fn as_i64(&self) -> Option<i64> {
        match self {
            DmValue::Int(v) => Some(*v),
            DmValue::Uint(v) => Some(*v as i64),
            DmValue::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            DmValue::Uint(v) => Some(*v),
            DmValue::Int(v) => Some(*v as u64),
            DmValue::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            DmValue::Float(v) => Some(*v),
            DmValue::Int(v) => Some(*v as f64),
            DmValue::Uint(v) => Some(*v as f64),
            // GatanReader interprets named properties after reading their
            // text, including values encoded as DM strings or UTF-16 arrays.
            DmValue::Str(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
            _ => None,
        }
    }

    fn as_group(&self) -> Option<&[(String, DmValue)]> {
        match self {
            DmValue::Group(v) => Some(v),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&DmValue> {
        self.as_group()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

// ── Annotation/ROI shape types ────────────────────────────────────────────────
// GatanReader shape-type codes (the "AnnotationType" leaf value), from
// GatanReader.java:82-86.
const SHAPE_LINE: i32 = 2;
const SHAPE_RECTANGLE: i32 = 5;
const SHAPE_ELLIPSE: i32 = 6;
const SHAPE_TEXT: i32 = 13;

/// Port of GatanReader's inner `ROIShape` class (GatanReader.java:873-882).
///
/// Annotation geometry collected from the DM tag tree under an
/// "AnnotationGroupList"/"DocumentObjectList" group. The `text`, `font_size`
/// and `stroke_color` fields mirror the Java members; they are captured for
/// fidelity, including the text and font size of OME labels.
#[derive(Debug, Clone, Default)]
struct RoiShape {
    /// Annotation type code (LINE / RECTANGLE / ELLIPSE / TEXT).
    type_code: i32,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    text: Option<String>,
    /// Font size in points ("FontSize" under a "TextFormat" group).
    font_size: Option<f64>,
    /// Stroke colour as (r, g, b) bytes ("ForegroundColor").
    stroke_color: Option<(u8, u8, u8)>,
}

// ── Binary reader helpers ─────────────────────────────────────────────────────
struct DmReader<R: Read + Seek> {
    capture_overlays: bool,
    /// GatanReader global metadata (`addGlobalMeta(labelString, value)` for
    /// every tag with a value). `None` at the minimal metadata level.
    global: Option<HashMap<String, MetadataValue>>,
    r: R,
    file_len: u64,
    dm4: bool,
    le: bool, // payload byte order, independent of big-endian tag headers
    // Physical pixel sizes (and matching units), collected in tree order from
    // "Scale"/"Units" leaves whose parent group is "Dimension" — mirroring
    // GatanReader.parseTags. Used to derive OME PhysicalSize{X,Y,Z}.
    pixel_sizes: Vec<f64>,
    units: Vec<String>,
    // Flat legacy calibration tags must stay with their own pixel data.
    image_scales: Vec<(u64, std::ops::Range<usize>)>,
    // Scalar data fields captured from named leaf tags, mirroring the
    // `addGlobalMeta`/special-case dispatch in GatanReader.parseTags. Each
    // corresponds to a Java member variable; populated where Java populates it.
    /// `signed` — derived from the "LowLimit" tag (`LowLimit < 0`).
    signed: bool,
    /// `gamma` — "Gamma" tag.
    gamma: Option<f64>,
    /// `mag` — "Indicated Magnification" tag (objective nominal magnification).
    mag: Option<f64>,
    /// `voltage` — "Voltage" tag (detector settings voltage, volts).
    voltage: Option<f64>,
    /// `info` — "Microscope Info" tag (used to derive acquisition mode).
    info: Option<String>,
    /// `posX`/`posY`/`posZ` — "xPos*"/"yPos*"/"Specimen position*" tags
    /// (plane stage positions, reference-frame units).
    pos_x: Option<f64>,
    pos_y: Option<f64>,
    pos_z: Option<f64>,
    /// `sampleTime` — "Sample Time" tag (plane exposure time, seconds).
    sample_time: Option<f64>,
    /// `timestamp` — "Acquisition Start Time (epoch)" tag.
    timestamp: Option<i64>,
    /// `foundMontage` — set when a "Montage" group is encountered.
    found_montage: bool,
    /// Includes explicitly empty tile groups, even after the last coordinate.
    stage_count: usize,
    /// `stageX`/`stageY`/`stageZ` — per-tile "Stage X/Y/Z" leaves collected
    /// under a "Stage Position" group while inside a montage.
    stage_x: Vec<f64>,
    stage_y: Vec<f64>,
    stage_z: Vec<f64>,
    /// `shapes` — annotation ROIs collected from "AnnotationGroupList" /
    /// "DocumentObjectList" groups (GatanReader.java:113, 651-688).
    shapes: Vec<RoiShape>,
}

impl<R: Read + Seek> DmReader<R> {
    // Header fields are big-endian regardless of data endianness
    fn read_u8(&mut self) -> std::io::Result<u8> {
        let mut b = [0u8];
        self.r.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn read_be_u16(&mut self) -> std::io::Result<u16> {
        let mut b = [0u8; 2];
        self.r.read_exact(&mut b)?;
        Ok(u16::from_be_bytes(b))
    }
    fn read_be_u32(&mut self) -> std::io::Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(u32::from_be_bytes(b))
    }
    fn read_be_u64(&mut self) -> std::io::Result<u64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }
    fn skip_dm4_padding(&mut self) -> std::io::Result<()> {
        if self.dm4 {
            self.r.seek_relative(4)?;
        }
        Ok(())
    }

    fn skip_bytes(&mut self, n: u64) -> std::io::Result<()> {
        self.r.seek_relative(n as i64)?;
        Ok(())
    }

    // Data values respect the file's declared endianness
    fn read_data_i16(&mut self) -> std::io::Result<i16> {
        let mut b = [0u8; 2];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            i16::from_le_bytes(b)
        } else {
            i16::from_be_bytes(b)
        })
    }
    fn read_data_i32(&mut self) -> std::io::Result<i32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            i32::from_le_bytes(b)
        } else {
            i32::from_be_bytes(b)
        })
    }
    fn read_data_u16(&mut self) -> std::io::Result<u16> {
        let mut b = [0u8; 2];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }
    fn read_data_u32(&mut self) -> std::io::Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }
    fn read_data_f32(&mut self) -> std::io::Result<f32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            f32::from_le_bytes(b)
        } else {
            f32::from_be_bytes(b)
        })
    }
    fn read_data_f64(&mut self) -> std::io::Result<f64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b)?;
        Ok(if self.le {
            f64::from_le_bytes(b)
        } else {
            f64::from_be_bytes(b)
        })
    }
    fn read_data_u8(&mut self) -> std::io::Result<u8> {
        self.read_u8()
    }
    fn read_data_i8(&mut self) -> std::io::Result<i8> {
        Ok(self.read_u8()? as i8)
    }

    /// Read a scalar value given its DM type code, using the declared payload byte order.
    fn read_scalar(&mut self, type_code: u32) -> std::io::Result<DmValue> {
        match type_code {
            DM_TYPE_INT16 => Ok(DmValue::Int(self.read_data_i16()? as i64)),
            DM_TYPE_UINT16 => Ok(DmValue::Uint(self.read_data_u16()? as u64)),

            DM_TYPE_INT32 => Ok(DmValue::Int(self.read_data_i32()? as i64)),
            DM_TYPE_UINT32 => Ok(DmValue::Uint(self.read_data_u32()? as u64)),
            DM_TYPE_FLOAT32 => Ok(DmValue::Float(self.read_data_f32()? as f64)),
            DM_TYPE_FLOAT64 => Ok(DmValue::Float(self.read_data_f64()?)),
            DM_TYPE_INT8 => Ok(DmValue::Int(self.read_data_i8()? as i64)),
            DM_TYPE_UINT8 => Ok(DmValue::Uint(self.read_data_u8()? as u64)),
            DM_TYPE_CHAR => Ok(DmValue::Uint(self.read_data_u8()? as u64)),
            DM_TYPE_INT64 => {
                let mut b = [0u8; 8];
                self.r.read_exact(&mut b)?;
                Ok(DmValue::Int(if self.le {
                    i64::from_le_bytes(b)
                } else {
                    i64::from_be_bytes(b)
                }))
            }
            DM_TYPE_UINT64 => {
                let mut b = [0u8; 8];
                self.r.read_exact(&mut b)?;
                Ok(DmValue::Uint(if self.le {
                    u64::from_le_bytes(b)
                } else {
                    u64::from_be_bytes(b)
                }))
            }
            other => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported DM scalar type {other}"),
            )),
        }
    }

    fn type_size(type_code: u32) -> usize {
        match type_code {
            DM_TYPE_INT8 | DM_TYPE_UINT8 | DM_TYPE_CHAR => 1,
            DM_TYPE_INT16 | DM_TYPE_UINT16 => 2,
            DM_TYPE_INT32 | DM_TYPE_UINT32 | DM_TYPE_FLOAT32 => 4,
            DM_TYPE_FLOAT64 | DM_TYPE_INT64 | DM_TYPE_UINT64 => 8,
            _ => 4,
        }
    }

    // Keep UTF-16 decoding restricted to properties consumed by the reader.
    // Other arrays can contain large, unrelated binary datasets.
    fn uses_string_value(&self, label: &str) -> bool {
        matches!(
            label,
            "Units"
                | "Scale"
                | "Microscope Info"
                | "Name"
                | "DataType"
                | "Stage X"
                | "Stage Y"
                | "Stage Z"
                | "LowLimit"
                | "Acquisition Start Time (epoch)"
                | "Voltage"
                | "Indicated Magnification"
                | "Gamma"
                | "Sample Time"
        ) || label.starts_with("xPos")
            || label.starts_with("yPos")
            || label.starts_with("Specimen position")
            || (self.capture_overlays
                && matches!(
                    label,
                    "Text" | "AnnotationType" | "Rectangle" | "ForegroundColor" | "FontSize"
                ))
    }

    /// Parse a tag leaf data block.
    fn parse_tag_data(&mut self, label: &str, dimension: bool) -> std::io::Result<DmValue> {
        self.skip_dm4_padding()?;
        self.skip_dm4_padding()?;

        // "%%%%"  (4 bytes delimiter)
        let mut delim = [0u8; 4];
        self.r.read_exact(&mut delim)?;

        self.skip_dm4_padding()?;
        let n_info = self.read_be_u32()?;
        self.skip_dm4_padding()?;
        let data_type = self.read_be_u32()?;

        match n_info {
            0 => Ok(DmValue::Skipped),
            1 => self.read_scalar(data_type),
            2 => {
                self.skip_dm4_padding()?;
                let len = self.read_be_u32()? as usize;
                if len as u64 > self.file_len.saturating_sub(self.r.stream_position()?) {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                // Java reads every string for global metadata. Bound unused
                // text by Java's 8192-character original-metadata limit.
                if !dimension
                    && !self.uses_string_value(label)
                    && !(self.global.is_some() && len <= 8192)
                {
                    self.skip_bytes(len as u64)?;
                    return Ok(DmValue::Skipped);
                }
                let mut bytes = vec![0u8; len];
                self.r.read_exact(&mut bytes)?;
                // GatanReader removes NULs before interpreting tag values.
                // A padded "nm" must still be converted to micrometres.
                bytes.retain(|&b| b != 0);
                let text = String::from_utf8(bytes).unwrap_or_else(|e| {
                    if label == "Units" {
                        // Older strings use single-byte µ and Å.
                        e.into_bytes().into_iter().map(char::from).collect()
                    } else {
                        String::from_utf8_lossy(e.as_bytes()).into_owned()
                    }
                });
                Ok(DmValue::Str(text))
            }
            3 if data_type == DM_TYPE_ARRAY => {
                self.skip_dm4_padding()?;
                let elem_type = self.read_be_u32()?;
                let elem_count = self.read_count()?;
                let total_bytes = elem_count
                    .checked_mul(Self::type_size(elem_type) as u64)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "DM array byte overflow",
                        )
                    })?;
                let pos = self.r.stream_position()?;
                let len = self.file_len;
                if total_bytes > len.saturating_sub(pos) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "DM array length exceeds remaining file bytes",
                    ));
                }

                if label == "Data" {
                    let offset = self.r.stream_position()?;
                    self.skip_bytes(total_bytes)?;
                    Ok(DmValue::Bytes {
                        offset,
                        len: total_bytes,
                    })
                } else if elem_type == DM_TYPE_UINT16
                    && (dimension
                        || self.uses_string_value(label)
                        || (self.global.is_some() && elem_count <= 8192))
                {
                    // DigitalMicrograph encodes strings as arrays of UTF-16 code units.

                    let mut words = (0..elem_count)
                        .map(|_| self.read_data_u16())
                        .collect::<std::io::Result<Vec<_>>>()?;
                    words.retain(|&word| word != 0);
                    Ok(DmValue::Str(String::from_utf16_lossy(&words)))
                } else {
                    self.skip_bytes(total_bytes)?;
                    Ok(DmValue::Skipped)
                }
            }
            _ if data_type == DM_TYPE_STRUCT => {
                self.skip_bytes(4)?;
                self.skip_dm4_padding()?;
                self.skip_dm4_padding()?;

                let field_types = self.read_field_types()?;
                let mut fields = Vec::with_capacity(field_types.len());
                for (i, type_code) in field_types.into_iter().enumerate() {
                    let val = self.read_scalar(type_code)?;
                    fields.push((format!("field{}", i), val));
                }
                Ok(DmValue::Group(fields))
            }
            _ if data_type == DM_TYPE_ARRAY => {
                self.skip_dm4_padding()?;
                let nested_type = self.read_be_u32()?;
                // Unused structured metadata must still be consumed before
                // reading the next tag, which may contain the image itself.
                let width = match nested_type {
                    DM_TYPE_STRUCT => {
                        self.skip_bytes(if self.dm4 { 12 } else { 4 })?;
                        self.read_field_types()?
                            .into_iter()
                            .map(|t| Self::type_size(t) as u64)
                            .sum()
                    }
                    DM_TYPE_STRING => self.read_count()?,
                    DM_TYPE_ARRAY => {
                        self.skip_dm4_padding()?;
                        let element = self.read_be_u32()?;
                        self.read_count()?
                            .checked_mul(Self::type_size(element) as u64)
                            .ok_or(std::io::ErrorKind::InvalidData)?
                    }
                    _ => return Err(std::io::ErrorKind::InvalidData.into()),
                };
                let bytes = width
                    .checked_mul(self.read_count()?)
                    .ok_or(std::io::ErrorKind::InvalidData)?;
                let offset = self.r.stream_position()?;
                if bytes > self.file_len.saturating_sub(offset) {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                self.skip_bytes(bytes)?;
                if label == "Data" {
                    Ok(DmValue::Bytes { offset, len: bytes })
                } else {
                    Ok(DmValue::Skipped)
                }
            }
            _ => Ok(DmValue::Skipped),
        }
    }

    fn read_count(&mut self) -> std::io::Result<u64> {
        if self.dm4 {
            self.read_be_u64()
        } else {
            self.read_be_u32().map(u64::from)
        }
    }

    fn read_field_types(&mut self) -> std::io::Result<Vec<u32>> {
        let n = self.read_be_u32()?;
        let width = if self.dm4 { 16 } else { 8 };
        if u64::from(n) * width > self.file_len.saturating_sub(self.r.stream_position()?) {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        (0..n)
            .map(|_| {
                self.skip_bytes(width - 4)?;
                self.read_be_u32()
            })
            .collect()
    }

    /// Parse a TagGroup (branch node). `parent` is the name of the enclosing
    /// group (for Scale/Units physical-size detection), like Java's `parent`.
    fn parse_tag_group(
        &mut self,
        depth: usize,
        parent: &str,
        in_montage: bool,
    ) -> std::io::Result<DmValue> {
        // A DM3 group has no byte length. Returning a placeholder here
        // leaves its body at the cursor and corrupts all following siblings.
        // Allow deeply nested acquisition metadata while bounding recursion.
        if depth > 64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Gatan tag group nesting exceeds 64 levels",
            ));
        }
        // Java GatanReader.parseTags: a group whose parent is "Montage" marks the
        // file as a montage (foundMontage = true).
        let in_montage = in_montage || parent == "Montage";
        self.found_montage |= in_montage;
        let _is_sorted = self.read_u8()?;
        let _is_open = self.read_u8()?;
        self.skip_dm4_padding()?;
        if depth > 0 {
            self.skip_dm4_padding()?;
            self.skip_dm4_padding()?;
        }
        let n_tags = self.read_be_u32()? as u64;

        let stream_len = self.file_len;
        let mut entries = Vec::new();
        // Scale and Units are siblings in each calibration group. A unit
        // preceding its scale must never fill a missing unit on another axis.
        let first_scale = self.pixel_sizes.len();
        let stage_start = (in_montage && parent == "Stage Position").then_some(self.stage_count);
        let mut pending_unit = None;
        let mut pending_scale = None;
        // Java uses a `for (int i; i<numTags; i++)` loop where type-23 tags do
        // `i--` to re-read the index; mirror that with an explicit counter.
        let mut i: u64 = 0;
        while i < n_tags {
            // Java: if (in.getFilePointer() + 3 >= in.length()) break;
            if self.r.stream_position()? + 3 >= stream_len {
                break;
            }

            let tag_type = self.read_u8()?;

            // Java GatanReader.java:637-640: type 23 tags consume only 5 bytes
            // and re-read the same index (i--), instead of carrying a name.
            if tag_type == 23 {
                self.skip_bytes(5)?;
                continue;
            }

            let name_len = self.read_be_u16()? as usize;
            let mut name_bytes = vec![0u8; name_len];
            self.r.read_exact(&mut name_bytes)?;
            // Java readByteToString maps each byte to a char, so legacy
            // labels such as "Emission Current (\xb5A)" use Latin-1.
            let name = String::from_utf8(name_bytes)
                .unwrap_or_else(|e| e.into_bytes().into_iter().map(char::from).collect());

            let val = match tag_type {
                // Java passes the group's label as the new parent, but keeps the
                // current parent when the label is empty (GatanReader.java:633).
                20 => {
                    let child_parent = if name.is_empty() {
                        parent
                    } else {
                        name.as_str()
                    };
                    self.parse_tag_group(depth + 1, child_parent, in_montage)?
                }
                21 => self.parse_tag_data(&name, parent == "Dimensions")?, // leaf
                _ => DmValue::Skipped,
            };

            // Java dispatches only tags with a value. A "Microscope Info"
            // group must not erase a preceding text leaf, and skipping a
            // binary array must not synthesize a zero-valued property.
            if tag_type != 21 || matches!(val, DmValue::Skipped) {
                entries.push((name, val));
                i += 1;
                continue;
            }

            // Capture annotation ROI shapes, mirroring the first if/else-if
            // chain in GatanReader.parseTags (GatanReader.java:651-688). This is
            // an independent dispatch from the named-field one below — Java runs
            // both for the same leaf — so it is called separately here.
            if self.capture_overlays {
                self.capture_roi_shape(parent, &name, &val);
            }

            // Capture named scalar/string leaf data fields, mirroring the
            // special-case label dispatch in GatanReader.parseTags
            // (GatanReader.java:719-749, 689-704). Java keys off the leaf's
            // stringified `value`; we read the typed DmValue directly.
            self.capture_named_field(&name, &val, stage_start);

            // GatanReader.parseTags: addGlobalMeta(labelString, value) with
            // NULs removed. Dimension sizes have no value. Like Java's
            // original-metadata filter, keys need a letter and string
            // values must not be blank.
            if let Some(global) = &mut self.global {
                let value = match &val {
                    _ if parent == "Dimensions" && name.is_empty() => None,
                    DmValue::Int(v) => Some(MetadataValue::Int(*v)),
                    DmValue::Uint(v) => Some(match i64::try_from(*v) {
                        Ok(v) => MetadataValue::Int(v),
                        Err(_) => MetadataValue::Float(*v as f64),
                    }),
                    DmValue::Float(v) => Some(MetadataValue::Float(*v)),
                    DmValue::Str(text) if !text.trim().is_empty() => {
                        Some(MetadataValue::String(text.clone()))
                    }
                    DmValue::Group(fields) => Some(MetadataValue::String(
                        fields
                            .iter()
                            .filter_map(|(_, v)| v.as_f64())
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join(", "),
                    )),
                    _ => None,
                };
                if let Some(value) = value {
                    if name.chars().any(|c| c.is_ascii_alphabetic()) {
                        global.insert(name.trim().to_owned(), value);
                    }
                }
            }

            // Physical pixel sizes: GatanReader collects "Scale" leaves whose
            // parent group is "Dimension" (validPhysicalSize), then "Units"
            // leaves, keeping units aligned with each axis.
            let valid_physical_size = parent == "Dimension"
                || ((self.pixel_sizes.len() == 4
                    || self.units.len() == 4
                    || pending_scale.is_some())
                    && parent == "2");
            if valid_physical_size {
                if name == "Scale" {
                    if let Some(v) = val.as_f64() {
                        pending_scale = pending_unit.is_none().then_some(self.pixel_sizes.len());
                        self.units.push(pending_unit.take().unwrap_or_default());
                        self.pixel_sizes.push(v);
                    }
                } else if name == "Units" {
                    if let DmValue::Str(s) = &val {
                        if let Some(index) = pending_scale.take() {
                            self.units[index] = s.clone();
                        } else {
                            pending_unit = Some(s.clone());
                        }
                    }
                }
            }

            entries.push((name, val));
            i += 1;
        }
        if let Some(start) = stage_start {
            // Count an empty tile once, but don't count the enclosing
            // Stage Position container again after its unnamed children.
            self.stage_count = self
                .stage_count
                .max(start + 1)
                .max(self.stage_x.len())
                .max(self.stage_y.len())
                .max(self.stage_z.len());
        }
        let group = DmValue::Group(entries);
        if parent == "ImageData" && first_scale < self.pixel_sizes.len() {
            if let Some(DmValue::Bytes { offset, .. }) = group.get("Data") {
                self.image_scales
                    .push((*offset, first_scale..self.pixel_sizes.len()));
            }
        }
        Ok(group)
    }

    /// Stringify a leaf value the way GatanReader does before `addGlobalMeta`
    /// (NUL characters stripped). Used for the string-valued tags ("Microscope
    /// Info") and as a uniform source for numeric parsing.
    fn leaf_string(val: &DmValue) -> Option<String> {
        match val {
            DmValue::Str(s) => Some(s.clone()),
            DmValue::Int(v) => Some(v.to_string()),
            DmValue::Uint(v) => Some(v.to_string()),
            DmValue::Float(v) => Some(v.to_string()),
            _ => None,
        }
    }

    /// Extract the comma-separated component values of a struct leaf, the way
    /// GatanReader builds the joined `value` string for struct tags and then
    /// `value.split(",")`s it (GatanReader.java:584-591, 666-670, 676-679).
    ///
    /// "Rectangle" and "ForegroundColor" are DM structs, so in our parser they
    /// arrive as `DmValue::Group`; a comma-joined string fallback mirrors Java's
    /// purely string-based handling.
    fn struct_values(val: &DmValue) -> Vec<f64> {
        match val {
            DmValue::Group(fields) => fields.iter().filter_map(|(_, v)| v.as_f64()).collect(),
            DmValue::Str(s) => s
                .split(',')
                .filter_map(|p| p.trim().parse::<f64>().ok())
                .collect(),
            _ => val.as_f64().into_iter().collect(),
        }
    }

    /// Mirror of the annotation-ROI dispatch in GatanReader.parseTags
    /// (GatanReader.java:651-688). Shapes are accumulated into `self.shapes`:
    /// an "AnnotationType" leaf under an "AnnotationGroupList"/"DocumentObjectList"
    /// group starts a new shape; subsequent "Rectangle"/"Text"/"ForegroundColor"
    /// leaves mutate the most recent shape; a "FontSize" leaf under a
    /// "TextFormat" group sets its font size.
    fn capture_roi_shape(&mut self, parent: &str, label: &str, val: &DmValue) {
        if parent == "AnnotationGroupList" || parent == "DocumentObjectList" {
            // A new ROI begins at the AnnotationType leaf; otherwise we edit the
            // most recently started shape (Java: `shape = shapes.get(last)`).
            if label == "AnnotationType" {
                if let Some(v) = val.as_f64() {
                    self.shapes.push(RoiShape {
                        type_code: v as i32,
                        ..Default::default()
                    });
                }
                return;
            }
            let shape = match self.shapes.last_mut() {
                Some(s) => s,
                None => return,
            };
            match label {
                "Rectangle" => {
                    // value.split(",") → y1, x1, y2, x2 (GatanReader.java:666-670).
                    let pts = Self::struct_values(val);
                    if pts.len() >= 4 {
                        shape.y1 = pts[0];
                        shape.x1 = pts[1];
                        shape.y2 = pts[2];
                        shape.x2 = pts[3];
                    }
                }
                "Text" => {
                    shape.text = Self::leaf_string(val);
                }
                "ForegroundColor" => {
                    // value.split(",") → red, green, blue (& 0xff each).
                    let colors = Self::struct_values(val);
                    if colors.len() >= 3 {
                        shape.stroke_color = Some((
                            (colors[0] as i32 & 0xff) as u8,
                            (colors[1] as i32 & 0xff) as u8,
                            (colors[2] as i32 & 0xff) as u8,
                        ));
                    }
                }
                _ => {}
            }
        } else if parent == "TextFormat" && label == "FontSize" {
            // FontSize applies to the most recently started shape
            // (GatanReader.java:683-688).
            if let (Some(shape), Some(v)) = (self.shapes.last_mut(), val.as_f64()) {
                shape.font_size = Some(v);
            }
        }
    }

    /// Mirror of the named-label dispatch in GatanReader.parseTags
    /// (GatanReader.java:719-749 and the montage Stage Position block at
    /// 689-704). One Rust branch per Java `else if` branch; field names match
    /// the Java member variables.
    fn capture_named_field(&mut self, label: &str, val: &DmValue, stage_start: Option<usize>) {
        // Montage stage positions: "Stage X/Y/Z" leaves under a "Stage Position"
        // group within the montage. A separate microscope Stage Position
        // group can occur either before or after the montage.
        // Only these three labels belong to the tile coordinates. Other
        // properties in this group still go through Java's named dispatch.
        let stage_values = match label {
            "Stage X" => Some(&mut self.stage_x),
            "Stage Y" => Some(&mut self.stage_y),
            "Stage Z" => Some(&mut self.stage_z),
            _ => None,
        };
        if let (Some(stage_start), Some(values)) = (stage_start, stage_values) {
            if let Some(v) = val.as_f64() {
                // A missing coordinate in an earlier Stage Position
                // group must not shift this value to the previous tile.
                // Repeated coordinates within one group still append.
                if values.len() < stage_start {
                    values.resize(stage_start, f64::NAN);
                }
                values.push(v);
            }
            return;
        }

        match label {
            "LowLimit" => {
                if let Some(v) = val.as_f64() {
                    self.signed = v < 0.0;
                }
            }
            "Acquisition Start Time (epoch)" => {
                if let Some(v) = val.as_f64() {
                    self.timestamp = Some(v as i64);
                }
            }
            "Voltage" => {
                if let Some(v) = val.as_f64() {
                    self.voltage = Some(v);
                }
            }
            "Microscope Info" => {
                self.info = Self::leaf_string(val);
            }
            "Indicated Magnification" => {
                if let Some(v) = val.as_f64() {
                    self.mag = Some(v);
                }
            }
            "Gamma" => {
                if let Some(v) = val.as_f64() {
                    self.gamma = Some(v);
                }
            }
            "Sample Time" => {
                if let Some(v) = val.as_f64() {
                    self.sample_time = Some(v);
                }
            }
            _ => {
                // Java uses startsWith for the position tags.
                if label.starts_with("xPos") {
                    if let Some(v) = val.as_f64() {
                        self.pos_x = Some(v);
                    }
                } else if label.starts_with("yPos") {
                    if let Some(v) = val.as_f64() {
                        self.pos_y = Some(v);
                    }
                } else if label.starts_with("Specimen position") {
                    if let Some(v) = val.as_f64() {
                        self.pos_z = Some(v);
                    }
                }
            }
        }
    }
}

// ── Parsed image info ─────────────────────────────────────────────────────────
struct DmImage {
    width: u32,
    height: u32,
    depth: u32, // Z planes
    axis_count: usize,
    axis_sizes: Option<[Option<f64>; 3]>,
    dm_data_type: i32,
    pixel_data_offset: u64,
    pixel_data_len: u64,
    name: String,
}

fn find_image_data(root: &DmValue) -> Result<DmImage> {
    // Navigate: root → "ImageList" → last entry with image data.
    let image_list = root
        .get("ImageList")
        .ok_or_else(|| BioFormatsError::Format("DM3/DM4: ImageList missing".into()))?;
    let entries = image_list
        .as_group()
        .ok_or_else(|| BioFormatsError::Format("DM3/DM4: ImageList is not a group".into()))?;

    // GatanReader keeps the last "Data" tag (and the last Dimensions and
    // DataType) it parses, so the last ImageList entry wins; entry 0 is
    // usually the thumbnail. Search from the end.
    for (_, image_entry) in entries.iter().rev() {
        if let Some(result) = extract_image(image_entry)? {
            return Ok(result);
        }
    }
    Err(BioFormatsError::Format(
        "DM3/DM4: could not find image data in tag tree".into(),
    ))
}

fn extract_image(entry: &DmValue) -> Result<Option<DmImage>> {
    let img_data = match entry.get("ImageData") {
        Some(value) => value,
        None => return Ok(None),
    };

    // Get dimensions
    let dims = img_data.get("Dimensions").ok_or_else(|| {
        BioFormatsError::UnsupportedFormat("Gatan DM ImageData has no Dimensions".into())
    })?;
    let dim_entries = dims.as_group().ok_or_else(|| {
        BioFormatsError::UnsupportedFormat("Gatan DM Dimensions is not a group".into())
    })?;
    let width = dim_entries
        .first()
        .and_then(|(_, v)| v.as_u64())
        .ok_or_else(|| BioFormatsError::UnsupportedFormat("Gatan DM width missing".into()))?;
    let height = dim_entries
        .get(1)
        .and_then(|(_, v)| v.as_u64())
        .ok_or_else(|| BioFormatsError::UnsupportedFormat("Gatan DM height missing".into()))?;
    // Every dimension after XY indexes a separate plane. Discarding a
    // fourth dimension makes the byte-count heuristic widen each sample.
    // Flatten these axes in storage order without inventing time units.
    let depth = dim_entries.iter().skip(2).try_fold(1u64, |n, (_, dim)| {
        dim.as_u64()
            .and_then(|d| n.checked_mul(d))
            .ok_or_else(|| BioFormatsError::Format("Gatan DM invalid stack dimensions".into()))
    })?;
    if width == 0 || height == 0 || depth == 0 {
        return Err(BioFormatsError::UnsupportedFormat(
            "Gatan DM image has non-positive dimensions".into(),
        ));
    }
    let width = u32::try_from(width)
        .map_err(|_| BioFormatsError::Format("Gatan DM width overflows".into()))?;
    let height = u32::try_from(height)
        .map_err(|_| BioFormatsError::Format("Gatan DM height overflows".into()))?;
    let depth = u32::try_from(depth)
        .map_err(|_| BioFormatsError::Format("Gatan DM depth overflows".into()))?;

    // Get data type
    let dm_data_type = i32::try_from(
        img_data
            .get("DataType")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| {
                BioFormatsError::UnsupportedFormat("Gatan DM ImageData has no DataType".into())
            })?,
    )
    .map_err(|_| BioFormatsError::Format("Gatan DM data type overflows".into()))?;

    // Get pixel data
    let data_tag = img_data.get("Data").ok_or_else(|| {
        BioFormatsError::UnsupportedFormat("Gatan DM ImageData has no Data".into())
    })?;
    let (pixel_data_offset, pixel_data_len) = match data_tag {
        DmValue::Bytes { offset, len } => (*offset, *len),
        _ => return Ok(None),
    };

    // Get image name
    let name = entry
        .get("Name")
        .and_then(|v| {
            if let DmValue::Str(s) = v {
                Some(s.clone())
            } else {
                None
            }
        })
        .unwrap_or_default();

    Ok(Some(DmImage {
        width,
        height,
        depth,
        axis_count: dim_entries.len(),
        axis_sizes: image_axis_sizes(img_data),
        dm_data_type,
        pixel_data_offset,
        pixel_data_len,
        name,
    }))
}

/// A structured Dimension list belongs to one ImageData. Its order is
/// authoritative even if a scale is missing, Y and Z have the same value,
/// or a different ImageList entry supplies thumbnail calibrations.
fn image_axis_sizes(image: &DmValue) -> Option<[Option<f64>; 3]> {
    let axes = image
        .get("Calibrations")
        .and_then(|c| c.get("Dimension"))
        .or_else(|| image.get("Dimension"))?
        .as_group()?;
    if axes.is_empty() || axes.iter().any(|(_, axis)| axis.as_group().is_none()) {
        // Flat Scale/Units leaves need the legacy heuristic.
        return None;
    }
    let mut sizes = [None; 3];
    for (index, (label, axis)) in axes.iter().enumerate() {
        let index = label.parse::<usize>().unwrap_or(index);
        if let Some(size) = sizes.get_mut(index) {
            let unit = match axis.get("Units") {
                Some(DmValue::Str(s)) => s.as_str(),
                _ => "",
            };
            *size = axis
                .get("Scale")
                .and_then(DmValue::as_f64)
                .and_then(|v| dm_length_um(v, unit));
        }
    }
    Some(sizes)
}

/// Select the physical pixel sizes (X, Y, Z) from the collected `Scale` values,
/// porting GatanReader.initFile's index heuristic (GatanReader.java:282-330).
///
/// Convert selected scales to the crate's OME convention of micrometres.
fn select_physical_sizes(
    pixel_sizes: &[f64],
    units: &[String],
    size_y: u32,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    const EPSILON: f64 = 1e-10; // loci.common.Constants.EPSILON
    let n = pixel_sizes.len();
    let mut index: usize = 0;
    if n > 4 {
        index = n - 3;
    } else if n == 4 && (pixel_sizes[0] - 1.0).abs() < EPSILON {
        index = n - 2;
    }
    if index + 2 < n && (pixel_sizes[index + 1] - pixel_sizes[index + 2]).abs() < EPSILON {
        if (pixel_sizes[index] - pixel_sizes[index + 1]).abs() > EPSILON && size_y > 1 {
            index += 1;
        }
    }

    if index + 1 >= n {
        return (None, None, None);
    }
    ordered_physical_sizes(
        &pixel_sizes[index..],
        units.get(index..).unwrap_or_default(),
    )
}

fn ordered_physical_sizes(
    pixel_sizes: &[f64],
    units: &[String],
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let size = |i: usize| {
        dm_length_um(
            *pixel_sizes.get(i)?,
            units.get(i).map(String::as_str).unwrap_or_default(),
        )
    };
    (size(0), size(1), size(2))
}

fn dm_length_um(v: f64, unit: &str) -> Option<f64> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    // Keep the legacy micrometre default for absent units. A supplied
    // unit must identify a length, since diffraction, spectrum and time
    // axes can have arbitrary non-spatial calibrations.
    let factor = match unit.trim() {
        "" | "um" | "μm" => 1.0,
        "Å" | "Angstrom" => 1e-4,
        unit => crate::common::ome_metadata::microns_per_unit(unit)?,
    };
    let size = v * factor;
    (size.is_finite() && size > 0.).then_some(size)
}

/// Derive the channel acquisition mode from the "Microscope Info" string,
/// porting GatanReader.initFile (GatanReader.java:344-361). The info string is
/// split on '(' and the token starting with "Mode" yields the mode word; "TEM"
/// is remapped to "Other". Returns `None` when no Mode token is present.
fn acquisition_mode_from_info(info: Option<&str>) -> Option<String> {
    // As in Java the last mode wins. A "Model" field is unrelated.
    info?.rsplit('(').find_map(|token| {
        let mut words = token.split(')').next()?.split_whitespace();
        if words.next()? != "Mode" {
            return None;
        }
        let mode = words.next()?;
        Some(if mode == "TEM" { "Other" } else { mode }.to_owned())
    })
}

// OME-XML 2016-06 AcquisitionMode has no electron microscopy values
// such as STEM. Keep the vendor mode on the reader and in Microscope Info.
fn ome_acquisition_mode(mode: &str) -> &'static str {
    const MODES: &[&str] = &[
        "WideField",
        "LaserScanningConfocalMicroscopy",
        "SpinningDiskConfocal",
        "SlitScanConfocal",
        "MultiPhotonMicroscopy",
        "StructuredIllumination",
        "SingleMoleculeImaging",
        "TotalInternalReflection",
        "FluorescenceLifetime",
        "SpectralImaging",
        "FluorescenceCorrelationSpectroscopy",
        "NearFieldScanningOpticalMicroscopy",
        "SecondHarmonicGenerationImaging",
        "PALM",
        "STORM",
        "STED",
        "TIRF",
        "FSM",
        "LCM",
        "BrightField",
        "SweptFieldConfocal",
        "SPIM",
    ];
    MODES
        .iter()
        .copied()
        .find(|m| m.eq_ignore_ascii_case(mode))
        .unwrap_or("Other")
}

/// Convert the parsed annotation `RoiShape`s into OME ROIs, porting the ROI
/// emission switch in GatanReader.initFile (GatanReader.java:397-460).
///
/// Each shape becomes one `OmeROI` containing a single shape. The mapping is:
/// LINE→Line, RECTANGLE→Rectangle (width/height = x2-x1, y2-y1), ELLIPSE→
/// Ellipse (centre = x1+rx, y1+ry; radii = (x2-x1)/2, (y2-y1)/2), TEXT→Label.
/// Unknown type codes are skipped, exactly as Java logs and skips them.
fn roi_shapes_to_ome_rois(shapes: &[RoiShape]) -> Vec<crate::common::ome_metadata::OmeROI> {
    use crate::common::ome_metadata::{create_lsid, OmeROI, OmeShape};
    let mut rois = Vec::new();
    // Java increments `nextROI` only for emitted shapes, and uses it both as the
    // ROI index and as the ROI/Shape LSID index.
    let mut next_roi: usize = 0;
    for shape in shapes {
        let ome_shape = match shape.type_code {
            SHAPE_LINE => OmeShape::Line {
                x1: shape.x1,
                y1: shape.y1,
                x2: shape.x2,
                y2: shape.y2,
                the_z: None,
                the_t: None,
                the_c: None,
            },
            SHAPE_TEXT => OmeShape::Label {
                text: shape.text.clone(),
                font_size: shape.font_size,
                stroke_width: None,
                x: shape.x1,
                y: shape.y1,
                the_z: None,
                the_t: None,
                the_c: None,
            },
            SHAPE_ELLIPSE => {
                let radius_x = (shape.x2 - shape.x1) / 2.0;
                let radius_y = (shape.y2 - shape.y1) / 2.0;
                OmeShape::Ellipse {
                    x: shape.x1 + radius_x,
                    y: shape.y1 + radius_y,
                    radius_x,
                    radius_y,
                    the_z: None,
                    the_t: None,
                    the_c: None,
                }
            }
            SHAPE_RECTANGLE => OmeShape::Rectangle {
                x: shape.x1,
                y: shape.y1,
                width: shape.x2 - shape.x1,
                height: shape.y2 - shape.y1,
                the_z: None,
                the_t: None,
                the_c: None,
            },
            // Java logs "Unknown ROI type" and emits nothing.
            _ => continue,
        };
        rois.push(OmeROI {
            id: Some(create_lsid("ROI", &[next_roi])),
            name: shape.text.clone(),
            shapes: vec![ome_shape],
        });
        next_roi += 1;
    }
    rois
}

// ── Reader ────────────────────────────────────────────────────────────────────

pub struct GatanReader {
    file: Option<File>,
    level: MetadataLevel,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixel_data_offset: u64,
    pixel_data_len: u64,
    dm_data_type: i32,
    /// OME PhysicalSize{X,Y,Z} derived from the "Scale" tags (micrometres value).
    physical_size_x: Option<f64>,
    physical_size_y: Option<f64>,
    physical_size_z: Option<f64>,
    // ── Data fields mirroring GatanReader's Java member variables ──
    /// DM file `version` (3 or 4), from the header.
    version: i32,
    /// `mag` — objective nominal magnification ("Indicated Magnification").
    mag: Option<f64>,
    /// `voltage` — detector settings voltage in volts ("Voltage").
    voltage: Option<f64>,
    /// `gamma` — display gamma ("Gamma").
    gamma: Option<f64>,
    /// `timestamp` — acquisition start time, epoch seconds.
    timestamp: Option<i64>,
    /// `signed` — whether pixels are signed (from "LowLimit").
    signed: bool,
    /// `sampleTime` — plane exposure time in seconds ("Sample Time").
    sample_time: Option<f64>,
    /// `posX`/`posY`/`posZ` — single-image plane stage positions.
    pos_x: Option<f64>,
    pos_y: Option<f64>,
    pos_z: Option<f64>,
    /// `foundMontage` — whether a "Montage" group was present.
    found_montage: bool,
    /// `stageX`/`stageY`/`stageZ` — per-tile montage stage positions.
    stage_x: Vec<f64>,
    stage_y: Vec<f64>,
    stage_z: Vec<f64>,
    /// Acquisition mode derived from `info` ("Microscope Info"), per Java.
    acquisition_mode: Option<String>,
    /// `shapes` — annotation ROIs parsed from the DM tag tree
    /// (GatanReader.java:113), emitted as OME ROIs in `ome_metadata`.
    shapes: Vec<RoiShape>,
    current_series: usize,
    montage_series_count: usize,
}

impl GatanReader {
    pub fn new() -> Self {
        GatanReader {
            file: None,
            level: MetadataLevel::All,
            path: None,
            meta: None,
            pixel_data_offset: 0,
            pixel_data_len: 0,
            dm_data_type: 23,
            physical_size_x: None,
            physical_size_y: None,
            physical_size_z: None,
            version: 0,
            mag: None,
            voltage: None,
            gamma: None,
            timestamp: None,
            signed: false,
            sample_time: None,
            pos_x: None,
            pos_y: None,
            pos_z: None,
            found_montage: false,
            stage_x: Vec::new(),
            stage_y: Vec::new(),
            stage_z: Vec::new(),
            acquisition_mode: None,
            shapes: Vec::new(),
            current_series: 0,
            montage_series_count: 1,
        }
    }
}

impl GatanReader {
    /// DM file format version (3 or 4), from the header.
    pub fn version(&self) -> i32 {
        self.version
    }
    /// Objective nominal magnification ("Indicated Magnification" tag).
    pub fn magnification(&self) -> Option<f64> {
        self.mag
    }
    /// Detector voltage in volts ("Voltage" tag).
    pub fn voltage(&self) -> Option<f64> {
        self.voltage
    }
    /// Display gamma ("Gamma" tag).
    pub fn gamma(&self) -> Option<f64> {
        self.gamma
    }
    /// Acquisition start time, epoch seconds ("Acquisition Start Time (epoch)").
    pub fn timestamp(&self) -> Option<i64> {
        self.timestamp
    }
    /// Whether the pixel data is signed (from the "LowLimit" tag).
    pub fn is_signed(&self) -> bool {
        self.signed
    }
    /// Plane exposure / sample time in seconds ("Sample Time" tag).
    pub fn sample_time(&self) -> Option<f64> {
        self.sample_time
    }
    /// Single-image stage position (reference-frame units).
    pub fn position(&self) -> (Option<f64>, Option<f64>, Option<f64>) {
        (self.pos_x, self.pos_y, self.pos_z)
    }
    /// Whether a "Montage" tag group was present.
    pub fn found_montage(&self) -> bool {
        self.found_montage
    }
    /// Per-tile montage stage positions (X, Y, Z lists). Missing entries
    /// within a list are NaN. Trailing missing entries are omitted.
    pub fn stage_positions(&self) -> (&[f64], &[f64], &[f64]) {
        (&self.stage_x, &self.stage_y, &self.stage_z)
    }
    /// Channel acquisition mode derived from "Microscope Info".
    pub fn acquisition_mode(&self) -> Option<&str> {
        self.acquisition_mode.as_deref()
    }
}

impl Default for GatanReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for GatanReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("dm3") | Some("dm4"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.len() < 4 {
            return false;
        }
        // Java GatanReader.isThisType reads only the first big-endian int.
        let v = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        matches!(v, 3 | 4)
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.level = options.level;
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let f = File::open(path).map_err(BioFormatsError::Io)?;
        let file_len = f.metadata()?.len();
        let mut r = BufReader::new(f);
        let mut header = [0u8; 16];
        r.read_exact(&mut header)?;

        let version = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        if version != 3 && version != 4 {
            return Err(BioFormatsError::Format("invalid header".into()));
        }
        let dm4 = version == 4;

        // The flag describes payloads only. Structural fields stay big-endian.
        let bo_off = if dm4 { 12 } else { 8 };
        let byte_order = u32::from_be_bytes([
            header[bo_off],
            header[bo_off + 1],
            header[bo_off + 2],
            header[bo_off + 3],
        ]);

        let le = byte_order != 0;
        let mut dm = DmReader {
            stage_count: 0,
            capture_overlays: self.level == MetadataLevel::All,
            global: (self.level != MetadataLevel::Minimal).then(HashMap::new),
            r,
            file_len,
            dm4,
            le,
            pixel_sizes: Vec::new(),
            units: Vec::new(),
            image_scales: Vec::new(),
            signed: false,
            gamma: None,
            mag: None,
            voltage: None,
            info: None,
            pos_x: None,
            pos_y: None,
            pos_z: None,
            sample_time: None,
            timestamp: None,
            found_montage: false,
            stage_x: Vec::new(),
            stage_y: Vec::new(),
            stage_z: Vec::new(),
            shapes: Vec::new(),
        };

        // DM4 uses an eight-byte file length in place of DM3's four.
        let root_off = if dm4 { 16u64 } else { 12u64 };
        dm.r.seek(SeekFrom::Start(root_off))
            .map_err(BioFormatsError::Io)?;

        let root = dm
            .parse_tag_group(0, "", false)
            .map_err(BioFormatsError::Io)?;
        let pixel_sizes = std::mem::take(&mut dm.pixel_sizes);
        let units = std::mem::take(&mut dm.units);
        // Captured data fields (mirroring GatanReader member variables).
        let captured_signed = dm.signed;
        let gamma = dm.gamma;
        let mag = dm.mag;
        let voltage = dm.voltage;
        let info = dm.info.take();
        let pos_x = dm.pos_x;
        let pos_y = dm.pos_y;
        let pos_z = dm.pos_z;
        let sample_time = dm.sample_time;
        let timestamp = dm.timestamp;
        let found_montage = dm.found_montage;
        let stage_x = std::mem::take(&mut dm.stage_x);
        let stage_y = std::mem::take(&mut dm.stage_y);
        let stage_z = std::mem::take(&mut dm.stage_z);
        let shapes = std::mem::take(&mut dm.shapes);

        let img = find_image_data(&root)?;

        let (mut pixel_type, mut bytes_per_pixel) = dm_pixel_type_and_bytes(img.dm_data_type)?;
        let image_count = img.depth;

        // Reconcile the DataType-derived bytes-per-pixel with the bpp implied by
        // the stored payload. Java: bytes = numPixelBytes / (sizeX*sizeY*imageCount)
        // and, if that disagrees with FormatTools.getBytesPerPixel(pixelType),
        // overrides via FormatTools.pixelTypeFromBytes(bytes, signed, false)
        // (GatanReader.java:256-259). This rescues files whose payload implies a
        // different bpp than the DataType (e.g. RGB DataType 23, where Java's
        // getNumBytes(23)==0).
        let pixel_count = (img.width as usize)
            .checked_mul(img.height as usize)
            .and_then(|px| px.checked_mul(image_count as usize))
            .ok_or_else(|| BioFormatsError::Format("Gatan DM pixel count overflows".into()))?;
        if pixel_count == 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "Gatan DM image has zero pixels".into(),
            ));
        }
        if !img.pixel_data_len.is_multiple_of(pixel_count as u64) {
            return Err(BioFormatsError::InvalidData(
                "Gatan DM pixel payload does not contain whole samples".into(),
            ));
        }
        let derived_bytes = (img.pixel_data_len / pixel_count as u64) as usize;
        // DigitalMicrograph stores color pixels as B,G,R,A bytes.
        // Preserve the scalar fallback for legacy one-byte type 23 arrays.
        let bgra = matches!(img.dm_data_type, 8 | 23) && derived_bytes == 4;
        if derived_bytes != bytes_per_pixel {
            // Java sources `signed` from the LowLimit tag (GatanReader.java:258).
            // We now capture that tag; fall back to the DataType's own
            // signedness when LowLimit was absent (e.g. RGB DataType 23).
            let signed = captured_signed || dm_data_type_is_signed(img.dm_data_type);
            pixel_type = dm_pixel_type_from_bytes(derived_bytes, signed)?;
            bytes_per_pixel = derived_bytes;
        }

        // Ensure the payload is large enough for the (possibly reconciled) stride.
        let expected_len = pixel_count
            .checked_mul(bytes_per_pixel)
            .ok_or_else(|| BioFormatsError::Format("Gatan DM pixel payload overflows".into()))?;
        if img.pixel_data_len < expected_len as u64 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Gatan DM pixel payload is shorter than declared ({} < {expected_len})",
                img.pixel_data_len
            )));
        }

        let mut meta_map: HashMap<String, MetadataValue> = dm.global.take().unwrap_or_default();
        if self.level != MetadataLevel::Minimal {
            if !img.name.is_empty() {
                meta_map.insert("name".into(), MetadataValue::String(img.name));
            }
            meta_map.insert("dm_version".into(), MetadataValue::Int(version as i64));
            meta_map.insert(
                "dm_data_type".into(),
                MetadataValue::Int(img.dm_data_type as i64),
            );
            // Surface the captured scalar data fields into series metadata, mirroring
            // GatanReader's addGlobalMeta of these named tags. Keys use the Java tag
            // label so downstream consumers see the same names.
            if let Some(v) = gamma {
                meta_map.insert("Gamma".into(), MetadataValue::Float(v));
            }
            if let Some(v) = mag {
                meta_map.insert("Indicated Magnification".into(), MetadataValue::Float(v));
            }
            if let Some(v) = voltage {
                meta_map.insert("Voltage".into(), MetadataValue::Float(v));
            }
            if let Some(v) = sample_time {
                meta_map.insert("Sample Time".into(), MetadataValue::Float(v));
            }
            if let Some(v) = timestamp {
                meta_map.insert(
                    "Acquisition Start Time (epoch)".into(),
                    MetadataValue::Int(v),
                );
            }
            if let Some(s) = &info {
                meta_map.insert("Microscope Info".into(), MetadataValue::String(s.clone()));
            }
            if let Some(v) = pos_x {
                meta_map.insert("xPos".into(), MetadataValue::Float(v));
            }
            if let Some(v) = pos_y {
                meta_map.insert("yPos".into(), MetadataValue::Float(v));
            }
            if let Some(v) = pos_z {
                meta_map.insert("Specimen position".into(), MetadataValue::Float(v));
            }
        }
        let mut meta = ImageMetadata {
            size_x: img.width,
            size_y: img.height,
            size_z: image_count,
            size_c: if bgra { 4 } else { 1 },
            size_t: 1,
            pixel_type,
            bits_per_pixel: (pixel_type.bytes_per_sample() * 8) as u16,
            image_count,
            // GatanReader hard-codes dimensionOrder = "XYZTC" (GatanReader.java:253).
            dimension_order: DimensionOrder::XYZTC,
            is_rgb: bgra,
            is_interleaved: bgra,
            is_indexed: false,
            is_little_endian: le,
            resolution_count: 1,
            thumbnail: false,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };

        let mut montage_series_count = 1usize;
        // Only split complete montages. Integer division would otherwise
        // discard trailing planes or even leave every series empty.
        let tiles = dm.stage_count;
        if found_montage && tiles > 1 && (meta.size_z as usize).is_multiple_of(tiles) {
            montage_series_count = tiles;
            meta.size_z /= montage_series_count as u32;
            meta.image_count = meta.size_z;
        }

        let (psx, psy, psz) = match img.axis_sizes {
            Some([x, y, z]) => (x, y, z),
            None if dm.image_scales.is_empty() => {
                // Older files can place the calibration outside ImageData.
                select_physical_sizes(&pixel_sizes, &units, img.height)
            }
            None => dm
                .image_scales
                .iter()
                .find(|(offset, _)| *offset == img.pixel_data_offset)
                .map(|(_, range)| {
                    let scales = &pixel_sizes[range.clone()];
                    let units = &units[range.clone()];
                    // A complete flat list in the selected image already
                    // follows dimension order, even when Y and Z coincide.
                    if scales.len() == img.axis_count {
                        ordered_physical_sizes(scales, units)
                    } else {
                        select_physical_sizes(scales, units, img.height)
                    }
                })
                .unwrap_or_default(),
        };

        self.file = Some(dm.r.into_inner());
        self.meta = Some(meta);
        self.pixel_data_offset = img.pixel_data_offset;
        self.pixel_data_len = img.pixel_data_len;
        self.dm_data_type = img.dm_data_type;
        self.path = Some(path.to_path_buf());
        self.physical_size_x = psx;
        self.physical_size_y = psy;
        self.physical_size_z = psz;
        self.version = version as i32;
        self.mag = mag;
        self.voltage = voltage;
        self.gamma = gamma;
        self.timestamp = timestamp;
        self.signed = captured_signed;
        self.sample_time = sample_time;
        self.pos_x = pos_x;
        self.pos_y = pos_y;
        self.pos_z = pos_z;
        self.found_montage = found_montage;
        self.stage_x = stage_x;
        self.stage_y = stage_y;
        self.stage_z = stage_z;
        self.acquisition_mode = acquisition_mode_from_info(info.as_deref());
        self.shapes = shapes;
        self.current_series = 0;
        self.montage_series_count = montage_series_count;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.file = None;
        self.meta = None;
        self.pixel_data_offset = 0;
        self.pixel_data_len = 0;
        self.physical_size_x = None;
        self.physical_size_y = None;
        self.physical_size_z = None;
        self.version = 0;
        self.mag = None;
        self.voltage = None;
        self.gamma = None;
        self.timestamp = None;
        self.signed = false;
        self.sample_time = None;
        self.pos_x = None;
        self.pos_y = None;
        self.pos_z = None;
        self.found_montage = false;
        self.stage_x.clear();
        self.stage_y.clear();
        self.stage_z.clear();
        self.acquisition_mode = None;
        self.shapes.clear();
        self.current_series = 0;
        self.montage_series_count = 1;
        Ok(())
    }

    fn series_count(&self) -> usize {
        if self.meta.is_some() {
            self.montage_series_count
        } else {
            0
        }
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
        if s >= self.montage_series_count {
            Err(BioFormatsError::SeriesOutOfRange(s))
        } else {
            self.current_series = s;
            Ok(())
        }
    }

    fn series(&self) -> usize {
        self.current_series
    }

    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.metadata();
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
        validate_region("Gatan", meta.size_x, meta.size_y, x, y, w, h)?;
        let bps = if meta.is_rgb {
            4
        } else {
            meta.pixel_type.bytes_per_sample()
        };
        let src_row_bytes = meta.size_x as usize * bps;
        let dst_row_bytes = w as usize * bps;
        let plane_bytes = src_row_bytes
            .checked_mul(meta.size_y as usize)
            .ok_or_else(|| BioFormatsError::Format("Gatan plane byte count overflows".into()))?;
        let absolute_plane = self
            .current_series
            .checked_mul(meta.image_count as usize)
            .and_then(|base| base.checked_add(plane_index as usize))
            .ok_or_else(|| BioFormatsError::Format("Gatan plane offset overflows".into()))?;
        let plane_start = absolute_plane
            .checked_mul(plane_bytes)
            .ok_or_else(|| BioFormatsError::Format("Gatan plane offset overflows".into()))?;
        if plane_start
            .checked_add(plane_bytes)
            .is_none_or(|end| end as u64 > self.pixel_data_len)
        {
            return Err(BioFormatsError::InvalidData(
                "DM plane out of range in data".into(),
            ));
        }
        let offset = self.pixel_data_offset + plane_start as u64;
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let mut out = vec![0; dst_row_bytes * h as usize];
        let start = offset + u64::from(y) * src_row_bytes as u64 + u64::from(x) * bps as u64;
        read_raw_rows(file, start, src_row_bytes as u64, dst_row_bytes, &mut out)?;
        if meta.is_rgb {
            for pixel in out.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::OmeMetadata;
        use crate::common::ome_metadata::{
            create_lsid, OmeChannel, OmeDetector, OmeInstrument, OmeObjective, OmePlane,
        };
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);

        // A montage is one acquisition. Keep image indices stable when the
        // caller switches tiles, including in the minimal metadata view.
        let expand_tiles = |ome: &mut OmeMetadata| {
            if self.montage_series_count > 1 {
                let digits = (self.montage_series_count + 1).to_string().len();
                let template = ome.images[0].clone();
                ome.images.resize(self.montage_series_count, template);
                for (i, image) in ome.images.iter_mut().enumerate() {
                    image.name = Some(format!("Tile #{:0width$}", i + 1, width = digits));
                }
            } else if let Some(path) = &self.path {
                ome.images[0].name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string);
            }
        };
        let img = ome.images.get_mut(0)?;
        if self.level == MetadataLevel::Minimal {
            expand_tiles(&mut ome);
            return Some(ome);
        }
        // Instrument with one objective (nominal magnification = `mag`) and one
        // detector, mirroring GatanReader.initFile (GatanReader.java:332-343).
        let instrument = OmeInstrument {
            id: Some(create_lsid("Instrument", &[0])),
            objectives: vec![OmeObjective {
                id: Some(create_lsid("Objective", &[0, 0])),
                // MetadataTools.getCorrection/getImmersion("Unknown") return
                // OTHER; "Unknown" is not a valid OME enumeration value.
                correction: Some("Other".to_string()),
                immersion: Some("Other".to_string()),
                nominal_magnification: self.mag,
                ..Default::default()
            }],
            detectors: vec![OmeDetector {
                id: Some(create_lsid("Detector", &[0, 0])),
                ..Default::default()
            }],
            ..Default::default()
        };
        ome.instruments = vec![instrument];

        img.physical_size_x = self.physical_size_x;
        img.physical_size_y = self.physical_size_y;
        img.physical_size_z = self.physical_size_z;

        // Link instrument + objective, and attach detector settings voltage and
        // the derived acquisition mode to the single channel (Java sets these per
        // series, GatanReader.java:369-378).
        img.instrument_ref = Some(0);
        img.objective_ref = Some(0);
        if img.channels.is_empty() {
            img.channels.push(OmeChannel {
                samples_per_pixel: 1,
                ..Default::default()
            });
        }
        if let Some(ch) = img.channels.get_mut(0) {
            ch.detector_ref = Some(create_lsid("Detector", &[0, 0]));
            ch.detector_settings_voltage = self.voltage;
            if let Some(mode) = &self.acquisition_mode {
                ch.acquisition_mode = Some(ome_acquisition_mode(mode).to_owned());
            }
        }

        // Plane positions and exposure time. Java sets montage stage positions
        // per series when found (GatanReader.java:380-389).
        expand_tiles(&mut ome);
        for (index, img) in ome.images.iter_mut().enumerate() {
            let stage = |values: &[f64]| values.get(index).copied().filter(|v| v.is_finite());
            let (px, py, pz) = if self.found_montage
                && !(self.stage_x.is_empty() && self.stage_y.is_empty() && self.stage_z.is_empty())
            {
                (
                    stage(&self.stage_x),
                    stage(&self.stage_y),
                    stage(&self.stage_z),
                )
            } else {
                (self.pos_x, self.pos_y, self.pos_z)
            };
            let c_size = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
            let z_size = meta.size_z.max(1);
            img.planes = (0..meta.image_count)
                .map(|p| OmePlane {
                    the_z: (p / c_size) % z_size,
                    the_c: p % c_size,
                    the_t: p / (c_size * z_size),
                    delta_t: None,
                    exposure_time: self.sample_time,
                    position_x: px,
                    position_y: py,
                    position_z: pz,
                    // GatanReader.java:693-701, 737-745: new Length(.., UNITS.REFERENCEFRAME)
                    position_x_unit: px.map(|_| "reference frame".to_string()),
                    position_y_unit: py.map(|_| "reference frame".to_string()),
                    position_z_unit: pz.map(|_| "reference frame".to_string()),
                })
                .collect();
        }

        // GatanReader.createROI associates document annotations with image 0.
        if self.level == MetadataLevel::All && !self.shapes.is_empty() {
            ome.rois = roi_shapes_to_ome_rois(&self.shapes);
            ome.images[0].roi_refs = ome.rois.iter().filter_map(|roi| roi.id.clone()).collect();
        }

        Some(ome)
    }
}

// ── Gatan DM2 Reader ──────────────────────────────────────────────────────────

/// Magic int at the start of a DM2 file (big-endian): 0x003d0000.
const DM2_MAGIC_BYTES: i32 = 0x3d_0000;
/// DM2 pixel data offset (GatanDM2Reader.HEADER_SIZE).
const DM2_HEADER_SIZE: u64 = 24;

/// Map (bytes-per-pixel, signed) to a PixelType, matching
/// FormatTools.pixelTypeFromBytes(bpp, signed, /*fp=*/true) for the byte sizes
/// that occur in DM2 (the fp flag only selects float for 4/8-byte data).
fn dm2_pixel_type_from_bytes(bpp: i32, signed: bool) -> Result<PixelType> {
    match (bpp, signed) {
        (1, false) => Ok(PixelType::Uint8),
        (1, true) => Ok(PixelType::Int8),
        (2, false) => Ok(PixelType::Uint16),
        (2, true) => Ok(PixelType::Int16),
        // GatanDM2Reader passes fp=true, so 4-byte data is treated as float.
        (4, _) => Ok(PixelType::Float32),
        (8, _) => Ok(PixelType::Float64),
        other => Err(BioFormatsError::Format(format!(
            "DM2: unsupported bytes-per-pixel/signed combination {other:?}"
        ))),
    }
}

/// Cursor over a big-endian byte slice mirroring the subset of
/// RandomAccessInputStream operations used by GatanDM2Reader.
struct Be<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Be<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Be { data, pos }
    }
    fn len(&self) -> usize {
        self.data.len()
    }
    fn pointer(&self) -> usize {
        self.pos
    }
    fn seek(&mut self, p: usize) {
        self.pos = p.min(self.data.len());
    }
    fn skip(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.data.len());
    }
    fn read_u8(&mut self) -> i32 {
        if self.pos >= self.data.len() {
            return -1;
        }
        let v = self.data[self.pos] as i32;
        self.pos += 1;
        v
    }
    fn read_short(&mut self) -> i32 {
        if self.pos + 2 > self.data.len() {
            self.pos = self.data.len();
            return 0;
        }
        let v = i16::from_be_bytes([self.data[self.pos], self.data[self.pos + 1]]) as i32;
        self.pos += 2;
        v
    }
    fn read_int(&mut self) -> i32 {
        if self.pos + 4 > self.data.len() {
            self.pos = self.data.len();
            return 0;
        }
        let v = i32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        v
    }
    /// Read `len` bytes as an ISO-8859-1 string.
    fn read_string(&mut self, len: usize) -> String {
        let end = (self.pos + len).min(self.data.len());
        let s: String = self.data[self.pos..end]
            .iter()
            .map(|&b| b as char)
            .collect();
        self.pos = end;
        s
    }
}

fn read_dm2_metadata(
    mut input: impl Read,
    minimal: bool,
) -> std::io::Result<HashMap<String, MetadataValue>> {
    let mut meta = HashMap::new();
    let mut footer = Vec::new();
    if minimal {
        // The name and timestamp usually precede the numeric tag list.
        // Probe one buffer, retrying from the same bytes if a tag spans it.
        const PREFIX: u64 = 8192;
        input.by_ref().take(PREFIX).read_to_end(&mut footer)?;
        if parse_dm2_metadata(&footer, true, &mut meta) || footer.len() < PREFIX as usize {
            return Ok(meta);
        }
        meta.clear();
    }
    input.read_to_end(&mut footer)?;
    parse_dm2_metadata(&footer, minimal, &mut meta);
    Ok(meta)
}

/// Port of the GatanDM2Reader.initFile label/value scan plus parseExtraTags.
/// Return true only if the minimal fields are complete independently of EOF.
fn parse_dm2_metadata(
    bytes: &[u8],
    minimal: bool,
    meta: &mut HashMap<String, MetadataValue>,
) -> bool {
    let mut s = Be::new(bytes, 0);
    let mut depends_on_eof = false;
    while s.pointer() < s.len() {
        if minimal
            && meta.contains_key("Acquisition Date")
            && meta.contains_key("Acquisition Time")
            && meta.contains_key("Name")
        {
            return !depends_on_eof;
        }
        let mut strlen = s.read_short();
        if strlen == 0 || strlen > 255 {
            // The alternate label starts after the gap. A clamped skip
            // followed by the ten-byte retry can revisit this same tag.
            if s.len() - s.pointer() < 35 + 2 {
                break;
            }
            s.skip(35);
            strlen = s.read_short();
            if strlen < 0 || (strlen as usize) + s.pointer() >= s.len() {
                // A longer footer could make this first label valid.
                depends_on_eof |= strlen >= 0;
                let back = s.pointer().saturating_sub(10);
                s.seek(back);
                strlen = s.read_short();
            }
        }
        if strlen < 0 || (strlen as usize) + s.pointer() >= s.len() {
            break;
        }
        let mut label = s.read_string(strlen as usize);
        let mut value = String::new();

        let mut block = s.read_int();
        if block == 5 {
            s.skip(33);
            if s.read_short() == 0 {
                if s.read_short() == 39 {
                    s.skip(1);
                } else {
                    s.skip(2);
                }
            } else {
                let back = s.pointer().saturating_sub(2);
                s.seek(back);
                continue;
            }
        } else if block == 0 || (block as i64 > 0xffff && block < 0x0100_0000) {
            if block != 0 && strlen > 0 {
                let back = s.pointer().saturating_sub(4);
                s.seek(back);
                value.push_str(&label);
                label = "Description".to_string();
                meta.insert(label.clone(), MetadataValue::String(value.clone()));
            } else if block != 0 {
                s.skip(15);
            }
            // The numeric tag list is the final section. Its trailing
            // padding or incomplete header is never a new text label.
            parse_dm2_extra_tags(&mut s, meta);
            break;
        } else if block >= 0x0100_0000 {
            s.skip(34);
            strlen = s.read_short();
            if strlen < 0 || (strlen as usize) + s.pointer() >= s.len() {
                break;
            }
            label = s.read_string(strlen as usize);
            block = s.read_int();
            if block == 5 {
                s.skip(33);
                continue;
            }
        }

        let len = s.read_int();
        if len < 0 || (len as usize) + s.pointer() >= s.len() {
            break;
        }
        let type_str = s.read_string(len as usize);
        s.skip(4); // unused extra field
        let mut count = s.read_int();
        // Count is the payload size in bytes for every DM2 value type.
        // Never synthesize bool/short values from the EOF sentinel.
        if count < 0 || count as usize > s.len() - s.pointer() {
            break;
        }

        match type_str.as_str() {
            "TEXT" => {
                value.push_str(&s.read_string(count.max(0) as usize));
                if block == 5 {
                    s.skip(22);
                    if s.read_int() == 4 {
                        if s.read_string(4) == "TEXT" {
                            s.skip(4);
                            count = s.read_int();
                            value.push_str(", ");
                            value.push_str(&s.read_string(count.max(0) as usize));
                            s.skip(37);
                        } else {
                            s.skip(7);
                        }
                    } else {
                        s.skip(11);
                    }
                }
            }
            "long" => {
                count /= 8;
                for i in 0..count {
                    if s.pointer() + 8 > s.len() {
                        break;
                    }
                    let v = i64::from_be_bytes([
                        bytes[s.pointer()],
                        bytes[s.pointer() + 1],
                        bytes[s.pointer() + 2],
                        bytes[s.pointer() + 3],
                        bytes[s.pointer() + 4],
                        bytes[s.pointer() + 5],
                        bytes[s.pointer() + 6],
                        bytes[s.pointer() + 7],
                    ]);
                    s.skip(8);
                    value.push_str(&v.to_string());
                    if i < count - 1 {
                        value.push_str(", ");
                    }
                }
                s.skip(4);
            }
            "bool" => {
                for i in 0..count {
                    let v = s.read_u8() == 1;
                    value.push_str(&v.to_string());
                    if i < count - 1 {
                        value.push_str(", ");
                    }
                }
            }
            "shor" => {
                count /= 2;
                for i in 0..count {
                    value.push_str(&s.read_short().to_string());
                    if i < count - 1 {
                        value.push_str(", ");
                    }
                }
            }
            "sing" => {
                count /= 4;
                for i in 0..count {
                    if s.pointer() + 4 > s.len() {
                        break;
                    }
                    let v = f32::from_be_bytes([
                        bytes[s.pointer()],
                        bytes[s.pointer() + 1],
                        bytes[s.pointer() + 2],
                        bytes[s.pointer() + 3],
                    ]);
                    s.skip(4);
                    value.push_str(&v.to_string());
                    if i < count - 1 {
                        value.push_str(", ");
                    }
                }
            }
            _ => s.skip(count as usize),
        }

        s.skip(16);
        meta.insert(label, MetadataValue::String(value));
    }
    false
}

/// Port of GatanDM2Reader.parseExtraTags (reads to EOF).
fn parse_dm2_extra_tags(s: &mut Be<'_>, meta: &mut HashMap<String, MetadataValue>) {
    while s.len() - s.pointer() >= 6 {
        let tag = s.read_short();
        let length = s.read_int();
        if length < 0 || length as usize > s.len() - s.pointer() {
            break;
        }
        // Tag 53 is text even when the unit fits in a numeric field (e.g. "nm").
        let value = if tag == 53 {
            let start = s.pointer();
            s.skip(length as usize);
            let bytes = &s.data[start..s.pointer()];
            let raw = bytes.split(|&b| b == 0).next().unwrap_or_default();
            std::str::from_utf8(raw)
                .map(str::to_owned)
                .unwrap_or_else(|_| raw.iter().copied().map(char::from).collect())
        } else if length == 4 {
            let p = s.pointer();
            if p + 4 > s.len() {
                break;
            }
            let v = f32::from_be_bytes([s.data[p], s.data[p + 1], s.data[p + 2], s.data[p + 3]]);
            s.skip(4);
            v.to_string()
        } else if length == 2 {
            s.read_short().to_string()
        } else if length == 1 {
            s.read_u8().to_string()
        } else {
            let raw = s.read_string(length as usize);
            match raw.find('\0') {
                Some(i) => raw[..i].to_string(),
                None => raw,
            }
        };
        let value = value.trim().to_string();

        let label = match tag {
            17 => "BlackContrastLimit".to_string(),
            18 => "WhiteContrastLimit".to_string(),
            22 => "Scale".to_string(),
            27 => "MaxPixelValue".to_string(),
            28 => "MinPixelValue".to_string(),
            31 => "Physical width".to_string(),
            32 => "Physical height".to_string(),
            37 => "Image label".to_string(),
            38 => "MinimumContrast".to_string(),
            53 => "Physical size units".to_string(),
            62 => "Origin".to_string(),
            other => format!("Tag {:x}", other),
        };
        meta.insert(label, MetadataValue::String(value));
    }
}

// GatanDM2Reader tries US date order first, then day/month, with either
// 24-hour time or a separate AM/PM suffix. Retain the local wall clock.
fn dm2_acquisition_date(date: &str, time: &str) -> Option<String> {
    let (a, rest) = date.trim().split_once('/')?;
    let (b, raw_year) = rest.split_once('/')?;
    let (mut month, mut day) = (a.parse::<u32>().ok()?, b.parse::<u32>().ok()?);
    if month > 12 {
        std::mem::swap(&mut month, &mut day);
    }
    let leap = |y: u32| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut year = raw_year.parse::<u32>().ok()?;
    match raw_year.len() {
        1 | 2 => {
            // SimpleDateFormat's two-digit window begins 80 years ago.
            let mut days = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs()
                / 86400;
            let mut now = 1970;
            while let Some(left) = days.checked_sub(365 + u64::from(leap(now))) {
                now += 1;
                days = left;
            }
            let first = now - 80;
            year += first / 100 * 100;
            if year < first {
                year += 100;
            }
        }
        4 if year != 0 => {}
        _ => return None,
    }
    let max_day = match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    let mut parts = time.split_whitespace();
    let (hour, rest) = parts.next()?.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    let mut hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    let second = second.parse::<u32>().ok()?;
    if let Some(period) = parts.next() {
        if !(1..=12).contains(&hour) || parts.next().is_some() {
            return None;
        }
        hour %= 12;
        if period.eq_ignore_ascii_case("PM") {
            hour += 12;
        } else if !period.eq_ignore_ascii_case("AM") {
            return None;
        }
    }
    if !(1..=max_day).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    ))
}

pub struct GatanDm2Reader {
    level: MetadataLevel,
    file: Option<File>,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
}

impl GatanDm2Reader {
    pub fn new() -> Self {
        GatanDm2Reader {
            level: MetadataLevel::All,
            file: None,
            path: None,
            meta: None,
            data_offset: DM2_HEADER_SIZE,
        }
    }
}

impl Default for GatanDm2Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for GatanDm2Reader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("dm2"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // GatanDM2Reader.isThisType: first big-endian int equals DM2_MAGIC_BYTES.
        header.len() >= 4
            && i32::from_be_bytes([header[0], header[1], header[2], header[3]]) == DM2_MAGIC_BYTES
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.level = options.level;
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        // Port of GatanDM2Reader.initFile (big-endian, ISO-8859-1 strings).
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut bytes = [0u8; DM2_HEADER_SIZE as usize];
        if file_len < DM2_HEADER_SIZE {
            return Err(BioFormatsError::Format("DM2 file is too short".into()));
        }
        file.read_exact(&mut bytes)?;

        let magic = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != DM2_MAGIC_BYTES {
            return Err(BioFormatsError::Format("Invalid DM2 file".into()));
        }

        // readInt() magic (4) + skipBytes(8) -> offset 12: footerOffset int + 16.
        // Then sizeX short(16), sizeY short(18), bpp short(20), signed short(22).
        let width_i = i16::from_be_bytes([bytes[16], bytes[17]]);
        let height_i = i16::from_be_bytes([bytes[18], bytes[19]]);
        if width_i <= 0 || height_i <= 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "DM2 header has non-positive image dimensions".into(),
            ));
        }
        let width = width_i as u32;
        let height = height_i as u32;
        let bpp = i16::from_be_bytes([bytes[20], bytes[21]]) as i32;
        let signed = i16::from_be_bytes([bytes[22], bytes[23]]) == 1;

        let pixel_type = dm2_pixel_type_from_bytes(bpp, signed)?;
        let bps = pixel_type.bytes_per_sample();

        // Tag/metadata scan, starting after the pixel plane plus the 35-byte gap
        // that GatanDM2Reader skips (skipBytes(planeSize + 35)).
        let plane_size = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(bps))
            .ok_or_else(|| BioFormatsError::Format("DM2 plane size overflows".into()))?;
        let required_len = (DM2_HEADER_SIZE as usize)
            .checked_add(plane_size)
            .ok_or_else(|| BioFormatsError::Format("DM2 file size overflows".into()))?;
        if file_len < required_len as u64 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "DM2 pixel payload is shorter than declared ({file_len} < {required_len})"
            )));
        }
        file.seek(SeekFrom::Start(required_len as u64 + 35))?;
        let meta_map = read_dm2_metadata(&mut file, self.level == MetadataLevel::Minimal)?;

        let meta = ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (bps * 8) as u16,
            image_count: 1,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            // GatanDM2Reader sets m.littleEndian = false.
            is_little_endian: false,
            resolution_count: 1,
            thumbnail: false,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };

        self.file = Some(file);
        self.meta = Some(meta);
        self.data_offset = DM2_HEADER_SIZE;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.file = None;
        self.meta = None;
        self.data_offset = DM2_HEADER_SIZE;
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
        let meta = self.metadata();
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
        validate_region("Gatan", meta.size_x, meta.size_y, x, y, w, h)?;
        let bps = if meta.is_rgb {
            4
        } else {
            meta.pixel_type.bytes_per_sample()
        };
        let src_row_bytes = meta.size_x as usize * bps;
        let dst_row_bytes = w as usize * bps;
        let offset = self.data_offset;
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let mut out = vec![0; dst_row_bytes * h as usize];
        let start = offset + u64::from(y) * src_row_bytes as u64 + u64::from(x) * bps as u64;
        read_raw_rows(file, start, src_row_bytes as u64, dst_row_bytes, &mut out)?;
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::OmeMetadata;

        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let image = &mut ome.images[0];

        let get_physical = |key: &str| -> Option<f64> {
            match meta.series_metadata.get(key) {
                Some(MetadataValue::Float(v)) => Some(*v),
                Some(MetadataValue::Int(v)) => Some(*v as f64),
                Some(MetadataValue::String(s)) => s.parse::<f64>().ok(),
                _ => None,
            }
        };

        use crate::common::ome_metadata::{
            create_lsid, OmeDetector, OmeExperimenter, OmeInstrument,
        };
        let text = |key: &str| match meta.series_metadata.get(key) {
            Some(MetadataValue::String(value)) => Some(value.trim()).filter(|v| !v.is_empty()),
            _ => None,
        };
        // Preserve the original calibration in series metadata. OME uses µm.
        let unit = text("Physical size units").unwrap_or_default();
        image.physical_size_x = get_physical("Physical width").and_then(|v| dm_length_um(v, unit));
        image.physical_size_y = get_physical("Physical height").and_then(|v| dm_length_um(v, unit));
        image.name = text("Name")
            .map(str::to_owned)
            .or_else(|| self.path.as_ref()?.file_name()?.to_str().map(str::to_owned));
        if let (Some(date), Some(time)) = (text("Acquisition Date"), text("Acquisition Time")) {
            image.acquisition_date = dm2_acquisition_date(date, time);
        }
        let mut instrument = OmeInstrument {
            id: Some(create_lsid("Instrument", &[0])),
            ..Default::default()
        };
        image.instrument_ref = Some(0);
        if let Some(bin) = get_physical("Binning").filter(|n| n.is_finite() && *n >= 1.) {
            let id = create_lsid("Detector", &[0, 0]);
            instrument.detectors.push(OmeDetector {
                id: Some(id.clone()),
                ..Default::default()
            });
            if let Some(channel) = image.channels.first_mut() {
                channel.detector_ref = Some(id);
                channel.detector_settings_binning = Some(match bin as u32 {
                    n @ (1 | 2 | 4 | 8) => format!("{n}x{n}"),
                    _ => "Other".to_owned(),
                });
            }
        }
        ome.instruments = vec![instrument];
        if let Some(operator) = text("Operator") {
            let mut names = operator.split_whitespace();
            let first_name = names.next().map(str::to_owned);
            let remaining = names.collect::<Vec<_>>().join(" ");
            ome.experimenters = vec![OmeExperimenter {
                id: Some(create_lsid("Experimenter", &[0])),
                first_name,
                last_name: (!remaining.is_empty()).then_some(remaining),
                ..Default::default()
            }];
        }

        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::reader::FormatReader;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn testdata(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(rel)
    }

    fn tag(kind: u8, name: &str, data: Vec<u8>) -> Vec<u8> {
        let mut out = vec![kind];
        out.extend((name.len() as u16).to_be_bytes());
        out.extend(name.as_bytes());
        out.extend(data);
        out
    }
    fn group(children: Vec<Vec<u8>>) -> Vec<u8> {
        let mut out = vec![1, 1];
        out.extend((children.len() as u32).to_be_bytes());
        out.extend(children.into_iter().flatten());
        out
    }
    fn leaf(name: &str, types: &[u32], data: &[u8]) -> Vec<u8> {
        let mut out = b"%%%%".to_vec();
        out.extend((types.len() as u32).to_be_bytes());
        for n in types {
            out.extend(n.to_be_bytes());
        }
        out.extend(data);
        tag(21, name, out)
    }

    #[test]
    fn dm3_three_image_entries_select_last_like_java() {
        // Java GatanReader keeps the last Data/Dimensions/DataType tags, so
        // with a thumbnail and two images it exposes the third entry.
        let entry = |w: i32, h: i32, dt: i32, elem: u32, count: u32, pixels: &[u8]| {
            tag(
                20,
                "",
                group(vec![tag(
                    20,
                    "ImageData",
                    group(vec![
                        leaf("Data", &[DM_TYPE_ARRAY, elem, count], pixels),
                        leaf("DataType", &[DM_TYPE_INT32], &dt.to_le_bytes()),
                        tag(
                            20,
                            "Dimensions",
                            group(vec![
                                leaf("", &[DM_TYPE_INT32], &w.to_le_bytes()),
                                leaf("", &[DM_TYPE_INT32], &h.to_le_bytes()),
                            ]),
                        ),
                    ]),
                )]),
            )
        };
        let thumb = entry(2, 2, 6, DM_TYPE_UINT8, 4, &[1, 2, 3, 4]);
        let a = entry(2, 1, 10, DM_TYPE_UINT16, 2, &[100, 0, 101, 0]);
        let b = entry(3, 1, 6, DM_TYPE_UINT8, 3, &[7, 8, 9]);
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![tag(20, "ImageList", group(vec![thumb, a, b]))]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (3, 1));
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(reader.open_bytes(0).unwrap(), [7, 8, 9]);
    }

    #[test]
    fn dm3_deep_metadata_before_image_list_keeps_sibling_offsets() {
        let dims = tag(
            20,
            "Dimensions",
            group(vec![
                leaf("", &[DM_TYPE_INT32], &2i32.to_le_bytes()),
                leaf("", &[DM_TYPE_INT32], &1i32.to_le_bytes()),
            ]),
        );
        let data = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 2], &[23, 42]),
            ]),
        );
        let image = tag(20, "ImageList", group(vec![tag(20, "", group(vec![data]))]));
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut reader = GatanReader::new();
        for depth in [24, 65] {
            let mut private = leaf("Setting", &[DM_TYPE_INT32], &7i32.to_le_bytes());
            for _ in 0..depth {
                private = tag(20, "Private", group(vec![private]));
            }
            let mut bytes = 3u32.to_be_bytes().to_vec();
            bytes.extend([0; 4]);
            bytes.extend(1u32.to_be_bytes());
            bytes.extend(group(vec![private, image.clone()]));
            std::fs::write(file.path(), bytes).unwrap();
            let result = reader.set_id(file.path());
            if depth == 24 {
                result.unwrap();
                assert_eq!(reader.open_bytes(0).unwrap(), [23, 42]);
                reader.close().unwrap();
            } else {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("nesting exceeds 64"));
            }
        }
    }

    #[test]
    fn dm3_every_valued_tag_is_global_metadata() {
        let dims = tag(
            20,
            "Dimensions",
            group(vec![
                leaf("", &[DM_TYPE_INT32], &1i32.to_le_bytes()),
                leaf("", &[DM_TYPE_INT32], &1i32.to_le_bytes()),
            ]),
        );
        let data = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 1], &[9]),
            ]),
        );
        let image = tag(20, "ImageList", group(vec![tag(20, "", group(vec![data]))]));
        // A Latin-1 label as written by older DigitalMicrograph versions.
        let mut latin = leaf("Emission Current (xA)", &[DM_TYPE_FLOAT32], &2.5f32.to_le_bytes());
        latin[3 + 18] = 0xb5;
        let utf16: Vec<u8> = "Hi".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut text = vec![];
        text.extend(b"abc\0");
        let settings = tag(
            20,
            "Acquisition",
            group(vec![
                leaf("Binning", &[DM_TYPE_INT32], &4i32.to_le_bytes()),
                leaf("Operator", &[DM_TYPE_STRING, 4], &text),
                leaf("Comment", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], &utf16),
                leaf(
                    "Pixel Size (um)",
                    &[DM_TYPE_STRUCT, 0, 2, 0, DM_TYPE_FLOAT32, 0, DM_TYPE_FLOAT32],
                    &[1.5f32.to_le_bytes(), 2f32.to_le_bytes()].concat(),
                ),
                latin,
            ]),
        );
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![settings, image]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [9]);
        let m = &reader.metadata().series_metadata;
        let text = |k: &str| m.get(k).map(|v| v.to_string());
        assert_eq!(text("Binning").as_deref(), Some("4"));
        assert_eq!(text("Operator").as_deref(), Some("abc"));
        assert_eq!(text("Comment").as_deref(), Some("Hi"));
        assert_eq!(text("Pixel Size (um)").as_deref(), Some("1.5, 2"));
        assert_eq!(text("Emission Current (\u{b5}A)").as_deref(), Some("2.5"));
        assert_eq!(text("DataType").as_deref(), Some("6"));
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(file.path()).unwrap();
        assert!(reader.metadata().series_metadata.is_empty());
    }

    #[test]
    fn dm3_binary_data_type_reads_one_byte_samples() {
        let dims = tag(
            20,
            "Dimensions",
            group(vec![
                leaf("", &[DM_TYPE_INT32], &4i32.to_le_bytes()),
                leaf("", &[DM_TYPE_INT32], &2i32.to_le_bytes()),
            ]),
        );
        let pixels = [0, 1, 1, 0, 1, 0, 0, 1];
        let data = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &14i32.to_le_bytes()),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 8], &pixels),
            ]),
        );
        let image = tag(20, "ImageList", group(vec![tag(20, "", group(vec![data]))]));
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![image]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.metadata().pixel_type, PixelType::Uint8);
        assert_eq!(reader.open_bytes(0).unwrap(), pixels);
    }

    #[test]
    fn dm3_bgra_and_extra_dimensions_keep_pixel_boundaries() {
        for kind in [8i32, 23] {
            let dims = tag(
                20,
                "Dimensions",
                group(
                    [2i32, 1, 1, 2]
                        .into_iter()
                        .map(|n| leaf("", &[DM_TYPE_INT32], &n.to_le_bytes()))
                        .collect(),
                ),
            );
            let data = tag(
                20,
                "ImageData",
                group(vec![
                    dims,
                    leaf("DataType", &[DM_TYPE_INT32], &kind.to_le_bytes()),
                    leaf(
                        "Data",
                        &[DM_TYPE_ARRAY, DM_TYPE_UINT32, 4],
                        &(1u8..=16).collect::<Vec<_>>(),
                    ),
                ]),
            );
            let mut bytes = 3u32.to_be_bytes().to_vec();
            bytes.extend([0; 4]);
            bytes.extend(1u32.to_be_bytes());
            bytes.extend(group(vec![tag(
                20,
                "ImageList",
                group(vec![tag(20, "", group(vec![data]))]),
            )]));
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            let mut reader = GatanReader::new();
            for level in [MetadataLevel::Minimal, MetadataLevel::All] {
                reader.set_metadata_options(MetadataOptions {
                    level,
                    ..Default::default()
                });
                reader.set_id(file.path()).unwrap();
                let m = reader.metadata();
                assert_eq!((m.image_count, m.size_c, m.bits_per_pixel), (2, 4, 8));
                assert!(m.is_rgb && m.is_interleaved);
                assert_eq!(
                    reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(),
                    [15, 14, 13, 16]
                );
                let ome = reader.ome_metadata().unwrap();
                if level == MetadataLevel::Minimal {
                    assert_eq!(reader.metadata().series_metadata.capacity(), 0);
                    assert!(ome.images[0].planes.is_empty());
                } else {
                    assert_eq!(ome.images[0].planes[1].the_z, 1);
                }
            }
        }
    }

    #[test]
    fn dm_calibration_distinguishes_lengths_from_other_axes() {
        let units = ["mm".into(), "pm".into(), "eV".into()];
        assert_eq!(
            select_physical_sizes(&[1., 2., 3.], &units, 2),
            (Some(1000.), Some(2e-6), None)
        );
        let units = ["1/nm".into(), "nm⁻¹".into(), "ms".into()];
        assert_eq!(
            select_physical_sizes(&[1., 2., 3.], &units, 2),
            (None, None, None)
        );
        for unit in ["mrad", "Hz", "nm-1", "degrees", "μs"] {
            assert_eq!(dm_length_um(2., unit), None);
        }
        for unit in ["", "um", "μm", "µm"] {
            assert_eq!(dm_length_um(2., unit), Some(2.));
        }
        for unit in ["Å", "Å", "Angstrom"] {
            assert_eq!(dm_length_um(2., unit), Some(2e-4));
        }
    }

    #[test]
    fn dm3_primary_axis_scales_keep_equal_y_and_z_and_missing_axes() {
        let axis = |v: f64| {
            tag(
                20,
                "",
                group(vec![
                    leaf("Scale", &[DM_TYPE_FLOAT64], &v.to_le_bytes()),
                    leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], b"n\0m\0"),
                ]),
            )
        };
        let flat = [500f64, 250., 250.]
            .into_iter()
            .flat_map(|scale| {
                [
                    leaf("Scale", &[DM_TYPE_FLOAT64], &scale.to_le_bytes()),
                    leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], b"n\0m\0"),
                ]
            })
            .collect();
        for (axes, expected_y) in [
            (vec![axis(500.), axis(250.), axis(250.)], Some(0.25)),
            (
                vec![axis(500.), tag(20, "", group(vec![])), axis(250.)],
                None,
            ),
            (flat, Some(0.25)),
        ] {
            let dims = tag(
                20,
                "Dimensions",
                group(
                    (0..3)
                        .map(|_| leaf("", &[DM_TYPE_INT32], &2u32.to_le_bytes()))
                        .collect(),
                ),
            );
            let axes = tag(20, "Dimension", group(axes));
            let data = tag(
                20,
                "ImageData",
                group(vec![
                    dims,
                    tag(20, "Calibrations", group(vec![axes])),
                    leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                    leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 8], &[1; 8]),
                ]),
            );
            let mut bytes = 3u32.to_be_bytes().to_vec();
            bytes.extend([0; 4]);
            bytes.extend(1u32.to_be_bytes());
            bytes.extend(group(vec![tag(
                20,
                "ImageList",
                group(vec![tag(20, "", group(vec![data]))]),
            )]));
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            let mut reader = GatanReader::new();
            reader.set_id(file.path()).unwrap();
            let ome = reader.ome_metadata().unwrap();
            let image = &ome.images[0];
            assert_eq!(image.physical_size_x, Some(0.5));
            assert_eq!(image.physical_size_y, expected_y);
            assert_eq!(image.physical_size_z, Some(0.25));
        }
    }

    #[test]
    fn dm3_flat_calibration_never_borrows_thumbnail_scales() {
        let entry = |pixel: u8, scales: &[f64]| {
            let dims = tag(
                20,
                "Dimensions",
                group(vec![
                    leaf("", &[DM_TYPE_INT32], &1u32.to_le_bytes()),
                    leaf("", &[DM_TYPE_INT32], &1u32.to_le_bytes()),
                ]),
            );
            let mut tags = vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 1], &[pixel]),
            ];
            if !scales.is_empty() {
                let flat = scales
                    .iter()
                    .map(|scale| leaf("Scale", &[DM_TYPE_FLOAT64], &scale.to_le_bytes()))
                    .collect();
                tags.push(tag(20, "Dimension", group(flat)));
            }
            tag(20, "", group(vec![tag(20, "ImageData", group(tags))]))
        };
        for (scales, expected) in [
            (&[][..], (None, None)),
            (&[2., 3.][..], (Some(2.), Some(3.))),
        ] {
            let mut bytes = 3u32.to_be_bytes().to_vec();
            bytes.extend([0; 4]);
            bytes.extend(1u32.to_be_bytes());
            bytes.extend(group(vec![tag(
                20,
                "ImageList",
                group(vec![entry(1, &[10., 20.]), entry(2, scales)]),
            )]));
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            let mut reader = GatanReader::new();
            reader.set_id(file.path()).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [2]);
            let ome = reader.ome_metadata().unwrap();
            let image = &ome.images[0];
            assert_eq!((image.physical_size_x, image.physical_size_y), expected);
        }
    }

    #[test]
    fn dm3_padded_units_and_skipped_annotation_text_preserve_calibration_and_pixels() {
        let utf16 = |label: &str, value: &str| {
            let bytes: Vec<_> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
            leaf(
                label,
                &[DM_TYPE_ARRAY, DM_TYPE_UINT16, (bytes.len() / 2) as u32],
                &bytes,
            )
        };
        let image = tag(
            20,
            "ImageData",
            group(vec![
                tag(
                    20,
                    "Dimensions",
                    group(vec![leaf("", &[DM_TYPE_STRING, 1], b"2"), utf16("", "1")]),
                ),
                tag(
                    20,
                    "Dimension",
                    group(vec![
                        leaf("Scale", &[DM_TYPE_STRING, 5], b" 250\0"),
                        leaf("Units", &[DM_TYPE_STRING, 4], b"nm\0\0"),
                        utf16("Scale", "500"),
                        leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 3], b"n\0\0\0m\0"),
                    ]),
                ),
                leaf("DataType", &[DM_TYPE_STRING, 1], b"6"),
                leaf("Voltage", &[DM_TYPE_STRING, 6], b"120000"),
                leaf("Voltage", &[DM_TYPE_ARRAY, DM_TYPE_CHAR, 2], &[0, 0]),
                utf16("Microscope Info", "Instrument (Mode STEM)"),
                tag(20, "Microscope Info", group(vec![])),
                utf16("Sample Time", "0.25"),
                leaf("xPos", &[DM_TYPE_STRING, 4], b"-1.5"),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 2], &[1, 2]),
            ]),
        );
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![
            tag(
                20,
                "AnnotationGroupList",
                group(vec![
                    leaf("Text", &[DM_TYPE_STRING, 4], b"text"),
                    leaf("Text", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 5000], &[65; 10000]),
                ]),
            ),
            tag(
                20,
                "ImageList",
                group(vec![tag(20, "", group(vec![image]))]),
            ),
        ]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        for level in [
            MetadataLevel::Minimal,
            MetadataLevel::NoOverlays,
            MetadataLevel::All,
        ] {
            reader.set_metadata_options(MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(file.path()).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [1, 2]);
            assert_eq!(reader.voltage(), Some(120000.0));
            assert_eq!(reader.acquisition_mode(), Some("STEM"));
            assert_eq!(reader.sample_time(), Some(0.25));
            assert_eq!(reader.position().0, Some(-1.5));
            let ome = reader.ome_metadata().unwrap();
            let image = &ome.images[0];
            let sizes = (image.physical_size_x, image.physical_size_y);
            assert_eq!(
                sizes,
                if level == MetadataLevel::Minimal {
                    (None, None)
                } else {
                    (Some(0.25), Some(0.5))
                }
            );
        }
    }

    #[test]
    fn dm3_axis_units_before_scale_stay_in_their_own_group() {
        let dims = tag(
            20,
            "Dimensions",
            group(vec![
                leaf("", &[DM_TYPE_INT32], &2u32.to_le_bytes()),
                leaf("", &[DM_TYPE_INT32], &1u32.to_le_bytes()),
            ]),
        );
        let axes = tag(
            20,
            "Dimension",
            group(vec![
                tag(
                    20,
                    "",
                    group(vec![leaf("Scale", &[DM_TYPE_FLOAT64], &2f64.to_le_bytes())]),
                ),
                tag(
                    20,
                    "",
                    group(vec![
                        leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], b"n\0m\0"),
                        leaf("Scale", &[DM_TYPE_FLOAT64], &250f64.to_le_bytes()),
                    ]),
                ),
            ]),
        );
        let image = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                axes,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf("Data", &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 2], &[1, 2]),
            ]),
        );
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 4]);
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![tag(
            20,
            "ImageList",
            group(vec![tag(20, "", group(vec![image]))]),
        )]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].physical_size_x, Some(2.0));
        assert_eq!(ome.images[0].physical_size_y, Some(0.25));
    }

    #[test]
    fn dm3_payload_byte_orders_utf16_axis_units_and_incomplete_montage() {
        // Big-endian payload with a 16-bit dimension and 16-bit pixels.
        let dims = tag(
            20,
            "Dimensions",
            group(vec![
                leaf("", &[DM_TYPE_UINT16], &2u16.to_be_bytes()),
                leaf("", &[DM_TYPE_INT32], &1u32.to_be_bytes()),
            ]),
        );
        let data = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &10i32.to_be_bytes()),
                leaf(
                    "Data",
                    &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2],
                    &[0x12, 0x34, 0xab, 0xcd],
                ),
            ]),
        );
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend([0; 8]);
        bytes.extend(group(vec![tag(
            20,
            "ImageList",
            group(vec![tag(20, "", group(vec![data]))]),
        )]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        assert!(!reader.metadata().is_little_endian);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            [0xab, 0xcd]
        );
        let dimensions = tag(
            20,
            "Dimensions",
            group(
                vec![2i32, 1, 3]
                    .into_iter()
                    .map(|n| leaf("", &[DM_TYPE_INT32], &n.to_le_bytes()))
                    .collect(),
            ),
        );
        let calibration = tag(
            20,
            "Dimension",
            group(vec![
                leaf("Scale", &[DM_TYPE_FLOAT64], &250f64.to_le_bytes()),
                leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], b"n\0m\0"),
                leaf("Scale", &[DM_TYPE_FLOAT64], &1.5f64.to_le_bytes()),
                leaf("Units", &[DM_TYPE_ARRAY, DM_TYPE_UINT16, 2], b"u\0m\0"),
            ]),
        );
        let data = tag(
            20,
            "ImageData",
            group(vec![
                leaf("Labels", &[DM_TYPE_ARRAY, DM_TYPE_STRING, 3, 2], b"abcxyz"),
                leaf(
                    "Matrix",
                    &[DM_TYPE_ARRAY, DM_TYPE_ARRAY, DM_TYPE_UINT16, 2, 3],
                    &[0; 12],
                ),
                leaf(
                    "Pairs",
                    &[
                        DM_TYPE_ARRAY,
                        DM_TYPE_STRUCT,
                        0,
                        2,
                        0,
                        DM_TYPE_UINT16,
                        0,
                        DM_TYPE_FLOAT32,
                        3,
                    ],
                    &[0; 18],
                ),
                dimensions,
                calibration,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf(
                    "Data",
                    &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 6],
                    &[1, 2, 3, 4, 5, 6],
                ),
            ]),
        );
        let positions = tag(
            20,
            "Stage Position",
            group(vec![
                leaf("Stage X", &[DM_TYPE_FLOAT64], &1f64.to_le_bytes()),
                leaf("xPos (global)", &[DM_TYPE_FLOAT64], &4f64.to_le_bytes()),
                leaf("Sample Time", &[DM_TYPE_STRING, 4], b"0.25"),
                leaf("Stage X", &[DM_TYPE_FLOAT64], &2f64.to_le_bytes()),
            ]),
        );
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend(0u32.to_be_bytes());
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![
            tag(20, "ImageList", group(vec![tag(20, "", group(vec![data]))])),
            tag(20, "Montage", group(vec![positions])),
        ]));
        let path =
            std::env::temp_dir().join(format!("gatan_calibration_{}.dm3", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].physical_size_x, Some(0.25));
        assert_eq!(ome.images[0].physical_size_y, Some(1.5));
        assert_eq!(reader.stage_positions().0.len(), 2);
        assert_eq!(reader.position().0, Some(4.));
        assert_eq!(ome.images[0].planes[0].position_x, Some(1.));
        assert_eq!(ome.images[0].planes[0].exposure_time, Some(0.25));
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.open_bytes_region(2, 1, 0, 1, 1).unwrap(), [6]);
        assert!(reader.open_bytes_region(0, 0, 0, 0, 1).is_err());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn dm3_sparse_stage_coordinates_stay_with_their_montage_tile() {
        let dims = tag(
            20,
            "Dimensions",
            group(
                [1i32, 1, 5]
                    .into_iter()
                    .map(|n| leaf("", &[DM_TYPE_INT32], &n.to_le_bytes()))
                    .collect(),
            ),
        );
        let data = tag(
            20,
            "ImageData",
            group(vec![
                dims,
                leaf("DataType", &[DM_TYPE_INT32], &6i32.to_le_bytes()),
                leaf(
                    "Data",
                    &[DM_TYPE_ARRAY, DM_TYPE_UINT8, 5],
                    &[10, 11, 12, 13, 14],
                ),
            ]),
        );
        let positions = [
            [Some(1.), None, None],
            [None, None, None],
            [None, Some(2.), None],
            [Some(3.), Some(4.), Some(5.)],
            [None, None, None],
        ];
        let tiles = positions
            .iter()
            .map(|coords| {
                let leaves = ["Stage X", "Stage Y", "Stage Z"]
                    .into_iter()
                    .zip(coords)
                    .filter_map(|(name, value)| {
                        value.map(|v: f64| leaf(name, &[DM_TYPE_FLOAT64], &v.to_le_bytes()))
                    })
                    .collect();
                tag(20, "", group(leaves))
            })
            .collect();
        let mut bytes = 3u32.to_be_bytes().to_vec();
        bytes.extend(0u32.to_be_bytes());
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(group(vec![
            tag(20, "ImageList", group(vec![tag(20, "", group(vec![data]))])),
            tag(
                20,
                "Montage",
                group(vec![tag(20, "Stage Position", group(tiles))]),
            ),
            tag(
                20,
                "Stage Position",
                group(vec![leaf(
                    "Stage X",
                    &[DM_TYPE_FLOAT64],
                    &99f64.to_le_bytes(),
                )]),
            ),
        ]));
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = GatanReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.series_count(), 5);
        assert_eq!(reader.stage_positions().0.len(), 4);
        for (index, expected) in positions.into_iter().enumerate() {
            reader.set_series(index).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [10 + index as u8]);
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images.len(), 5);
            let plane = &ome.images[index].planes[0];
            assert_eq!(
                [plane.position_x, plane.position_y, plane.position_z],
                expected
            );
            assert_eq!(plane.position_z_unit.is_some(), index == 3);
        }
    }

    #[test]
    fn minimal_dm2_skips_trailing_metadata_and_retries_split_records() {
        for name_len in [8, 8200] {
            let name = "N".repeat(name_len);
            let mut bytes = Vec::new();
            for (key, value) in [
                ("Acquisition Date", "5/14/7"),
                ("Acquisition Time", "1:02:03 PM"),
                ("Name", name.as_str()),
                ("Operator", "Jane Doe"),
            ] {
                bytes.extend((key.len() as i16).to_be_bytes());
                bytes.extend(key.as_bytes());
                bytes.extend(1i32.to_be_bytes());
                bytes.extend(4i32.to_be_bytes());
                bytes.extend(b"TEXT");
                bytes.extend(2i32.to_be_bytes());
                bytes.extend((value.len() as i32).to_be_bytes());
                bytes.extend(value.as_bytes());
                bytes.extend([0; 16]);
            }
            bytes.resize(32768, 0);
            let mut input = bytes.as_slice();
            let meta = read_dm2_metadata(&mut input, true).unwrap();
            assert!(matches!(meta.get("Name"), Some(MetadataValue::String(s)) if s == &name));
            assert!(!meta.contains_key("Operator"));
            if name_len == 8 {
                assert_eq!(input.len(), bytes.len() - 8192);
            }
        }
    }

    #[test]
    fn dm2_footer_terminates_on_short_padding_after_extra_tags() {
        let mut meta = HashMap::new();
        // A short zero tail formerly rewound to the same offset forever.
        parse_dm2_metadata(&[0; 10], false, &mut meta);
        assert!(meta.is_empty());

        let mut bytes = vec![0, 1, b'X', 0, 0, 0, 0];
        bytes.extend(53i16.to_be_bytes());
        bytes.extend(2i32.to_be_bytes());
        bytes.extend(b"nm");
        bytes.extend([0; 4]);
        parse_dm2_metadata(&bytes, false, &mut meta);
        assert_eq!(meta.len(), 1);
        assert!(
            matches!(meta.get("Physical size units"), Some(MetadataValue::String(unit)) if unit == "nm")
        );
    }

    #[test]
    fn dm2_truncated_array_does_not_invent_values_at_eof() {
        for kind in [b"bool", b"shor"] {
            let mut bytes = vec![0, 1, b'X', 0, 0, 0, 1, 0, 0, 0, 4];
            bytes.extend_from_slice(kind);
            bytes.extend(i32::MIN.to_be_bytes()); // unused extra
            bytes.extend(4i32.to_be_bytes());
            bytes.extend([0, 1]);
            let mut meta = HashMap::new();
            parse_dm2_metadata(&bytes, false, &mut meta);
            assert!(meta.is_empty());
            bytes.extend([0, 1]);
            parse_dm2_metadata(&bytes, false, &mut meta);
            assert!(meta.contains_key("X"));
        }
    }

    #[test]
    fn dm2_footer_projects_acquisition_operator_and_detector() {
        let path = std::env::temp_dir().join(format!("gatan_tags_{}.dm2", std::process::id()));
        let mut bytes = vec![0; 24 + 1 + 35];
        bytes[..4].copy_from_slice(&DM2_MAGIC_BYTES.to_be_bytes());
        bytes[16..22].copy_from_slice(&[0, 1, 0, 1, 0, 1]);
        bytes[24] = 42;
        for (label, value) in [
            ("Name", "Test"),
            ("Acquisition Date", "5/14/7"),
            ("Acquisition Time", "1:02:03 PM"),
            ("Operator", "Jane Doe"),
            ("Binning", "2.0"),
        ] {
            bytes.extend((label.len() as i16).to_be_bytes());
            bytes.extend(label.as_bytes());
            bytes.extend(1i32.to_be_bytes());
            bytes.extend(4i32.to_be_bytes());
            bytes.extend(b"TEXT");
            bytes.extend(2i32.to_be_bytes());
            bytes.extend((value.len() as i32).to_be_bytes());
            bytes.extend(value.as_bytes());
            bytes.extend([0; 16]);
        }
        std::fs::write(&path, bytes).unwrap();
        let mut reader = GatanDm2Reader::new();
        reader.set_id(&path).unwrap();
        assert!(
            matches!(reader.metadata().series_metadata.get("Acquisition Date"), Some(MetadataValue::String(raw)) if raw == "5/14/7")
        );
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(
            ome.images[0].acquisition_date.as_deref(),
            Some("2007-05-14T13:02:03")
        );
        assert_eq!(
            ome.images[0].channels[0]
                .detector_settings_binning
                .as_deref(),
            Some("2x2")
        );
        assert_eq!(
            ome.images[0].channels[0].detector_ref,
            ome.instruments[0].detectors[0].id
        );
        assert_eq!(ome.experimenters[0].last_name.as_deref(), Some("Doe"));
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        let minimal = reader.ome_metadata().unwrap();
        assert_eq!(
            minimal.images[0].acquisition_date,
            ome.images[0].acquisition_date
        );
        assert!(minimal.experimenters.is_empty());
        assert_eq!(reader.open_bytes(0).unwrap(), [42]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            dm2_acquisition_date("29/2/2000", "12:00:00 AM").as_deref(),
            Some("2000-02-29T00:00:00")
        );
        assert_eq!(dm2_acquisition_date("2/29/2001", "00:00:00"), None);
    }

    #[test]
    fn dm2_double_precision_region_keeps_big_endian_samples() {
        let path = std::env::temp_dir().join(format!("gatan_double_{}.dm2", std::process::id()));
        let mut bytes = vec![0; 24];
        bytes[..4].copy_from_slice(&DM2_MAGIC_BYTES.to_be_bytes());
        bytes[16..22].copy_from_slice(&[0, 3, 0, 2, 0, 8]);
        for v in 1..=6 {
            bytes.extend(f64::from(v).to_be_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        let mut reader = GatanDm2Reader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().pixel_type, PixelType::Float64);
        #[cfg(unix)]
        std::fs::remove_file(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), bytes[24..]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [2f64.to_be_bytes(), 5f64.to_be_bytes()].concat()
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn set_id_rejects_non_dm3_dm4_version_like_java() {
        let path = std::env::temp_dir().join(format!(
            "bioformats_gatan_bad_version_{}.dm3",
            std::process::id()
        ));
        let mut bytes = vec![0u8; 16];
        bytes[3] = 2; // big-endian int32 version = 2
        std::fs::write(&path, bytes).unwrap();

        let mut reader = GatanReader::new();
        let err = reader.set_id(&path).unwrap_err();

        assert!(err.to_string().contains("invalid header"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn split_montage_series_reads_absolute_plane_like_java() {
        let path = std::env::temp_dir().join(format!(
            "bioformats_gatan_split_montage_{}.dm4",
            std::process::id()
        ));
        std::fs::write(&path, [1, 2, 3, 4]).unwrap();

        let mut reader = GatanReader {
            file: Some(File::open(&path).unwrap()),
            level: MetadataLevel::All,
            path: Some(path.clone()),
            meta: Some(ImageMetadata {
                size_x: 1,
                size_y: 1,
                size_z: 2,
                size_c: 1,
                size_t: 1,
                pixel_type: PixelType::Uint8,
                bits_per_pixel: 8,
                image_count: 2,
                dimension_order: DimensionOrder::XYZTC,
                is_rgb: false,
                is_interleaved: false,
                is_indexed: false,
                is_little_endian: true,
                resolution_count: 1,
                thumbnail: false,
                series_metadata: HashMap::new(),
                lookup_table: None,
                modulo_z: None,
                modulo_c: None,
                modulo_t: None,
            }),
            pixel_data_offset: 0,
            pixel_data_len: 4,
            dm_data_type: 6,
            physical_size_x: None,
            physical_size_y: None,
            physical_size_z: None,
            version: 4,
            mag: None,
            voltage: None,
            gamma: None,
            timestamp: None,
            signed: false,
            sample_time: Some(0.25),
            pos_x: None,
            pos_y: None,
            pos_z: None,
            found_montage: true,
            stage_x: vec![10.0, 20.0],
            stage_y: vec![11.0, 21.0],
            stage_z: vec![12.0, 22.0],
            acquisition_mode: None,
            shapes: Vec::new(),
            current_series: 0,
            montage_series_count: 2,
        };

        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![2]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3]);

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 2);
        assert_eq!(ome.instruments.len(), 1);
        assert_eq!(ome.images[0].name.as_deref(), Some("Tile #1"));
        assert_eq!(ome.images[0].planes[1].position_x, Some(10.0));
        assert_eq!(ome.images[1].name.as_deref(), Some("Tile #2"));
        assert_eq!(ome.images[1].instrument_ref, Some(0));
        let plane = ome.images[1].planes.first().unwrap();
        assert_eq!(plane.position_x, Some(20.0));
        assert_eq!(plane.position_y, Some(21.0));
        assert_eq!(plane.position_z, Some(22.0));
        assert_eq!(plane.position_z_unit.as_deref(), Some("reference frame"));
        reader.level = MetadataLevel::Minimal;
        let minimal = reader.ome_metadata().unwrap();
        assert_eq!(minimal.images.len(), 2);
        assert_eq!(minimal.images[1].name.as_deref(), Some("Tile #2"));
        assert!(minimal.instruments.is_empty());

        let _ = std::fs::remove_file(path);
    }

    // Pure-logic port of GatanReader's "Microscope Info" → acquisition mode
    // derivation (GatanReader.java:344-361).
    #[test]
    fn acquisition_mode_parsing() {
        assert_eq!(acquisition_mode_from_info(None), None);
        assert_eq!(acquisition_mode_from_info(Some("")), None);
        // "(Mode <value> ...)" → first word after "Mode" (info is split on '(',
        // matching Java info.split("\\("), so the '(' is consumed).
        assert_eq!(
            acquisition_mode_from_info(Some("Microscope (Mode STEM stuff")).as_deref(),
            Some("STEM")
        );
        // A "Mode TEM <more>" token reduces to exactly "TEM", which Java remaps
        // to "Other" (GatanReader.java:359).
        assert_eq!(
            acquisition_mode_from_info(Some("(Mode TEM more")).as_deref(),
            Some("Other")
        );
    }

    #[test]
    fn vendor_modes_are_preserved_on_reader_and_projected_to_valid_ome_values() {
        let mut reader = GatanReader::new();
        reader.meta = Some(ImageMetadata {
            size_x: 1,
            size_y: 1,
            ..Default::default()
        });
        for (info, raw, projected) in [
            ("(Model XYZ) (Mode STEM)", "STEM", "Other"),
            ("(Mode STEM) (Mode TEM)", "Other", "Other"),
            ("(Mode Widefield)", "Widefield", "WideField"),
        ] {
            reader.acquisition_mode = acquisition_mode_from_info(Some(info));
            assert_eq!(reader.acquisition_mode(), Some(raw));
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(
                ome.images[0].channels[0].acquisition_mode.as_deref(),
                Some(projected)
            );
            assert!(ome
                .to_ome_xml(reader.metadata())
                .contains(&format!("AcquisitionMode=\"{projected}\"")));
        }
        assert_eq!(acquisition_mode_from_info(Some("(Model XYZ)")), None);
    }

    #[test]
    fn dm2_ome_metadata_converts_physical_size_extra_tags() {
        for (unit, expected) in [
            (b"nm".as_slice(), Some(0.00125)),
            (b"\xb5m\0\0".as_slice(), Some(1.25)),
            ("µm".as_bytes(), Some(1.25)),
            (b"\xc5".as_slice(), Some(0.000125)),
            (b"px".as_slice(), None),
            (b"mrad".as_slice(), None),
            (b"Hz".as_slice(), None),
        ] {
            let mut bytes = vec![0; 24 + 1 + 35];
            bytes[..4].copy_from_slice(&DM2_MAGIC_BYTES.to_be_bytes());
            bytes[16..22].copy_from_slice(&[0, 1, 0, 1, 0, 1]);
            bytes.extend([0, 4]);
            bytes.extend(b"Test");
            bytes.extend(0i32.to_be_bytes()); // switch to extra tags
            for (tag, value) in [(31i16, 1.25f32), (32, 2.5)] {
                bytes.extend(tag.to_be_bytes());
                bytes.extend(4i32.to_be_bytes());
                bytes.extend(value.to_be_bytes());
            }
            bytes.extend(53i16.to_be_bytes());
            bytes.extend((unit.len() as i32).to_be_bytes());
            bytes.extend(unit);
            // A partial trailing tag header must not erase the valid width.
            bytes.extend(31i16.to_be_bytes());
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), bytes).unwrap();
            let mut reader = GatanDm2Reader::new();
            reader.set_id(file.path()).unwrap();
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].physical_size_x, expected);
            assert_eq!(ome.images[0].physical_size_y, expected.map(|n| n * 2.0));
            assert!(
                matches!(reader.metadata().series_metadata.get("Physical width"), Some(MetadataValue::String(raw)) if raw == "1.25")
            );
        }
    }

    // Pure-logic port of GatanReader's ROI emission switch
    // (GatanReader.java:397-460): verifies the type-code → OmeShape mapping and
    // the coordinate math for each annotation type, plus that unknown codes are
    // skipped and `nextROI` only advances for emitted shapes.
    #[test]
    fn roi_shape_emission() {
        use crate::common::ome_metadata::OmeShape;
        let shapes = vec![
            RoiShape {
                type_code: SHAPE_LINE,
                x1: 1.0,
                y1: 2.0,
                x2: 3.0,
                y2: 4.0,
                text: Some("L".into()),
                ..Default::default()
            },
            RoiShape {
                type_code: SHAPE_RECTANGLE,
                // Java reads y1,x1,y2,x2 from the "Rectangle" struct.
                x1: 10.0,
                y1: 20.0,
                x2: 30.0,
                y2: 50.0,
                ..Default::default()
            },
            RoiShape {
                type_code: SHAPE_ELLIPSE,
                x1: 0.0,
                y1: 0.0,
                x2: 8.0,
                y2: 4.0,
                ..Default::default()
            },
            RoiShape {
                type_code: SHAPE_TEXT,
                x1: 5.0,
                y1: 6.0,
                text: Some("hello".into()),
                font_size: Some(12.0),
                ..Default::default()
            },
            // Unknown code → skipped, must not advance the ROI index.
            RoiShape {
                type_code: 99,
                ..Default::default()
            },
        ];

        let rois = roi_shapes_to_ome_rois(&shapes);
        assert_eq!(rois.len(), 4, "unknown ROI type is skipped");

        assert_eq!(rois[0].id.as_deref(), Some("ROI:0"));
        assert!(matches!(
            rois[0].shapes[0],
            OmeShape::Line { x1, y1, x2, y2, .. }
                if x1 == 1.0 && y1 == 2.0 && x2 == 3.0 && y2 == 4.0
        ));

        assert_eq!(rois[1].id.as_deref(), Some("ROI:1"));
        assert!(matches!(
            rois[1].shapes[0],
            OmeShape::Rectangle { x, y, width, height, .. }
                if x == 10.0 && y == 20.0 && width == 20.0 && height == 30.0
        ));

        // Ellipse: centre = x1+rx, y1+ry; radii = (x2-x1)/2, (y2-y1)/2.
        assert!(matches!(
            rois[2].shapes[0],
            OmeShape::Ellipse { x, y, radius_x, radius_y, .. }
                if x == 4.0 && y == 2.0 && radius_x == 4.0 && radius_y == 2.0
        ));

        let mut reader = GatanReader::new();
        reader.meta = Some(ImageMetadata::default());
        reader.shapes = shapes;
        reader.found_montage = true;
        reader.montage_series_count = 2;
        reader.set_series(1).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert!(ome.images[1].roi_refs.is_empty());
        assert_eq!(ome.images[0].roi_refs, ["ROI:0", "ROI:1", "ROI:2", "ROI:3"]);
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::NoOverlays,
            ..Default::default()
        });
        let ome = reader.ome_metadata().unwrap();
        assert!(ome.rois.is_empty() && ome.images[0].roi_refs.is_empty());
        assert_eq!(rois[3].id.as_deref(), Some("ROI:3"));
        assert_eq!(rois[3].name.as_deref(), Some("hello"));
        assert!(matches!(
            rois[3].shapes[0],
            OmeShape::Label { x, y, text:Some(ref text),font_size:Some(12.0), .. } if x == 5.0 && y == 6.0 && text=="hello"
        ));
    }

    // Real DM3 file: confirms the newly-captured scalar data fields (version,
    // mag, voltage, gamma, signed) are parsed, and that mag/voltage are surfaced
    // into OME (objective magnification, detector settings voltage).
    #[test]
    fn real_dm3_captured_fields() {
        let path = testdata("dm3/clem_fig3b.dm3");
        if !path.exists() {
            eprintln!("SKIP real_dm3_captured_fields: {} absent", path.display());
            return;
        }
        let mut r = GatanReader::new();
        r.set_id(&path).expect("set_id dm3");

        assert_eq!(r.version(), 3);
        assert_eq!(r.magnification(), Some(3000.0));
        assert_eq!(r.voltage(), Some(100000.0));
        assert_eq!(r.gamma(), Some(0.5));
        assert!(!r.is_signed());
        assert!(!r.found_montage());

        // Series metadata surfaces the captured tags under their Java labels.
        let meta = r.metadata();
        assert!(matches!(
            meta.series_metadata.get("Indicated Magnification"),
            Some(MetadataValue::Float(v)) if (*v - 3000.0).abs() < 1e-9
        ));
        assert!(matches!(
            meta.series_metadata.get("Voltage"),
            Some(MetadataValue::Float(v)) if (*v - 100000.0).abs() < 1e-9
        ));
        assert!(matches!(
            meta.series_metadata.get("Gamma"),
            Some(MetadataValue::Float(v)) if (*v - 0.5).abs() < 1e-9
        ));

        // OME: objective nominal magnification = mag; detector voltage = voltage.
        let ome = r.ome_metadata().expect("ome");
        assert_eq!((r.metadata().size_x, r.metadata().size_y), (4096, 4096));
        assert_eq!(ome.images[0].physical_size_x, Some(0.0037852267269045115));
        assert_eq!(ome.images[0].physical_size_y, Some(0.0037852267269045115));
        assert_eq!(ome.images[0].physical_size_z, None);
        let obj = &ome.instruments[0].objectives[0];
        assert_eq!(obj.nominal_magnification, Some(3000.0));
        assert_eq!(obj.correction.as_deref(), Some("Other"));
        assert_eq!(obj.immersion.as_deref(), Some("Other"));
        // Java exposes every valued tag as original metadata.
        assert!(meta.series_metadata.contains_key("Emission Current (\u{b5}A)"));
        let ch = &ome.images[0].channels[0];
        assert_eq!(ch.detector_settings_voltage, Some(100000.0));
    }

    // Real DM4 montage file: confirms montage detection, per-tile stage
    // positions, signedness from LowLimit, and OME plane positions.
    #[test]
    fn real_dm4_montage_fields() {
        let path = testdata("gatan/SmallMontage0000.dm4");
        if !path.exists() {
            eprintln!("SKIP real_dm4_montage_fields: {} absent", path.display());
            return;
        }
        let mut r = GatanReader::new();
        r.set_id(&path).expect("set_id dm4");

        assert_eq!(r.version(), 4);
        assert_eq!(r.magnification(), Some(1900.0));
        assert_eq!(r.voltage(), Some(120000.0));
        assert!(r.is_signed(), "DM4 file has negative LowLimit → signed");
        assert!(r.found_montage());

        let (sx, sy, sz) = r.stage_positions();
        assert_eq!(sx.len(), 1);
        assert_eq!(sy.len(), 1);
        assert_eq!(sz.len(), 1);

        // OME: the montage tile's stage position is used as the plane position.
        let ome = r.ome_metadata().expect("ome");
        assert_eq!((r.metadata().size_x, r.metadata().size_y), (1024, 1024));
        assert_eq!(ome.images[0].physical_size_x, Some(0.021704670041799545));
        assert_eq!(ome.images[0].physical_size_y, Some(0.021704670041799545));
        assert_eq!(ome.images[0].physical_size_z, None);
        let plane = ome.images[0]
            .planes
            .first()
            .expect("at least one plane with positions");
        assert_eq!(plane.position_x, Some(sx[0]));
        assert_eq!(plane.position_y, Some(sy[0]));
        assert_eq!(plane.position_z, Some(sz[0]));
    }
}
