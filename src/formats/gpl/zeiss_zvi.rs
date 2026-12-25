//! Zeiss ZVI format reader (OLE2/CFB container).
//!
//! ZVI is the Zeiss AxioVision proprietary microscopy format.
//! It uses OLE2 Compound File Binary (CFB) as its container — the same
//! format as old Microsoft Office .doc/.xls files.
//!
//! Key streams:
//!   /Image/CONTENTS            — global metadata (width, height, pixel type)
//!   /Image/Item(N)/CONTENTS    — per-plane pixel data (N is 1-based)
//!   /Image/Item(N)/Tags/CONTENTS — per-plane z/c/t indices

use crate::common::io::InputFile as File;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::date_tools;
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions, MetadataValue,
};
use crate::common::ome_metadata::{
    create_lsid, OmeDetector, OmeExperimenter, OmeInstrument, OmePlane, OmeROI, OmeShape,
};
use crate::common::pixel_type::PixelType;
use crate::common::random_access_input_stream::RandomAccessInputStream;
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;

pub struct ZeissZviReader {
    path: Option<PathBuf>,
    comp: Option<cfb::CompoundFile<File>>,
    meta: Option<ImageMetadata>,
    planes: Vec<ZviPlane>,
    bytes_per_pixel: usize,
    is_rgb: bool,
    /// Number of tiles; each tile is exposed as a separate series, matching
    /// ZeissZVIReader where `totalTiles = offsets.length / getImageCount()` and
    /// `coordinates[i][3]` (the tile index) selects the series.
    tile_count: usize,
    current_series: usize,
    /// OME enrichment harvested from the per-item Tags streams.
    ome_info: ZviOmeInfo,
    metadata_options: MetadataOptions,
}

/// OME metadata harvested from ZVI tag streams, mirroring the subset of
/// BaseZeissReader.parseMainTags that can be backed by already parsed Rust tag
/// streams: image description, physical pixel sizes, objective fields,
/// detector/channel fields, and per-plane exposure/stage metadata.
#[derive(Default, Clone)]
struct ZviOmeInfo {
    image_description: Option<String>,
    physical_size_x: Option<f64>,
    physical_size_y: Option<f64>,
    physical_size_z: Option<f64>,
    objective_magnification: Option<f64>,
    objective_lens_na: Option<f64>,
    objective_immersion: Option<String>,
    objective_working_distance: Option<f64>,
    acquisition_date: Option<String>,
    experimenter_first_name: Option<String>,
    experimenter_last_name: Option<String>,
    experimenter_institution: Option<String>,
    objective_id: Option<String>,
    objective_correction: Option<String>,
    /// channel index -> detector gain
    detector_gain: HashMap<u32, f64>,
    /// channel index -> detector offset
    detector_offset: HashMap<u32, f64>,
    /// cIndex -> exposure time (seconds), BaseZeissReader.exposureTime.
    exposure_time: HashMap<i32, f64>,
    /// BaseZeissReader.timestamps: timepoint -> ISO8601_FORMAT_MS date.
    timestamps: HashMap<usize, String>,
    /// BaseZeissReader.timepoint.
    timepoint: usize,
    /// image item index -> stage X/Y in reference-frame units.
    stage_x: HashMap<usize, f64>,
    stage_y: HashMap<usize, f64>,
    /// channel index -> name
    channel_names: HashMap<u32, String>,
    /// channel index -> emission wavelength (nm)
    emission: HashMap<u32, f64>,
    /// channel index -> excitation wavelength (nm)
    excitation: HashMap<u32, f64>,
    /// channel index -> Java packed false color.
    channel_colors: HashMap<u32, i32>,
    rois: Vec<OmeROI>,
}

struct ZviPlane {
    /// Stream path inside the CFB, e.g. "/Image/Item(1)/CONTENTS"
    stream_path: String,
    /// Original Item(N) index, used to attach per-item Tags to sorted planes.
    image_num: usize,
    z: u32,
    c: u32,
    t: u32,
    /// Tile (mosaic) index — maps to the Bio-Formats series.
    tile: u32,
    /// Byte offset of pixel data within the item stream.
    data_offset: usize,
    is_zlib: bool,
    is_jpeg: bool,
}

/// The immediate parent directory component of a "…/<dir>/Contents" path.
///
/// Java derives `dirName` this way (the directory directly containing the
/// CONTENTS stream) and dispatches on it, so the image-item test must look only
/// at the parent dir, not the whole path — otherwise unrelated nested "Item(n)"
/// directories (Layers, RootFolder Locations, …) would also match.
fn parent_dir(p: &str) -> &str {
    let trimmed = p.strip_suffix('/').unwrap_or(p);
    let last_slash = match trimmed.rfind('/') {
        Some(i) => i,
        None => return "",
    };
    let dir_path = &trimmed[..last_slash];
    match dir_path.rfind('/') {
        Some(i) => &dir_path[i + 1..],
        None => dir_path,
    }
}

/// Port of `MetadataTools.makeSaneDimensionOrder`: keep only XYZCT characters,
/// then append any missing axis in the fixed precedence X, Y, C, Z, T and drop
/// duplicate occurrences. Maps the resulting 5-char string to a [`DimensionOrder`].
fn make_sane_dimension_order(input: &str) -> DimensionOrder {
    let mut order = String::new();
    for ch in input.to_ascii_uppercase().chars() {
        if matches!(ch, 'X' | 'Y' | 'Z' | 'C' | 'T') && !order.contains(ch) {
            order.push(ch);
        }
    }
    for axis in ['X', 'Y', 'C', 'Z', 'T'] {
        if !order.contains(axis) {
            order.push(axis);
        }
    }
    match order.as_str() {
        "XYCTZ" => DimensionOrder::XYCTZ,
        "XYCZT" => DimensionOrder::XYCZT,
        "XYTCZ" => DimensionOrder::XYTCZ,
        "XYTZC" => DimensionOrder::XYTZC,
        "XYZCT" => DimensionOrder::XYZCT,
        "XYZTC" => DimensionOrder::XYZTC,
        // makeSaneDimensionOrder can only yield the six XY-prefixed permutations
        // above; anything else means a logic error, so fall back to XYCZT.
        _ => DimensionOrder::XYCZT,
    }
}

/// The Z/C/T axis characters of a [`DimensionOrder`], in order (X, Y omitted).
fn dimension_order_axes(order: DimensionOrder) -> Vec<char> {
    let s = match order {
        DimensionOrder::XYCTZ => "CTZ",
        DimensionOrder::XYCZT => "CZT",
        DimensionOrder::XYTCZ => "TCZ",
        DimensionOrder::XYTZC => "TZC",
        DimensionOrder::XYZCT => "ZCT",
        DimensionOrder::XYZTC => "ZTC",
    };
    s.chars().collect()
}

fn zvi_tag_name(tag_id: u32) -> &'static str {
    match tag_id {
        515 => "ImageWidth",
        516 => "ImageHeight",
        518 => "PixelType",
        769 => "Scale Factor for X",
        770 => "Scale Unit for X",
        772 => "Scale Factor for Y",
        773 => "Scale Unit for Y",
        1025 | 1047 => "Camera Acquisition Time",
        1284 => "Channel Name",
        1537 => "Title",
        1538 => "Author",
        1540 => "Comments",
        1553 => "Filename",
        1793 => "Acquisition Date",
        1801 => "User Name",
        _ => "Unknown",
    }
}

/// Port of `DataTools.stripString`: drop NUL characters (ZVI strings are stored
/// UTF-16LE, so bytes decode to interleaved NULs) and trim surrounding
/// whitespace. This turns e.g. "C\0y\05" back into "Cy5".
fn strip_string(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .chars()
        .filter(|&c| c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

fn read_zvi_variant(data: &[u8], offset: &mut usize) -> Option<String> {
    let ty = u16::from_le_bytes(data.get(*offset..*offset + 2)?.try_into().ok()?);
    *offset += 2;
    let value = match ty {
        0 | 1 => String::new(),
        2 => {
            let v = i16::from_le_bytes(data.get(*offset..*offset + 2)?.try_into().ok()?);
            *offset += 2;
            v.to_string()
        }
        3 | 22 => {
            let v = i32::from_le_bytes(data.get(*offset..*offset + 4)?.try_into().ok()?);
            *offset += 4;
            v.to_string()
        }
        4 => {
            let v = f32::from_le_bytes(data.get(*offset..*offset + 4)?.try_into().ok()?);
            *offset += 4;
            v.to_string()
        }
        5 | 7 => {
            let v = f64::from_le_bytes(data.get(*offset..*offset + 8)?.try_into().ok()?);
            *offset += 8;
            v.to_string()
        }
        8 | 69 => {
            let len = u32::from_le_bytes(data.get(*offset..*offset + 4)?.try_into().ok()?) as usize;
            *offset += 4;
            let raw = data.get(*offset..*offset + len)?;
            *offset += len;
            strip_string(raw)
        }
        11 => {
            let v = u16::from_le_bytes(data.get(*offset..*offset + 2)?.try_into().ok()?) != 0;
            *offset += 2;
            v.to_string()
        }
        19 | 23 => {
            let v = u32::from_le_bytes(data.get(*offset..*offset + 4)?.try_into().ok()?);
            *offset += 4;
            v.to_string()
        }
        20 | 21 => {
            let v = u64::from_le_bytes(data.get(*offset..*offset + 8)?.try_into().ok()?);
            *offset += 8;
            v.to_string()
        }
        66 => {
            let len = u16::from_le_bytes(data.get(*offset..*offset + 2)?.try_into().ok()?) as usize;
            *offset += 2;
            let raw = data.get(*offset..*offset + len)?;
            *offset += len;
            strip_string(raw)
        }
        _ => return None,
    };
    Some(value)
}

fn read_zero_padded<R: Read>(reader: &mut R, out: &mut [u8]) -> std::io::Result<()> {
    let mut filled = 0usize;
    while filled < out.len() {
        let n = reader.read(&mut out[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(())
}

fn parse_f64_tag(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn zvi_immersion_from_tag(value: &str) -> Option<String> {
    match value.trim().parse::<i32>().ok()? {
        2 => Some("Oil".to_string()),
        3 => Some("Water".to_string()),
        _ => Some("Other".to_string()),
    }
}

fn parse_zvi_objective_name(value: &str) -> (Option<String>, Option<f64>, Option<f64>) {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        let Some(slash) = token.find('/') else {
            continue;
        };
        if slash == 0 {
            continue;
        }
        let mag = token[..slash].trim_end_matches('x').parse::<f64>().ok();
        let na = token[slash + 1..].parse::<f64>().ok();
        let correction = i
            .checked_sub(1)
            .and_then(|prev| tokens.get(prev))
            .map(|s| (*s).to_string());
        return (correction, mag, na);
    }
    (None, None, None)
}

/// Java `BaseZeissReader.parseTimestamp`: days since the ZVI epoch
/// (1900-01-01, Excel leap-year quirk) to UNIX milliseconds; non-numeric
/// values fall back to the US date format.
fn parse_timestamp(s: &str) -> i64 {
    match s.trim().parse::<f64>() {
        Ok(dstamp) => {
            // new DateTime(1900, 1, 1, 0, 0, DateTimeZone.UTC)
            let epoch: i64 = -2_208_988_800_000;
            let millis_in_day: i64 = 24 * 60 * 60 * 1000;
            let mut days = dstamp.floor() as i32;
            let millis = ((dstamp - f64::from(days)) * millis_in_day as f64 + 0.5) as i32;
            days -= 1; // We start on day 1
            if days > 60 {
                // Date prior to 1900-03-01
                days -= 1; // 1900-02-29 is considered a valid date by Excel; correct for this.
            }
            epoch + i64::from(days) * millis_in_day + i64::from(millis)
        }
        Err(_) => {
            let us_format = "MM/dd/yyyy hh:mm:ss aa";
            date_tools::get_time(s, us_format, None)
        }
    }
}

/// Harvest OME-relevant tags from one Tags stream, mirroring
/// BaseZeissReader.parseMainTags. Reads each (value, tagID) record in stream
/// order, tracking the current channel index (tag 2820 "Image Channel Index")
/// so that channel name (1284), emission (16777489), and excitation (16777488)
/// are attributed to the right channel. Physical sizes come from tags 769/772/775
/// ("Scale Factor for X/Y/Z"); Java keeps the first value seen for each.
/// Per-image tags such as exposure time and stage X/Y are attached when
/// `image_num` is the enclosing Item(N), matching ZeissZVIReader.java:246-257
/// and BaseZeissReader.java:934-1014.
///
/// `c_index` is threaded across all item streams to match Java's stateful field.
fn harvest_zvi_ome_tags(
    data: &[u8],
    info: &mut ZviOmeInfo,
    c_index: &mut i32,
    image_num: Option<usize>,
) {
    const TAG_SCALE_X: u32 = 769;
    const TAG_SCALE_Y: u32 = 772;
    const TAG_SCALE_Z: u32 = 775;
    const TAG_CHANNEL_COLOR: u32 = 1282;
    const TAG_CHANNEL_NAME: u32 = 1284;
    const TAG_COMMENTS: u32 = 1540;
    const TAG_ACQUISITION_DATE: u32 = 1793;
    const TAG_USER_COMPANY: u32 = 1795;
    const TAG_USER_NAME: u32 = 1801;
    const TAG_OBJECTIVE_NAME: u32 = 2049;
    const TAG_OBJECTIVE_MAGNIFICATION: u32 = 1412;
    const TAG_OBJECTIVE_MAGNIFICATION_ALT: u32 = 2076;
    const TAG_OBJECTIVE_NA: u32 = 1413;
    const TAG_OBJECTIVE_NA_ALT: u32 = 2077;
    const TAG_OBJECTIVE_WORKING_DISTANCE: u32 = 1415;
    const TAG_OBJECTIVE_WORKING_DISTANCE_ALT: u32 = 2151;
    const TAG_OBJECTIVE_IMMERSION: u32 = 1416;
    const TAG_OBJECTIVE_IMMERSION_ALT: u32 = 2105;
    const TAG_OBJECTIVE_ID: u32 = 2261;
    const TAG_CAMERA_ACQUISITION_TIME: u32 = 1025;
    const TAG_EXPOSURE_TIME_MS: u32 = 2564;
    const TAG_ORCA_ANALOG_GAIN: u32 = 65_633;
    const TAG_ORCA_ANALOG_OFFSET: u32 = 65_634;
    const TAG_STAGE_X: u32 = 2073;
    const TAG_STAGE_Y: u32 = 2074;
    const TAG_CHANNEL_INDEX: u32 = 2820;
    const TAG_EXCITATION: u32 = 16_777_488;
    const TAG_EMISSION: u32 = 16_777_489;

    if data.len() < 12 {
        return;
    }
    let count = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let mut offset = 12;
    for _ in 0..count {
        if offset + 2 >= data.len() {
            break;
        }
        let Some(value) = read_zvi_variant(data, &mut offset) else {
            break;
        };
        if offset + 12 > data.len() {
            break;
        }
        offset += 2;
        let tag_id = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        offset += 10;

        match tag_id {
            TAG_CHANNEL_INDEX => {
                if let Ok(v) = value.trim().parse::<i32>() {
                    *c_index = v;
                }
            }
            TAG_SCALE_X => {
                if info.physical_size_x.is_none() {
                    if let Some(v) = parse_f64_tag(&value) {
                        info.physical_size_x = Some(v);
                    }
                }
            }
            TAG_SCALE_Y => {
                if info.physical_size_y.is_none() {
                    if let Some(v) = parse_f64_tag(&value) {
                        info.physical_size_y = Some(v);
                    }
                }
            }
            TAG_SCALE_Z => {
                if info.physical_size_z.is_none() {
                    if let Some(v) = parse_f64_tag(&value) {
                        info.physical_size_z = Some(v);
                    }
                }
            }
            TAG_COMMENTS => {
                let value = value.trim();
                if !value.is_empty() {
                    info.image_description = Some(value.to_string());
                }
            }
            TAG_ACQUISITION_DATE => {
                // Java: new Timestamp(DateTools.convertDate(parseTimestamp(value),
                // DateTools.UNIX, DateTools.ISO8601_FORMAT_MS)).
                info.acquisition_date = Some(date_tools::convert_date(
                    parse_timestamp(&value),
                    date_tools::UNIX,
                    date_tools::ISO8601_FORMAT_MS,
                ));
            }
            TAG_USER_NAME => {
                let parts: Vec<&str> = value.split_whitespace().collect();
                if parts.len() >= 2 {
                    info.experimenter_first_name = Some(parts[0].to_string());
                    info.experimenter_last_name = Some(parts[parts.len() - 1].to_string());
                }
            }
            TAG_USER_COMPANY => {
                let value = value.trim();
                if !value.is_empty() {
                    info.experimenter_institution = Some(value.to_string());
                }
            }
            TAG_OBJECTIVE_NAME => {
                let (correction, mag, na) = parse_zvi_objective_name(&value);
                if let Some(v) = mag.filter(|v| *v > 0.0) {
                    info.objective_magnification = Some(v);
                }
                if let Some(v) = na.filter(|v| *v > 0.0) {
                    info.objective_lens_na = Some(v);
                }
                if let Some(v) = correction {
                    info.objective_correction = Some(v);
                }
            }
            TAG_OBJECTIVE_MAGNIFICATION | TAG_OBJECTIVE_MAGNIFICATION_ALT => {
                info.objective_magnification = parse_f64_tag(&value).filter(|v| *v > 0.0);
            }
            TAG_OBJECTIVE_ID => {
                let value = value.trim();
                if !value.is_empty() {
                    info.objective_id = Some(format!("Objective:{value}"));
                }
            }
            TAG_OBJECTIVE_NA | TAG_OBJECTIVE_NA_ALT => {
                info.objective_lens_na = parse_f64_tag(&value).filter(|v| *v > 0.0);
            }
            TAG_OBJECTIVE_WORKING_DISTANCE | TAG_OBJECTIVE_WORKING_DISTANCE_ALT => {
                info.objective_working_distance = parse_f64_tag(&value).filter(|v| *v > 0.0);
            }
            TAG_OBJECTIVE_IMMERSION | TAG_OBJECTIVE_IMMERSION_ALT => {
                info.objective_immersion = zvi_immersion_from_tag(&value);
            }
            TAG_CHANNEL_NAME => {
                if *c_index != -1 {
                    info.channel_names
                        .insert(*c_index as u32, value.trim().to_string());
                }
            }
            TAG_CHANNEL_COLOR => {
                if *c_index != -1 {
                    if let Ok(v) = value.trim().parse::<i32>() {
                        info.channel_colors.insert(*c_index as u32, v);
                    }
                }
            }
            TAG_EXPOSURE_TIME_MS => {
                if let Some(v) = parse_f64_tag(&value) {
                    info.exposure_time.entry(*c_index).or_insert(v / 1000.0);
                }
            }
            TAG_CAMERA_ACQUISITION_TIME => {
                if image_num.is_some() {
                    let date = date_tools::convert_date(
                        parse_timestamp(&value),
                        date_tools::UNIX,
                        date_tools::ISO8601_FORMAT_MS,
                    );
                    // First timepoint is duplicated for some reason.
                    if info.timepoint != 0 {
                        info.timestamps.insert(info.timepoint - 1, date);
                    } else {
                        info.timestamps.insert(info.timepoint, date);
                    }
                    info.timepoint += 1;
                }
            }
            TAG_STAGE_X => {
                if let (Some(image_num), Some(v)) = (image_num, parse_f64_tag(&value)) {
                    info.stage_x.insert(image_num, v);
                }
            }
            TAG_STAGE_Y => {
                if let (Some(image_num), Some(v)) = (image_num, parse_f64_tag(&value)) {
                    info.stage_y.insert(image_num, v);
                }
            }
            TAG_ORCA_ANALOG_GAIN => {
                if *c_index != -1 {
                    if let Some(v) = parse_f64_tag(&value) {
                        info.detector_gain.insert(*c_index as u32, v);
                    }
                }
            }
            TAG_ORCA_ANALOG_OFFSET => {
                if *c_index != -1 {
                    if let Some(v) = parse_f64_tag(&value) {
                        info.detector_offset.insert(*c_index as u32, v);
                    }
                }
            }
            TAG_EMISSION => {
                if *c_index != -1 {
                    if let Some(v) = parse_f64_tag(&value) {
                        if v > 0.0 {
                            info.emission.insert(*c_index as u32, v);
                        }
                    }
                }
            }
            TAG_EXCITATION => {
                if *c_index != -1 {
                    if let Some(v) = parse_f64_tag(&value) {
                        if v > 0.0 {
                            info.excitation.insert(*c_index as u32, v);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_zvi_tag_stream(data: &[u8], image_num: usize) -> HashMap<String, MetadataValue> {
    let mut map = HashMap::new();
    if data.len() < 12 {
        return map;
    }
    let count = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let mut offset = 12;
    for i in 0..count {
        let Some(value) = read_zvi_variant(data, &mut offset) else {
            break;
        };
        if offset + 12 > data.len() {
            break;
        }
        offset += 2;
        let tag_id = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]);
        offset += 10;
        map.insert(
            format!("zvi.image.{image_num}.tag.{tag_id}"),
            MetadataValue::String(value.clone()),
        );
        let name = zvi_tag_name(tag_id);
        if name != "Unknown" {
            map.insert(
                format!("zvi.image.{image_num}.{name}"),
                MetadataValue::String(value),
            );
        }
        map.insert(
            format!("zvi.image.{image_num}.tag.{i}.id"),
            MetadataValue::Int(tag_id as i64),
        );
    }
    map
}

impl ZeissZviReader {
    pub fn new() -> Self {
        ZeissZviReader {
            path: None,
            comp: None,
            meta: None,
            planes: Vec::new(),
            bytes_per_pixel: 1,
            is_rgb: false,
            tile_count: 1,
            current_series: 0,
            ome_info: ZviOmeInfo::default(),
            metadata_options: MetadataOptions::default(),
        }
    }
}

impl Default for ZeissZviReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Port of ZeissZVIReader.getNextTag: reads one VARIANT-typed tag value.
fn get_next_tag(s: &mut RandomAccessInputStream) -> Result<String> {
    // See
    // https://msdn.microsoft.com/en-us/library/windows/desktop/ms221170(v=vs.85).aspx
    // for VARENUM enumeration values
    let ty = s.read_short()?;
    Ok(match ty {
        0 | 1 => String::new(),                        // VT_EMPTY / VT_NULL
        2 => s.read_short()?.to_string(),              // VT_I2
        3 | 22 => s.read_int()?.to_string(),           // VT_I4 / VT_INT
        19 | 23 => s.read_unsigned_int()?.to_string(), // VT_UI4 / VT_UINT
        4 => s.read_float()?.to_string(),              // VT_R4
        5 | 7 => s.read_double()?.to_string(),         // VT_R8 / VT_DATE
        20 => s.read_long()?.to_string(),              // VT_I8
        21 => {
            // VT_UI8: new BigInteger(1, raw)
            let mut raw = [0u8; 8];
            s.read_bytes(&mut raw)?;
            u64::from_be_bytes(raw).to_string()
        }
        8 | 69 => {
            // VT_BSTR / VT_STORED_OBJECT
            let len = s.read_int()?;
            s.read_string(len as i64)?
        }
        9 | 13 => {
            // VT_DISPATCH / VT_UNKNOWN
            s.skip_bytes(16);
            String::new()
        }
        11 => (s.read_short()? != 0).to_string(), // VT_BOOL
        63 | 65 => {
            // ??? / VT_BLOB
            let len = s.read_int()?;
            s.skip_bytes(len as i64);
            String::new()
        }
        66 => {
            // VT_STREAM
            let len = s.read_short()?;
            s.read_string(len as i64)?
        }
        _ => {
            let old = s.get_file_pointer();
            while s.read_short()? != 3 && s.get_file_pointer() + 2 < s.length() {}
            let fp = s.get_file_pointer() - 2;
            s.seek(old - 2)?;
            s.read_string(fp - old + 2)?
        }
    })
}

const ZVI_ROI_SIGNATURE: u64 = 0x21fff6977547000d;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZviFeatureType {
    Unknown,
    Point,
    Points,
    Line,
    Caliper,
    Distance,
    MultipleCaliper,
    MultipleDistance,
    Angle3,
    Angle4,
    Circle,
    ScaleBar,
    PolylineOpen,
    AlignedRectangle,
    Rectangle,
    Ellipse,
    PolylineClosed,
    Text,
    Length,
    SplineOpen,
    SplineClosed,
    Lut,
    MeasProfile,
    MeasPoint,
    MeasPoints,
    MeasLine,
    MeasCaliper,
    MeasDistance,
    MeasMultipleCaliper,
    MeasMultipleDistance,
    MeasAngle3,
    MeasAngle4,
    MeasCircle,
    MeasPolylineOpen,
    MeasAlignedRectangle,
    MeasRectangle,
    MeasEllipse,
    MeasPolylineClosed,
    MeasLength,
    MeasSplineOpen,
    MeasSplineClosed,
}

impl ZviFeatureType {
    fn get(value: i32) -> Self {
        match value {
            0 => Self::Point,
            1 => Self::Points,
            2 => Self::Line,
            3 => Self::Caliper,
            4 => Self::Distance,
            5 => Self::MultipleDistance,
            7 => Self::Angle3,
            8 => Self::Angle4,
            9 => Self::Circle,
            10 => Self::ScaleBar,
            12 => Self::PolylineOpen,
            13 => Self::AlignedRectangle,
            14 => Self::Rectangle,
            15 => Self::Ellipse,
            16 => Self::PolylineClosed,
            17 => Self::Text,
            18 => Self::Length,
            19 => Self::SplineOpen,
            20 => Self::SplineClosed,
            21 => Self::Lut,
            28 | 284 => Self::MeasProfile,
            32 => Self::MeasPoint,
            33 => Self::MeasPoints,
            34 => Self::MeasLine,
            35 => Self::MeasCaliper,
            36 => Self::MeasDistance,
            37 => Self::MeasMultipleCaliper,
            38 => Self::MeasMultipleDistance,
            39 => Self::MeasAngle3,
            40 => Self::MeasAngle4,
            41 => Self::MeasCircle,
            42 => Self::MeasPolylineOpen,
            43 => Self::MeasAlignedRectangle,
            44 => Self::MeasRectangle,
            45 => Self::MeasEllipse,
            46 => Self::MeasPolylineClosed,
            48 => Self::MeasLength,
            49 => Self::MeasSplineOpen,
            50 => Self::MeasSplineClosed,
            _ => Self::Unknown,
        }
    }
}

struct ZviParsedShape {
    ty: ZviFeatureType,
    name: Option<String>,
    text: Option<String>,
    points: Vec<(f64, f64)>,
}

/// Port of ZeissZVIReader.parseROIString (the stream's encoding is UTF-16LE).
fn parse_zvi_roi_string(s: &mut RandomAccessInputStream) -> Result<Option<String>> {
    // String is 0x0008 followed by int length for string+NUL.
    while s.get_file_pointer() < s.length() - 4 && s.read_short()? != 8 {}
    if s.get_file_pointer() >= s.length() - 8 {
        return Ok(None);
    }
    let strlen = s.read_int()?;
    if strlen as i64 + s.get_file_pointer() > s.length() {
        return Ok(None);
    }
    // Strip off NUL.
    // Deliberate differences from Java: a string shorter than its NUL gives
    // "" rather than null (null would abort the remaining shapes), and the
    // text is cut at the first embedded NUL instead of keeping NUL garbage.
    let mut text = Some(String::new());
    if strlen >= 2 {
        // Don't read NUL
        let raw = s.read_string(strlen as i64 - 2)?;
        text = Some(raw.split('\0').next().unwrap_or_default().to_string());
        s.skip_bytes(2);
    } else {
        s.skip_bytes(strlen as i64);
    }

    Ok(text)
}

fn zvi_points_to_shape(shape: &ZviParsedShape) -> Vec<OmeShape> {
    let p = &shape.points;
    let none = (None, None, None);
    match shape.ty {
        ZviFeatureType::Point
        | ZviFeatureType::Points
        | ZviFeatureType::MeasPoint
        | ZviFeatureType::MeasPoints => p
            .iter()
            .map(|&(x, y)| OmeShape::Point {
                x,
                y,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            })
            .collect(),
        ZviFeatureType::Line | ZviFeatureType::MeasLine | ZviFeatureType::MeasProfile
            if p.len() >= 2 =>
        {
            vec![OmeShape::Line {
                x1: p[0].0,
                y1: p[0].1,
                x2: p[1].0,
                y2: p[1].1,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            }]
        }
        ZviFeatureType::Circle | ZviFeatureType::MeasCircle if p.len() >= 2 => {
            let radius = ((p[0].0 - p[1].0).powi(2) + (p[0].1 - p[1].1).powi(2)).sqrt();
            vec![
                OmeShape::Ellipse {
                    x: p[0].0,
                    y: p[0].1,
                    radius_x: radius,
                    radius_y: radius,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
                OmeShape::Line {
                    x1: p[0].0,
                    y1: p[0].1,
                    x2: p[1].0,
                    y2: p[1].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
            ]
        }
        ZviFeatureType::ScaleBar if p.len() >= 2 => vec![
            OmeShape::Line {
                x1: p[0].0,
                y1: p[0].1,
                x2: p[1].0,
                y2: p[1].1,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            },
            OmeShape::Point {
                x: p[0].0,
                y: p[0].1,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            },
            OmeShape::Rectangle {
                x: p[0].0,
                y: p[0].1,
                width: p[1].0 - p[0].0,
                height: p[1].1 - p[0].1,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            },
        ],
        ZviFeatureType::PolylineOpen
        | ZviFeatureType::MeasPolylineOpen
        | ZviFeatureType::SplineOpen
        | ZviFeatureType::MeasSplineOpen
            if p.len() >= 2 =>
        {
            vec![OmeShape::Polyline {
                points: p.clone(),
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            }]
        }
        ZviFeatureType::PolylineClosed
        | ZviFeatureType::MeasPolylineClosed
        | ZviFeatureType::SplineClosed
        | ZviFeatureType::MeasSplineClosed
            if p.len() >= 2 =>
        {
            vec![OmeShape::Polygon {
                points: p.clone(),
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            }]
        }
        ZviFeatureType::AlignedRectangle
        | ZviFeatureType::MeasAlignedRectangle
        | ZviFeatureType::Text
            if p.len() >= 3 =>
        {
            vec![
                OmeShape::Point {
                    x: p[0].0,
                    y: p[0].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
                OmeShape::Rectangle {
                    x: p[0].0,
                    y: p[0].1,
                    width: p[2].0 - p[0].0,
                    height: p[2].1 - p[0].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
            ]
        }
        ZviFeatureType::Rectangle | ZviFeatureType::MeasRectangle if p.len() >= 4 => {
            vec![OmeShape::Polygon {
                points: p.iter().take(4).copied().collect(),
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            }]
        }
        ZviFeatureType::Ellipse | ZviFeatureType::MeasEllipse if p.len() >= 3 => {
            vec![OmeShape::Ellipse {
                x: (p[0].0 + p[2].0) / 2.0,
                y: (p[0].1 + p[2].1) / 2.0,
                radius_x: (p[2].0 - p[0].0) / 2.0,
                radius_y: (p[2].1 - p[0].1) / 2.0,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            }]
        }
        ZviFeatureType::Caliper
        | ZviFeatureType::MeasCaliper
        | ZviFeatureType::Distance
        | ZviFeatureType::MeasDistance
        | ZviFeatureType::MultipleCaliper
        | ZviFeatureType::MeasMultipleCaliper
        | ZviFeatureType::MultipleDistance
        | ZviFeatureType::MeasMultipleDistance => {
            let mut point_count = p.len();
            if matches!(
                shape.ty,
                ZviFeatureType::Caliper | ZviFeatureType::MeasCaliper
            ) {
                point_count = point_count.saturating_sub(2);
            }
            p.windows(2)
                .take(point_count.saturating_sub(1))
                .map(|w| OmeShape::Line {
                    x1: w[0].0,
                    y1: w[0].1,
                    x2: w[1].0,
                    y2: w[1].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                })
                .collect()
        }
        ZviFeatureType::Angle3
        | ZviFeatureType::MeasAngle3
        | ZviFeatureType::Angle4
        | ZviFeatureType::MeasAngle4
            if p.len() >= 4 =>
        {
            vec![
                OmeShape::Line {
                    x1: p[0].0,
                    y1: p[0].1,
                    x2: p[1].0,
                    y2: p[1].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
                OmeShape::Line {
                    x1: p[2].0,
                    y1: p[2].1,
                    x2: p[3].0,
                    y2: p[3].1,
                    the_z: none.0,
                    the_t: none.1,
                    the_c: none.2,
                },
            ]
        }
        ZviFeatureType::Length | ZviFeatureType::MeasLength if p.len() >= 6 => p
            .windows(2)
            .take(5)
            .step_by(2)
            .map(|w| OmeShape::Line {
                x1: w[0].0,
                y1: w[0].1,
                x2: w[1].0,
                y2: w[1].1,
                the_z: none.0,
                the_t: none.1,
                the_c: none.2,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Port of ZeissZVIReader.parseROIs (the shape-stream scan).
fn parse_zvi_rois(
    data: &[u8],
    layer_name: &mut Option<String>,
    shapes: &mut Vec<ZviParsedShape>,
) -> Result<()> {
    let mut s = RandomAccessInputStream::from_bytes(data.to_vec());
    s.set_encoding("UTF-16LE");
    s.order(true);

    // Bytes 0x0-1 == 0x3
    // Bytes 0x2-5 == Layer version (04100010)
    // Byte 0x10 == Shape count

    s.seek(2)?;
    let _layer_version = s.read_int()?;

    // Layer name (assumed).  This is usually NULL in most files, so
    // we need to explicitly check whether it's a string prior to
    // parsing it.
    {
        let tmp = s.get_file_pointer();
        if s.read_short()? == 8 {
            s.seek(tmp)?;
            *layer_name = parse_zvi_roi_string(&mut s)?;
        }
    }

    s.skip_bytes(8);

    let roi_count = s.read_short()? as i32;
    let mut roi_found = 0;

    while roi_found < roi_count && s.get_file_pointer() < s.length() - 8 {
        // find next ROI signature
        let mut signature = s.read_long()? as u64;
        while signature != ZVI_ROI_SIGNATURE {
            if s.get_file_pointer() >= s.length() {
                break;
            }
            s.seek(s.get_file_pointer() - 6)?;
            signature = s.read_long()? as u64;
        }
        if s.get_file_pointer() >= s.length() {
            break;
        }

        let roi_offset = s.get_file_pointer() - 8;

        s.seek(roi_offset + 26)?;
        let length = s.read_int()?;

        s.skip_bytes(length as i64 + 6);

        let shape_attr_length = s.read_int()?;
        let ty = ZviFeatureType::get(s.read_int()?);

        if shape_attr_length < 32 {
            // Broken attrs.
            break;
        }
        // read the bounding box
        s.skip_bytes(8);
        let _x1 = s.read_int()?;
        let _y1 = s.read_int()?;
        let _x2 = s.read_int()?;
        let _y2 = s.read_int()?;

        if shape_attr_length >= 72 {
            // Basic shape styling
            s.skip_bytes(16);
            for _ in 0..7 {
                s.read_int()?; // fill/text/draw colour, line width, draw/fill style, strikeout
            }
        }
        if shape_attr_length >= 100 {
            // Font styles
            for _ in 0..5 {
                s.read_int()?; // weight, size, italic, underline, alignment
            }
        }
        if shape_attr_length >= 148 {
            // Line styles
            s.skip_bytes(36);
            for _ in 0..4 {
                s.read_int()?; // line end style, point style, line end size/positions
            }
        }
        if shape_attr_length >= 152 {
            s.read_int()?; // displayTag
        }
        // Deliberate difference from Java: Java tests `>= 152` twice and so
        // reads the charset 4 bytes past a 152-byte attribute block,
        // misaligning the label scan; the charset field needs 156 bytes.
        if shape_attr_length >= 156 {
            s.read_int()?; // charset
        }

        // Label (text).  This label can be NULL in some files, so we
        // need to explicitly check whether it's a string prior to
        // parsing it.  It can also be present 0 or 2 bytes after the
        // ShapeAttrs block, so check for both eventualities.
        let mut text = None;
        {
            let tmp = s.get_file_pointer();
            for _ in 0..2 {
                if s.read_short()? == 8 {
                    s.seek(tmp)?;
                    text = parse_zvi_roi_string(&mut s)?;
                    break;
                }
            }
        }

        // Tag ID
        if s.get_file_pointer() + 8 > s.length() {
            break;
        }
        s.skip_bytes(4);
        let _tag_id = s.read_int()?;

        // Font name
        if parse_zvi_roi_string(&mut s)?.is_none() {
            break;
        }

        // Label (name).
        let name = match parse_zvi_roi_string(&mut s)? {
            Some(v) => (!v.is_empty()).then_some(v),
            None => break,
        };

        // Handle size and point count.
        if s.get_file_pointer() + 20 > s.length() {
            break;
        }
        s.skip_bytes(4);
        let _handle_size = s.read_int()?;
        s.skip_bytes(2);
        let point_count = s.read_int()?;
        s.skip_bytes(6);

        if point_count < 0 || s.get_file_pointer() + 8 * 2 * point_count as i64 > s.length() {
            break;
        }
        let mut points = Vec::with_capacity(point_count as usize);
        for _ in 0..point_count {
            let x = s.read_double()?;
            let y = s.read_double()?;
            points.push((x, y));
        }

        shapes.push(ZviParsedShape {
            ty,
            name,
            text,
            points,
        });

        roi_found += 1;
    }
    Ok(())
}

fn parse_zvi_roi_stream(data: &[u8]) -> Vec<OmeROI> {
    let mut layer_name = None;
    let mut shapes = Vec::new();
    // Java: try { parseROIs(s, ...) } catch (IOException e) {
    //   LOGGER.debug("Could not parse all ROIs.", e); }
    // -- the shapes found before the failure are kept.
    let _ = parse_zvi_rois(data, &mut layer_name, &mut shapes);

    let mut rois = Vec::new();
    for shape in shapes {
        if matches!(shape.ty, ZviFeatureType::Unknown | ZviFeatureType::Lut) {
            continue;
        }
        let ome_shapes = zvi_points_to_shape(&shape);
        if !ome_shapes.is_empty() {
            rois.push(OmeROI {
                id: Some(create_lsid("ROI", &[rois.len()])),
                name: shape.name.or(shape.text),
                shapes: ome_shapes,
            });
        }
    }
    if rois.is_empty() && layer_name.is_some() {
        return Vec::new();
    }
    rois
}

/// Result of parsing a single ZVI item (image) stream.
struct ParsedItem {
    z: u32,
    c: u32,
    t: u32,
    tile: u32,
    size_x: u32,
    size_y: u32,
    bpp: u32,
    data_offset: usize,
    is_zlib: bool,
    is_jpeg: bool,
}

/// Parse one ZVI item ("/Image/Item(N)/CONTENTS") stream.
///
/// Port of the per-image parsing in ZeissZVIReader.fillMetadataPass1.
fn parse_zvi_item(data: &[u8], stream_len: usize) -> Result<Option<ParsedItem>> {
    // Image streams smaller than this are metadata-only and skipped by Java.
    if stream_len <= 1024 {
        return Ok(None);
    }

    // Deliberate difference from Java: end of file inside the item header
    // skips this item (as the Rust reader always did) instead of failing
    // initFile with EOFException; the other planes stay readable.
    let parsed = (|| -> Result<Option<ParsedItem>> {
        // Java: poi.getDocumentStream(name) (a ByteArrayHandle stream); s.order(true).
        let mut s = RandomAccessInputStream::from_bytes(data.to_vec());
        s.order(true);

        for _ in 0..11 {
            get_next_tag(&mut s)?;
        }

        s.skip_bytes(2);
        let len = s.read_int()?.wrapping_sub(20);
        s.skip_bytes(8);

        let zidx = s.read_int()?;
        let cidx = s.read_int()?;
        let tidx = s.read_int()?;
        s.skip_bytes(4);
        let tile_index = s.read_int()?;

        s.skip_bytes(len as i64 - 8);

        for _ in 0..5 {
            get_next_tag(&mut s)?;
        }

        s.skip_bytes(4);
        let size_x = s.read_int()?;
        let size_y = s.read_int()?;
        s.skip_bytes(4);
        // Java reads bpp only for the first valid stream (`if (bpp == 0)`) and
        // otherwise skips the same 4 bytes; the caller keeps the first value.
        let bpp = s.read_int()?;
        if size_x <= 0 || size_y <= 0 {
            return Err(BioFormatsError::Format(format!(
                "ZVI: invalid non-positive image dimensions {size_x}x{size_y}"
            )));
        }
        s.skip_bytes(4);

        let valid = s.read_int()?;

        let check_start = s.get_file_pointer();
        let check = s
            .read_string(4)?
            .trim_matches(|c: char| c <= ' ')
            .to_string();
        // Deliberate difference from Java: when the stream ends inside the
        // check bytes, readString(4) reads fewer bytes and Java's offset
        // (filePointer - 4) points back into `valid`, giving a garbage pixel.
        // Advance past all four bytes so the short plane is zero-padded.
        s.seek(check_start + 4)?;
        let is_zlib = (valid == 0 || valid == 1) && check == "WZL";
        let is_jpeg = (valid == 0 || valid == 1) && !is_zlib;

        // offsets[imageNum] = (int) s.getFilePointer() - 4 (+8 for zlib).
        let mut data_offset = (s.get_file_pointer() as usize).saturating_sub(4);
        if is_zlib {
            data_offset += 8;
        }

        if !is_zlib && !is_jpeg {
            // Validate the offset is in range, but tolerate a plane that is a few
            // bytes short of the declared size: ZeissZVIReader.openBytes reads into
            // a pre-zeroed buffer via readPlane, so a stream that ends a few bytes
            // early (seen in real Zeiss exports) simply leaves the tail zero rather
            // than failing. open_bytes mirrors this by zero-padding and uses the
            // global bpp chosen from the first valid image stream; later item streams
            // may contain non-bpp values in the same field.
            if data_offset > stream_len {
                return Err(BioFormatsError::InvalidData(
                    "ZVI: pixel data offset is past end of stream".into(),
                ));
            }
        }

        Ok(Some(ParsedItem {
            z: zidx.max(0) as u32,
            c: cidx.max(0) as u32,
            t: tidx.max(0) as u32,
            tile: tile_index.max(0) as u32,
            size_x: size_x.max(0) as u32,
            size_y: size_y.max(0) as u32,
            bpp: bpp.max(0) as u32,
            data_offset,
            is_zlib,
            is_jpeg,
        }))
    })();
    match parsed {
        Err(BioFormatsError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        other => other,
    }
}

fn parse_zvi_item_stream<R: Read + Seek>(stream: &mut R) -> Result<Option<ParsedItem>> {
    let stream_len = stream.seek(SeekFrom::End(0)).map_err(BioFormatsError::Io)? as usize;
    stream
        .seek(SeekFrom::Start(0))
        .map_err(BioFormatsError::Io)?;

    let initial_len = stream_len.min(64 * 1024);
    let mut data = vec![0u8; initial_len];
    stream.read_exact(&mut data).map_err(BioFormatsError::Io)?;
    match parse_zvi_item(&data, stream_len) {
        Ok(Some(item)) => Ok(Some(item)),
        // The 64 KiB prefix ended inside the item header: parse the whole
        // stream.
        Ok(None) | Err(_) if initial_len < stream_len => {
            stream
                .seek(SeekFrom::Start(0))
                .map_err(BioFormatsError::Io)?;
            data.resize(stream_len, 0);
            stream.read_exact(&mut data).map_err(BioFormatsError::Io)?;
            parse_zvi_item(&data, stream_len)
        }
        other => other,
    }
}

fn parse_zvi(
    path: &Path,
    parse_overlays: bool,
) -> Result<(
    ImageMetadata,
    Vec<ZviPlane>,
    usize,
    bool,
    usize,
    ZviOmeInfo,
    cfb::CompoundFile<File>,
)> {
    let mut comp = cfb::CompoundFile::open(File::open(path)?)
        .map_err(|e| BioFormatsError::Format(format!("ZVI CFB open error: {e}")))?;

    // ── Enumerate image item streams ─────────────────────────────────────────
    // ZeissZVIReader matches stream names case-insensitively: it uppercases the
    // path and keeps those ending in "CONTENTS" that live under an "ITEM(n)"
    // directory (ZeissZVIReader.java:393-404). The cfb container preserves the
    // original on-disk casing (e.g. ".../Item(0)/Contents"), so we must match
    // without regard to case.
    let item_num = |s: &str| -> u32 {
        // Extract the index from the parent "Item(n)" directory, mirroring
        // getImageNumber (case-insensitive "ITEM").
        let dir = parent_dir(s);
        let upper = dir.to_ascii_uppercase();
        if upper.contains("ITEM") {
            if let Some(open) = dir.find('(') {
                let after = &dir[open + 1..];
                return after
                    .split(')')
                    .next()
                    .and_then(|n| n.trim().parse().ok())
                    .unwrap_or(0);
            }
        }
        0
    };
    let is_item_contents = |p: &str| -> bool {
        // relPath must be exactly CONTENTS (case-insensitive) and the immediate
        // parent dir must be "Image" or contain "ITEM" (ZeissZVIReader:240-266).
        let upper = p.to_ascii_uppercase();
        if !upper.ends_with("/CONTENTS") {
            return false;
        }
        let dir = parent_dir(p).to_ascii_uppercase();
        dir == "IMAGE" || dir.contains("ITEM")
    };
    let mut item_paths: Vec<String> = comp
        .walk()
        .filter_map(|entry| {
            if !entry.is_stream() {
                return None;
            }
            let p = entry.path().to_string_lossy().to_string();
            if is_item_contents(&p) {
                Some(p)
            } else {
                None
            }
        })
        .collect();

    // Numeric sort by item index.
    item_paths.sort_by_key(|p| item_num(p));

    let mut planes: Vec<ZviPlane> = Vec::with_capacity(item_paths.len());
    let mut series_metadata = HashMap::new();
    let mut ome_info = ZviOmeInfo::default();
    let mut c_index: i32 = -1;
    let mut bpp: u32 = 0;
    let mut size_x: u32 = 0;
    let mut size_y: u32 = 0;
    let mut is_jpeg_global = false;

    for stream_path in item_paths {
        let mut stream = match comp.open_stream(&stream_path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let item = match parse_zvi_item_stream(&mut stream) {
            Ok(Some(item)) => item,
            Ok(None) => continue,
            Err(_) => {
                let mut stream = match comp.open_stream(&stream_path) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let mut data = Vec::new();
                if stream.read_to_end(&mut data).is_err() {
                    continue;
                }
                match parse_zvi_item(&data, data.len())? {
                    Some(item) => item,
                    None => continue,
                }
            }
        };
        let item = if item.data_offset > 64 * 1024 {
            // Extremely large item headers are rare; reopen and parse the whole
            // stream so the result is still derived from the same bytes as the
            // original full-read implementation.
            let mut stream = match comp.open_stream(&stream_path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut data = Vec::new();
            if stream.read_to_end(&mut data).is_err() {
                continue;
            }
            let Some(item) = parse_zvi_item(&data, data.len())? else {
                continue;
            };
            item
        } else {
            item
        };

        // bpp / sizeX / sizeY are taken from the first valid image stream.
        if bpp == 0 {
            if !matches!(item.bpp, 1 | 2 | 3 | 6) {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "ZVI: unsupported bytes-per-pixel value {}",
                    item.bpp
                )));
            }
            bpp = item.bpp;
        }
        if size_x == 0 {
            size_x = item.size_x;
        }
        if size_y == 0 {
            size_y = item.size_y;
        }
        if item.is_jpeg {
            is_jpeg_global = true;
        }

        // Keep every image stream, including tiles. ZeissZVIReader records the
        // tile index in coordinates[i][3] and exposes each tile as a series
        // rather than stitching them into a single plane.
        let image_num = item_num(&stream_path) as usize;
        planes.push(ZviPlane {
            stream_path,
            image_num,
            z: item.z,
            c: item.c,
            t: item.t,
            tile: item.tile,
            data_offset: item.data_offset,
            is_zlib: item.is_zlib,
            is_jpeg: item.is_jpeg,
        });
    }

    for plane in &planes {
        let image_num = item_num(&plane.stream_path) as usize;
        // Derive the sibling Tags stream from the item's own "…/Contents" path,
        // preserving on-disk casing (e.g. ".../Item(0)/Tags/Contents").
        let sp = &plane.stream_path;
        let tag_path = match sp.rfind('/') {
            Some(slash) => {
                let (dir, contents) = sp.split_at(slash);
                format!("{dir}/Tags{contents}")
            }
            None => continue,
        };
        if let Ok(mut stream) = comp.open_stream(&tag_path) {
            let mut data = Vec::new();
            if stream.read_to_end(&mut data).is_ok() {
                series_metadata.extend(parse_zvi_tag_stream(&data, image_num));
                harvest_zvi_ome_tags(&data, &mut ome_info, &mut c_index, Some(image_num));
            }
        }
    }

    // Physical pixel sizes live in the top-level "/Image/Tags/Contents" stream
    // (dirName "Tags"), not the per-item Tags. BaseZeissReader parses that stream
    // too; harvest it for the Scale Factor tags. Use a throwaway channel index so
    // any "Image Channel Index" tag here cannot disturb the per-channel mapping.
    if let Ok(mut stream) = comp.open_stream("/Image/Tags/Contents") {
        let mut data = Vec::new();
        if stream.read_to_end(&mut data).is_ok() {
            let mut scratch_index: i32 = -1;
            harvest_zvi_ome_tags(&data, &mut ome_info, &mut scratch_index, None);
        }
    }

    if parse_overlays {
        let mut shape_paths: Vec<String> = comp
            .walk()
            .filter_map(|entry| {
                if !entry.is_stream() {
                    return None;
                }
                let p = entry.path().to_string_lossy().to_string();
                if p.to_ascii_uppercase().ends_with("/CONTENTS")
                    && parent_dir(&p).eq_ignore_ascii_case("Shapes")
                    && p.to_ascii_uppercase().contains("ITEM")
                {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        shape_paths.sort_by_key(|p| item_num(p));
        for shape_path in shape_paths {
            if let Ok(mut stream) = comp.open_stream(&shape_path) {
                let mut data = Vec::new();
                if stream.read_to_end(&mut data).is_ok() {
                    ome_info.rois.extend(parse_zvi_roi_stream(&data));
                }
            }
        }
        for (ri, roi) in ome_info.rois.iter_mut().enumerate() {
            roi.id = Some(create_lsid("ROI", &[ri]));
        }
    }

    if planes.is_empty() {
        return Err(BioFormatsError::Format("ZVI: no image planes found".into()));
    }

    // ── Pixel type from bpp (BaseZeissReader.fillMetadataPass6) ───────────────
    //   bpp 1|3 -> UINT8, bpp 2|6 -> UINT16; isJPEG forces UINT8.
    //   RGB when bpp % 3 == 0.
    let is_rgb = bpp != 0 && bpp % 3 == 0;
    let pixel_type = if is_jpeg_global {
        PixelType::Uint8
    } else if bpp == 1 || bpp == 3 {
        PixelType::Uint8
    } else if bpp == 2 || bpp == 6 {
        PixelType::Uint16
    } else {
        PixelType::Uint8
    };
    let bytes_per_sample = pixel_type.bytes_per_sample();
    // Stored bytes per pixel including RGB channels (matches Java `bpp`).
    let bytes_per_pixel = if is_rgb {
        bytes_per_sample * 3
    } else {
        bytes_per_sample
    };

    // ── Derive dimension sizes from distinct indices ──────────────────────────
    // BaseZeissReader.fillMetadataPass2: sizeZ/sizeT/sizeC = the number of
    // distinct z/t/channel index values (collected across all tiles, since the
    // per-tile coordinate sets are identical).
    let distinct = |sel: &dyn Fn(&ZviPlane) -> u32| -> u32 {
        let mut v: Vec<u32> = planes.iter().map(sel).collect();
        v.sort_unstable();
        v.dedup();
        v.len() as u32
    };
    let size_z = distinct(&|p| p.z);
    let logical_c = distinct(&|p| p.c);
    let size_t = distinct(&|p| p.t);
    let mut size_c = logical_c;
    if is_rgb {
        size_c *= 3;
    }

    // Number of tiles = total planes / per-tile plane count, with each tile a
    // separate series (ZeissZVIReader: totalTiles = offsets.length/imageCount).
    let image_count = size_z * logical_c * size_t;
    let tile_count = if image_count > 0 {
        (planes.len() as u32 / image_count).max(1) as usize
    } else {
        1
    };

    // ── Dimension order (BaseZeissReader.fillMetadataPass4:236-255) ───────────
    // Java builds the order from the per-plane coordinate deltas, walked in the
    // original (item-number) stream order: start with "XY", prepend 'C' for RGB,
    // then append Z/C/T the first time consecutive planes increase along that
    // axis, and finally run makeSaneDimensionOrder to fill any missing axes.
    // `planes` is currently in item-number order, matching `coordinates`.
    let mut order = String::from("XY");
    if is_rgb {
        order.push('C');
    }
    for w in planes.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if b.z > a.z && !order.contains('Z') {
            order.push('Z');
        }
        if b.c > a.c && !order.contains('C') {
            order.push('C');
        }
        if b.t > a.t && !order.contains('T') {
            order.push('T');
        }
    }
    let dimension_order = make_sane_dimension_order(&order);

    // Sort planes so each tile's planes form a contiguous block ordered by the
    // derived dimension order (fastest-varying axis last in the sort key), so
    // `plane_index` maps to the same plane Java resolves via getZCTCoords.
    let axis_key = |p: &ZviPlane, axis: char| -> u32 {
        match axis {
            'Z' => p.z,
            'C' => p.c,
            'T' => p.t,
            _ => 0,
        }
    };
    // Build the (outer..inner) axis list from the order string (skip X, Y).
    let axes: Vec<char> = dimension_order_axes(dimension_order);
    planes.sort_by(|a, b| {
        let mut ord = a.tile.cmp(&b.tile);
        // outer-most axis first; the last axis in `axes` varies fastest, so
        // compare from outermost (axes.last) to innermost (axes.first) by
        // iterating the reversed slice as major→minor.
        for &axis in axes.iter().rev() {
            ord = ord.then_with(|| axis_key(a, axis).cmp(&axis_key(b, axis)));
        }
        ord
    });

    let meta = ImageMetadata {
        size_x,
        size_y,
        size_z,
        size_c,
        size_t,
        pixel_type,
        bits_per_pixel: (bytes_per_sample * 8) as u16,
        image_count,
        dimension_order,
        is_rgb,
        is_interleaved: true,
        is_indexed: !is_rgb && !ome_info.channel_colors.is_empty(),
        is_little_endian: true,
        resolution_count: 1,
        thumbnail: false,
        false_color: true,
        series_metadata,
        lookup_table: None,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    };

    Ok((
        meta,
        planes,
        bytes_per_pixel,
        is_rgb,
        tile_count,
        ome_info,
        comp,
    ))
}

/// Decode pixel data from a ZVI plane stream starting at `data_offset`.
///
/// Port of ZeissZVIReader.openBytes pixel-decode dispatch: the pixel data offset
/// is the precomputed `offsets[index]` (already advanced past the zlib WZL
/// sub-header when `is_zlib`), and the compression flags select the codec.
fn decode_plane_data(data: &[u8], plane: &ZviPlane) -> Result<Vec<u8>> {
    let payload = data.get(plane.data_offset..).ok_or_else(|| {
        BioFormatsError::Format("ZVI: pixel data offset is past end of stream".into())
    })?;

    if plane.is_jpeg {
        return crate::common::codec::decompress_jpeg(payload)
            .map_err(|e| BioFormatsError::Format(format!("ZVI JPEG decode: {e}")));
    }

    if plane.is_zlib {
        let mut decoder = flate2::read::ZlibDecoder::new(payload);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .map_err(|e| BioFormatsError::Format(format!("ZVI zlib decode: {e}")))?;
        return Ok(out);
    }

    // Raw uncompressed.
    Ok(payload.to_vec())
}

impl FormatReader for ZeissZviReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("zvi"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // Java ZeissZVIReader.isThisType(RandomAccessInputStream) reads a
        // big-endian int and compares only the first four OLE2 magic bytes.
        matches!(header.get(..4), Some([0xd0, 0xcf, 0x11, 0xe0]))
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let parse_overlays = self.metadata_options.level == MetadataLevel::All;
        let (meta, planes, bpp, is_rgb, tile_count, ome_info, comp) =
            parse_zvi(path, parse_overlays)?;
        self.meta = Some(meta);
        self.planes = planes;
        self.comp = Some(comp);
        self.path = Some(path.to_path_buf());
        self.bytes_per_pixel = bpp;
        self.is_rgb = is_rgb;
        self.tile_count = tile_count.max(1);
        self.current_series = 0;
        self.ome_info = ome_info;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.comp = None;
        self.meta = None;
        self.planes.clear();
        self.tile_count = 1;
        self.current_series = 0;
        self.ome_info = ZviOmeInfo::default();
        Ok(())
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.metadata_options = options;
    }

    fn series_count(&self) -> usize {
        if self.meta.is_some() {
            self.tile_count.max(1)
        } else {
            0
        }
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.series_count() {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        self.current_series = s;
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

    fn resolution_count(&self) -> usize {
        1
    }

    fn set_resolution(&mut self, level: usize) -> Result<()> {
        if level != 0 {
            Err(BioFormatsError::Format(format!(
                "ZVI: resolution {level} out of range"
            )))
        } else {
            Ok(())
        }
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self
            .meta
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?
            .clone();
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        // Planes are stored contiguously per tile (series), so the active
        // series offsets into the global plane list. This mirrors how
        // ZeissZVIReader resolves the plane by matching coordinates[i][3]
        // (the tile index) against getSeries().
        let image_count = meta.image_count;
        let global_index = (self.current_series as u32)
            .checked_mul(image_count)
            .and_then(|base| base.checked_add(plane_index))
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;

        let plane = self
            .planes
            .get(global_index as usize)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        let stream_path = plane.stream_path.clone();
        let plane = ZviPlane {
            stream_path: stream_path.clone(),
            image_num: plane.image_num,
            z: plane.z,
            c: plane.c,
            t: plane.t,
            tile: plane.tile,
            data_offset: plane.data_offset,
            is_zlib: plane.is_zlib,
            is_jpeg: plane.is_jpeg,
        };

        let comp = self.comp.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let mut stream = comp
            .open_stream(&stream_path)
            .map_err(|e| BioFormatsError::Format(format!("ZVI stream {stream_path}: {e}")))?;
        let mut data = Vec::new();
        stream.read_to_end(&mut data).map_err(BioFormatsError::Io)?;

        let mut pixels = decode_plane_data(&data, &plane)?;

        // Normalise to exactly one plane's worth of bytes. Java reads
        // sizeX * sizeY * pixel bytes into a pre-zeroed buffer via readPlane, so
        // a stream that ends a few bytes early leaves the tail zero rather than
        // failing; mirror that by zero-padding a short decode.
        let plane_bytes = meta.size_x as usize * meta.size_y as usize * self.bytes_per_pixel;
        if pixels.len() > plane_bytes {
            pixels.truncate(plane_bytes);
        } else if pixels.len() < plane_bytes {
            pixels.resize(plane_bytes, 0);
        }

        // BGR storage: reverse channel bytes in groups for RGB images (but not
        // for JPEG, which the codec already returns in RGB order). Matches
        // ZeissZVIReader.openBytes: swap the first sample with the third per
        // pixel, where each sample is `bytes` wide and the pixel stride is bpp.
        if self.is_rgb && !plane.is_jpeg && self.bytes_per_pixel >= 3 {
            let bpp = self.bytes_per_pixel;
            let bytes = bpp / 3;
            let mut i = 0;
            while i + bpp <= pixels.len() {
                for k in 0..bytes {
                    pixels.swap(i + k, i + 2 * bytes + k);
                }
                i += bpp;
            }
        }

        Ok(pixels)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self
            .meta
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?
            .clone();
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let bps = meta.pixel_type.bytes_per_sample();
        let samples_per_pixel = self
            .bytes_per_pixel
            .checked_div(bps)
            .filter(|samples| {
                *samples > 0 && samples.checked_mul(bps) == Some(self.bytes_per_pixel)
            })
            .ok_or_else(|| BioFormatsError::Format("ZVI pixel size is inconsistent".into()))?;
        let x2 = x
            .checked_add(w)
            .ok_or_else(|| BioFormatsError::Format("ZVI region width overflows".into()))?;
        let y2 = y
            .checked_add(h)
            .ok_or_else(|| BioFormatsError::Format("ZVI region height overflows".into()))?;
        if w == 0 || h == 0 || x2 > meta.size_x || y2 > meta.size_y {
            return Err(BioFormatsError::Format(
                "ZVI region is outside image bounds".into(),
            ));
        }

        let image_count = meta.image_count;
        let global_index = (self.current_series as u32)
            .checked_mul(image_count)
            .and_then(|base| base.checked_add(plane_index))
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        let plane = self
            .planes
            .get(global_index as usize)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;

        if !plane.is_jpeg && !plane.is_zlib {
            let comp = self.comp.as_mut().ok_or(BioFormatsError::NotInitialized)?;
            let mut stream = comp.open_stream(&plane.stream_path).map_err(|e| {
                BioFormatsError::Format(format!("ZVI stream {}: {e}", plane.stream_path))
            })?;

            let src_row_bytes = meta.size_x as usize * self.bytes_per_pixel;
            let dst_row_bytes = w as usize * self.bytes_per_pixel;
            let plane_bytes = src_row_bytes
                .checked_mul(meta.size_y as usize)
                .ok_or_else(|| BioFormatsError::Format("ZVI plane byte count overflows".into()))?;
            let mut out = vec![0u8; dst_row_bytes * h as usize];

            for row in 0..h as usize {
                let src = plane
                    .data_offset
                    .checked_add((y as usize + row) * src_row_bytes)
                    .and_then(|off| off.checked_add(x as usize * self.bytes_per_pixel))
                    .ok_or_else(|| BioFormatsError::Format("ZVI region offset overflows".into()))?;
                if src < plane.data_offset + plane_bytes {
                    let remaining = plane.data_offset + plane_bytes - src;
                    let to_read = dst_row_bytes.min(remaining);
                    stream
                        .seek(SeekFrom::Start(src as u64))
                        .map_err(BioFormatsError::Io)?;
                    let dst = row * dst_row_bytes;
                    read_zero_padded(&mut stream, &mut out[dst..dst + to_read])
                        .map_err(BioFormatsError::Io)?;
                }
            }

            if self.is_rgb && self.bytes_per_pixel >= 3 {
                let bpp = self.bytes_per_pixel;
                let bytes = bpp / 3;
                let mut i = 0;
                while i + bpp <= out.len() {
                    for k in 0..bytes {
                        out.swap(i + k, i + 2 * bytes + k);
                    }
                    i += bpp;
                }
            }
            return Ok(out);
        }

        let full = self.open_bytes(plane_index)?;
        crop_full_plane("ZVI", &full, &meta, samples_per_pixel, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let tw = meta.size_x.min(256);
        let th = meta.size_y.min(256);
        let tx = (meta.size_x - tw) / 2;
        let ty = (meta.size_y - th) / 2;
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::OmeMetadata;
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let info = &self.ome_info;
        let img = ome.images.get_mut(0)?;

        // Image name: BaseZeissReader only sets an explicit name ("Tile #N") for
        // multi-series files; for a single series Java falls back to the file's
        // base name (with extension), e.g. "fig3d_wt_sting_cd31.zvi".
        if self.tile_count > 1 {
            img.name = Some(format!("Tile #{}", self.current_series + 1));
        } else if let Some(path) = &self.path {
            img.name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
        }

        img.description = info.image_description.clone();
        // fillMetadataPass7: timestamps.get(0) if any, else acquisitionDate.
        img.acquisition_date = if !info.timestamps.is_empty() {
            info.timestamps.get(&0).cloned()
        } else {
            info.acquisition_date.clone()
        };
        img.physical_size_x = info.physical_size_x;
        img.physical_size_y = info.physical_size_y;
        img.physical_size_z = info.physical_size_z;

        // Per-channel name / emission / excitation. The raw channel-index values
        // ("Image Channel Index" tags) need not be 0..N-1 (this file uses 0,2,3),
        // so — like BaseZeissReader — OME channel i takes the i-th value when the
        // recorded channel-name keys are sorted ascending (channelKeys[i]).
        let mut channel_keys: Vec<u32> = info.channel_names.keys().copied().collect();
        channel_keys.extend(info.channel_colors.keys().copied());
        channel_keys.extend(info.emission.keys().copied());
        channel_keys.extend(info.excitation.keys().copied());
        channel_keys.extend(info.detector_gain.keys().copied());
        channel_keys.extend(info.detector_offset.keys().copied());
        channel_keys.sort_unstable();
        channel_keys.dedup();
        for (ci, ch) in img.channels.iter_mut().enumerate() {
            let Some(&key) = channel_keys.get(ci) else {
                break;
            };
            if let Some(name) = info.channel_names.get(&key) {
                ch.name = Some(name.clone());
            }
            ch.emission_wavelength = info.emission.get(&key).copied();
            ch.excitation_wavelength = info.excitation.get(&key).copied();
            if let Some(&color) = info.channel_colors.get(&key) {
                let red = (color & 0xff) as u8;
                let green = ((color >> 8) & 0xff) as u8;
                let blue = ((color >> 16) & 0xff) as u8;
                ch.color = Some(u32::from_be_bytes([red, green, blue, 0xff]) as i32);
            }
            ch.detector_ref = Some(create_lsid("Detector", &[0, ci]));
            ch.detector_settings_gain = info.detector_gain.get(&key).copied();
            ch.detector_settings_offset = info.detector_offset.get(&key).copied();
        }

        img.planes.clear();
        let mut channel_name_keys: Vec<u32> = info.channel_names.keys().copied().collect();
        channel_name_keys.sort_unstable();
        let first_stamp = info
            .timestamps
            .get(&0)
            .map(|t| date_tools::get_time(t, date_tools::ISO8601_FORMAT_MS, None));
        for plane in 0..meta.image_count {
            // FormatTools.getZCTCoords(plane)
            let (size_z, size_c, size_t) =
                (meta.size_z.max(1), meta.size_c.max(1), meta.size_t.max(1));
            let mut zct = [0u32; 3];
            let mut rem = plane;
            for axis in format!("{:?}", meta.dimension_order)[2..].chars() {
                let (slot, size) = match axis {
                    'Z' => (0, size_z),
                    'C' => (1, size_c),
                    _ => (2, size_t),
                };
                zct[slot] = rem % size;
                rem /= size;
            }
            let mut exp_index = zct[1] as i32;
            if let Some(&first) = channel_name_keys.first() {
                exp_index += first as i32;
            }
            let mut exposure = info.exposure_time.get(&exp_index).copied();
            if exposure.is_none() && info.exposure_time.len() == 1 {
                exposure = info.exposure_time.values().next().copied();
            }
            let pos_index = self.current_series * meta.image_count as usize + plane as usize;
            let mut delta_t = None;
            if pos_index < info.timestamps.len() {
                if let (Some(first), Some(stamp)) = (
                    first_stamp,
                    info.timestamps
                        .get(&pos_index)
                        .map(|t| date_tools::get_time(t, date_tools::ISO8601_FORMAT_MS, None)),
                ) {
                    delta_t = Some((stamp - first) as f64 / 1000.0);
                }
            }
            let position_x = info.stage_x.get(&pos_index).copied();
            let position_y = info.stage_y.get(&pos_index).copied();
            img.planes.push(OmePlane {
                the_z: zct[0],
                the_c: zct[1],
                the_t: zct[2],
                delta_t,
                exposure_time: Some(exposure.unwrap_or(0.0)),
                // BaseZeissReader.java:999/1004: new Length(number, UNITS.REFERENCEFRAME)
                position_x_unit: position_x.map(|_| "reference frame".to_string()),
                position_y_unit: position_y.map(|_| "reference frame".to_string()),
                position_z_unit: None,
                position_x,
                position_y,
                position_z: None,
            });
        }

        let has_objective = info.objective_magnification.is_some()
            || info.objective_lens_na.is_some()
            || info.objective_immersion.is_some()
            || info.objective_working_distance.is_some()
            || info.objective_id.is_some()
            || info.objective_correction.is_some();
        // BaseZeissReader creates one detector per logical ZVI channel. Gain and
        // offset tags only enrich those detector records when present.
        let has_detector = !img.channels.is_empty();
        if has_objective || has_detector {
            if ome.instruments.is_empty() {
                ome.instruments.push(OmeInstrument {
                    id: Some(create_lsid("Instrument", &[0])),
                    ..Default::default()
                });
            }
            img.instrument_ref = Some(0);
            if has_objective {
                if ome.instruments[0].objectives.is_empty() {
                    ome.instruments[0].objectives.push(Default::default());
                }
                let objective = &mut ome.instruments[0].objectives[0];
                objective.id = info
                    .objective_id
                    .clone()
                    .or_else(|| Some(create_lsid("Objective", &[0, 0])));
                objective.nominal_magnification = info.objective_magnification;
                objective.lens_na = info.objective_lens_na;
                objective.immersion = info.objective_immersion.clone();
                objective.correction = info
                    .objective_correction
                    .clone()
                    .or_else(|| Some("Other".to_string()));
                objective.working_distance = info.objective_working_distance;
                img.objective_ref = Some(0);
            }
            if has_detector {
                let detector_count = img.channels.len();
                let detectors = &mut ome.instruments[0].detectors;
                while detectors.len() < detector_count {
                    let di = detectors.len();
                    let key = channel_keys.get(di).copied().unwrap_or(di as u32);
                    detectors.push(OmeDetector {
                        id: Some(create_lsid("Detector", &[0, di])),
                        detector_type: Some("Other".to_string()),
                        gain: info.detector_gain.get(&key).copied(),
                        offset: info.detector_offset.get(&key).copied(),
                        ..Default::default()
                    });
                }
                for (ci, channel) in img.channels.iter_mut().enumerate() {
                    if channel.detector_ref.is_none() {
                        channel.detector_ref = Some(create_lsid("Detector", &[0, ci]));
                    }
                }
            }
        }

        if info.experimenter_first_name.is_some()
            || info.experimenter_last_name.is_some()
            || info.experimenter_institution.is_some()
        {
            ome.experimenters.push(OmeExperimenter {
                id: Some(create_lsid("Experimenter", &[0])),
                first_name: info.experimenter_first_name.clone(),
                last_name: info.experimenter_last_name.clone(),
                institution: info.experimenter_institution.clone(),
                ..Default::default()
            });
        }

        ome.rois.extend(info.rois.clone());

        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_zvi_{nanos}_{name}.zvi"))
    }

    #[test]
    fn zvi_byte_detection_matches_java_ole2_prefix() {
        let reader = ZeissZviReader::new();
        assert!(reader.is_this_type_by_bytes(&[0xd0, 0xcf, 0x11, 0xe0]));
        assert!(reader.is_this_type_by_bytes(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1,]));
        assert!(!reader.is_this_type_by_bytes(&[0xd0, 0xcf, 0x11]));
        assert!(!reader.is_this_type_by_bytes(&[0xe0, 0x11, 0xcf, 0xd0]));
    }

    /// Build one ZVI item ("/Image/Item(N)/CONTENTS") stream carrying the given
    /// z/c/t/tile indices and a single uncompressed 1x1 UINT8 pixel value. The
    /// byte layout matches `parse_zvi_item` (and the Java reference).
    fn build_item_with_bpp(
        z: i32,
        c: i32,
        t: i32,
        tile: i32,
        pixel: u8,
        pad: i32,
        bpp: i32,
    ) -> Vec<u8> {
        let mut item: Vec<u8> = Vec::new();
        // 11 leading VT_EMPTY tags (type 0, 2 bytes each).
        item.extend_from_slice(&[0u8; 22]);
        // skip(2)
        item.extend_from_slice(&[0u8; 2]);
        // len = readInt() - 20; pad skip(len-8) past the 1024-byte cutoff.
        let len_raw: i32 = pad + 28;
        item.extend_from_slice(&len_raw.to_le_bytes());
        // skip(8)
        item.extend_from_slice(&[0u8; 8]);
        item.extend_from_slice(&z.to_le_bytes());
        item.extend_from_slice(&c.to_le_bytes());
        item.extend_from_slice(&t.to_le_bytes());
        item.extend_from_slice(&[0u8; 4]); // skip(4)
        item.extend_from_slice(&tile.to_le_bytes());
        item.extend_from_slice(&vec![0u8; pad as usize]); // skip(len - 8)
                                                          // 5 more VT_EMPTY tags.
        item.extend_from_slice(&[0u8; 10]);
        // skip(4)
        item.extend_from_slice(&[0u8; 4]);
        item.extend_from_slice(&1i32.to_le_bytes()); // sizeX
        item.extend_from_slice(&1i32.to_le_bytes()); // sizeY
        item.extend_from_slice(&[0u8; 4]); // skip(4)
        item.extend_from_slice(&bpp.to_le_bytes()); // bpp field
        item.extend_from_slice(&[0u8; 4]); // skip(4) before valid
        item.extend_from_slice(&2i32.to_le_bytes()); // valid=2 -> uncompressed
        item.extend_from_slice(&[pixel, 0, 0, 0]); // check / first-pixel region
        item
    }

    fn build_item_with_pad(z: i32, c: i32, t: i32, tile: i32, pixel: u8, pad: i32) -> Vec<u8> {
        build_item_with_bpp(z, c, t, tile, pixel, pad, 1)
    }

    fn build_item(z: i32, c: i32, t: i32, tile: i32, pixel: u8) -> Vec<u8> {
        build_item_with_pad(z, c, t, tile, pixel, 1100)
    }

    fn tag_i32(tag_id: u32, value: i32) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(&3u16.to_le_bytes());
        tag.extend_from_slice(&value.to_le_bytes());
        tag.extend_from_slice(&[0u8; 2]);
        tag.extend_from_slice(&tag_id.to_le_bytes());
        tag.extend_from_slice(&[0u8; 6]);
        tag
    }

    fn tag_f64(tag_id: u32, value: f64) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(&5u16.to_le_bytes());
        tag.extend_from_slice(&value.to_le_bytes());
        tag.extend_from_slice(&[0u8; 2]);
        tag.extend_from_slice(&tag_id.to_le_bytes());
        tag.extend_from_slice(&[0u8; 6]);
        tag
    }

    fn tag_string(tag_id: u32, value: &str) -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(&8u16.to_le_bytes());
        tag.extend_from_slice(&(value.len() as u32).to_le_bytes());
        tag.extend_from_slice(value.as_bytes());
        tag.extend_from_slice(&[0u8; 2]);
        tag.extend_from_slice(&tag_id.to_le_bytes());
        tag.extend_from_slice(&[0u8; 6]);
        tag
    }

    fn build_tag_stream(tags: Vec<Vec<u8>>) -> Vec<u8> {
        let mut stream = vec![0u8; 8];
        stream.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for tag in tags {
            stream.extend_from_slice(&tag);
        }
        stream
    }

    struct OneByteReads {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for OneByteReads {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.pos];
            self.pos += 1;
            Ok(1)
        }
    }

    fn roi_string(value: &str) -> Vec<u8> {
        let utf16: Vec<u16> = value.encode_utf16().collect();
        let mut out = Vec::new();
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&((utf16.len() * 2 + 2) as i32).to_le_bytes());
        for ch in utf16 {
            out.extend_from_slice(&ch.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn build_roi_stream(shape_type: i32, name: &str, points: &[(f64, f64)]) -> Vec<u8> {
        let mut stream = Vec::new();
        stream.extend_from_slice(&3u16.to_le_bytes());
        stream.extend_from_slice(&0x04100010i32.to_le_bytes());
        stream.extend_from_slice(&0u16.to_le_bytes());
        stream.extend_from_slice(&[0u8; 8]);
        stream.extend_from_slice(&1u16.to_le_bytes());
        stream.extend_from_slice(&ZVI_ROI_SIGNATURE.to_le_bytes());
        stream.extend_from_slice(&[0u8; 18]);
        stream.extend_from_slice(&0i32.to_le_bytes());
        stream.extend_from_slice(&[0u8; 6]);
        stream.extend_from_slice(&32i32.to_le_bytes());
        stream.extend_from_slice(&shape_type.to_le_bytes());
        stream.extend_from_slice(&[0u8; 8]);
        stream.extend_from_slice(&0i32.to_le_bytes());
        stream.extend_from_slice(&0i32.to_le_bytes());
        stream.extend_from_slice(&100i32.to_le_bytes());
        stream.extend_from_slice(&100i32.to_le_bytes());
        stream.extend_from_slice(&[0u8; 8]);
        stream.extend_from_slice(&0i32.to_le_bytes());
        stream.extend_from_slice(&roi_string("Arial"));
        stream.extend_from_slice(&roi_string(name));
        stream.extend_from_slice(&[0u8; 4]);
        stream.extend_from_slice(&5i32.to_le_bytes());
        stream.extend_from_slice(&[0u8; 2]);
        stream.extend_from_slice(&(points.len() as i32).to_le_bytes());
        stream.extend_from_slice(&[0u8; 6]);
        for &(x, y) in points {
            stream.extend_from_slice(&x.to_le_bytes());
            stream.extend_from_slice(&y.to_le_bytes());
        }
        stream
    }

    #[test]
    fn zvi_zero_padded_read_loops_until_eof() {
        let mut reader = OneByteReads {
            data: vec![1, 2, 3],
            pos: 0,
        };
        let mut out = vec![0; 5];
        read_zero_padded(&mut reader, &mut out).unwrap();
        assert_eq!(out, vec![1, 2, 3, 0, 0]);
    }

    #[test]
    fn zvi_timestamp_conversion_matches_java_excel_epoch() {
        let convert = |value| {
            date_tools::convert_date(
                parse_timestamp(value),
                date_tools::UNIX,
                date_tools::ISO8601_FORMAT_MS,
            )
        };
        assert_eq!(convert("1.0"), "1900-01-01T00:00:00.000");
        assert_eq!(convert("43831.5"), "2020-01-01T12:00:00.000");
        assert_eq!(convert("03/05/2009 02:07:33 PM"), "2009-03-05T14:07:33.000");
    }

    #[test]
    fn zvi_exposes_each_tile_as_a_separate_series() {
        // Two tiles, each a single (z=c=t=0) 1x1 plane. ZeissZVIReader records
        // the tile index per plane and treats each tile as its own series
        // (totalTiles = offsets.length / getImageCount()).
        let path = temp_path("two_tiles");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)").unwrap();
            comp.create_storage_all("/Image/Item(2)").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 0, 0, 0, 11))
                .unwrap();
            comp.create_stream("/Image/Item(2)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 0, 0, 1, 22))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 2);
        let meta = reader.metadata();
        assert_eq!(meta.image_count, 1);
        assert_eq!((meta.size_x, meta.size_y), (1, 1));

        // Series 0 -> tile 0.
        assert_eq!(reader.series(), 0);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![11]);

        // Series 1 -> tile 1.
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![22]);
        assert!(reader.open_bytes_region(0, 1, 0, 1, 1).is_err());

        assert!(reader.set_series(2).is_err());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_single_tile_is_one_series() {
        let path = temp_path("one_tile");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 0, 0, 0, 99))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![99]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_validates_only_first_item_bpp_like_java() {
        let path = temp_path("later_item_bogus_bpp");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)").unwrap();
            comp.create_storage_all("/Image/Item(2)").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item_with_bpp(0, 0, 0, 0, 11, 1100, 1))
                .unwrap();
            comp.create_stream("/Image/Item(2)/CONTENTS")
                .unwrap()
                .write_all(&build_item_with_bpp(0, 0, 0, 1, 22, 1100, 2_687_024))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![11]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![22]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_roi_string_keeps_empty_and_cuts_at_nul() {
        // Deliberate differences from Java parseROIString: strlen < 2 gives
        // "" (Java null would abort the remaining shapes) and text stops at
        // the first embedded NUL.
        let stream = |strlen: i32, text: &[u8]| {
            let mut b = vec![8, 0];
            b.extend(strlen.to_le_bytes());
            b.extend_from_slice(text);
            b.extend([0u8; 12]);
            let mut s = RandomAccessInputStream::from_bytes(b);
            s.set_encoding("UTF-16LE");
            s.order(true);
            s
        };
        let mut s = stream(0, b"");
        assert_eq!(parse_zvi_roi_string(&mut s).unwrap().as_deref(), Some(""));
        let mut s = stream(8, b"A\0\0\0B\0\0\0");
        assert_eq!(parse_zvi_roi_string(&mut s).unwrap().as_deref(), Some("A"));
    }

    #[test]
    fn zvi_zero_pads_a_short_raw_plane() {
        // ZeissZVIReader.openBytes reads into a pre-zeroed buffer, so a stream
        // that ends a few bytes short of a full plane leaves the tail zero.
        // Here the check/pixel bytes are truncated away; Java's offset would
        // point back into `valid` (a deliberate difference keeps zero).
        let path = temp_path("short_plane");
        let mut item = build_item(0, 0, 0, 0, 99);
        item.truncate(item.len() - 4);
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&item)
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0]);
        assert_eq!(reader.open_bytes_region(0, 0, 0, 1, 1).unwrap(), vec![0]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_large_item_header_still_initializes_metadata() {
        let path = temp_path("large_header");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item_with_pad(0, 0, 0, 0, 77, 70_000))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y, meta.image_count), (1, 1, 1));
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![77]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_real_fixture_planes_match_java() {
        // Bio-Formats 9.0.0 on fig3d_wt_sting_cd31.zvi (XYCZT, C=3; raw channel
        // indices 0, 2, 3): TheC 0..2, DeltaT from Camera Acquisition Time,
        // stage positions, and the first timestamp as acquisition date.
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/zvi/fig3d_wt_sting_cd31.zvi");
        if !path.exists() {
            eprintln!("SKIP {} (not downloaded)", path.display());
            return;
        }
        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(
            img.acquisition_date.as_deref(),
            Some("2022-05-02T13:33:03.668")
        );
        let planes = &img.planes;
        assert_eq!(planes.len(), 3);
        assert_eq!(
            planes.iter().map(|p| p.the_c).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(planes[0].delta_t, Some(0.0));
        assert_eq!(planes[1].delta_t, Some(1.014));
        assert_eq!(planes[2].delta_t, None);
        assert_eq!(planes[0].exposure_time, Some(0.116));
        assert_eq!(planes[1].exposure_time, Some(0.0));
        assert_eq!(planes[2].exposure_time, Some(0.489));
        for p in planes {
            assert!((p.position_x.unwrap() - 5704.94).abs() < 1e-9);
            assert!((p.position_y.unwrap() + 2095.264).abs() < 1e-9);
        }
    }

    #[test]
    fn zvi_ome_metadata_projects_java_parse_main_tags_subset() {
        let path = temp_path("ome_tag_projection");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)/Tags").unwrap();
            comp.create_storage_all("/Image/Item(2)/Tags").unwrap();
            comp.create_storage_all("/Image/Tags").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 4, 0, 0, 55))
                .unwrap();
            comp.create_stream("/Image/Item(2)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 5, 0, 0, 56))
                .unwrap();
            comp.create_stream("/Image/Item(1)/Tags/Contents")
                .unwrap()
                .write_all(&build_tag_stream(vec![
                    tag_i32(2820, 4),             // Image Channel Index
                    tag_string(1284, "DAPI"),     // Channel Name
                    tag_f64(16_777_488, 405.0),   // Excitation Wavelength
                    tag_f64(16_777_489, 450.0),   // Emission Wavelength
                    tag_i32(1282, 0x00_22_44_66), // MultiChannel Color
                    tag_f64(1025, 43831.5),       // Camera Acquisition Time
                    tag_f64(2564, 12.5),          // Exposure Time [ms]
                    tag_f64(2073, 123.0),         // Stage Position X
                    tag_f64(2074, 456.0),         // Stage Position Y
                    tag_f64(65_633, 1.25),        // Orca Analog Gain
                    tag_f64(65_634, -3.5),        // Orca Analog Offset
                ]))
                .unwrap();
            comp.create_stream("/Image/Item(2)/Tags/Contents")
                .unwrap()
                .write_all(&build_tag_stream(vec![
                    tag_i32(2820, 5),         // Image Channel Index
                    tag_string(1284, "FITC"), // Channel Name
                ]))
                .unwrap();
            comp.create_stream("/Image/Tags/Contents")
                .unwrap()
                .write_all(&build_tag_stream(vec![
                    tag_f64(769, 0.11),                              // Scale Factor for X
                    tag_f64(772, 0.22),                              // Scale Factor for Y
                    tag_f64(775, 0.33),                              // Scale Factor for Z
                    tag_string(1540, "note"),                        // Comments
                    tag_f64(1793, 43831.5),                          // Acquisition Date
                    tag_string(1795, "Analytical Engines"),          // User Company
                    tag_string(1801, "Ada Lovelace"),                // User Name
                    tag_string(2049, "Plan-Apochromat 63x/1.4 Oil"), // Objective Name
                    tag_f64(1412, 63.0),                             // Objective Magnification
                    tag_f64(1413, 1.4),                              // Objective N.A.
                    tag_f64(1415, 210.0),                            // Objective Working Distance
                    tag_i32(1416, 2),      // Objective Immersion Type -> Oil
                    tag_string(2261, "7"), // Objective ID
                ]))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.description.as_deref(), Some("note"));
        assert_eq!(
            img.acquisition_date.as_deref(),
            Some("2020-01-01T12:00:00.000")
        );
        assert_eq!(img.physical_size_x, Some(0.11));
        assert_eq!(img.physical_size_y, Some(0.22));
        assert_eq!(img.physical_size_z, Some(0.33));
        assert_eq!(img.channels[0].name.as_deref(), Some("DAPI"));
        assert_eq!(img.channels[0].excitation_wavelength, Some(405.0));
        assert_eq!(img.channels[0].emission_wavelength, Some(450.0));
        assert_eq!(img.channels[0].detector_settings_gain, Some(1.25));
        assert_eq!(img.channels[0].detector_settings_offset, Some(-3.5));
        assert_eq!(img.channels[1].name.as_deref(), Some("FITC"));
        assert_eq!(
            img.channels[1].detector_ref.as_deref(),
            Some("Detector:0:1")
        );
        assert_eq!(img.channels[1].detector_settings_gain, None);
        assert_eq!(img.channels[1].detector_settings_offset, None);
        // fillMetadataPass7 writes every plane: TheC from getZCTCoords, the
        // exposure of cIndex zct[1] + channelKeys[0] (or the only one), DeltaT
        // from timestamps[posIndex], and stage X/Y keyed by Item number but
        // looked up by posIndex (so Item(1)'s position lands on plane 1).
        assert_eq!(img.planes.len(), 2);
        assert_eq!(img.planes[1].the_c, 1);
        assert_eq!(img.planes[0].delta_t, Some(0.0));
        assert_eq!(img.planes[1].delta_t, None);
        assert_eq!(img.planes[0].exposure_time, Some(0.0125));
        assert_eq!(img.planes[1].exposure_time, Some(0.0125));
        assert_eq!(img.planes[0].position_x, None);
        assert_eq!(img.planes[1].position_x, Some(123.0));
        assert_eq!(img.planes[1].position_y, Some(456.0));
        assert_eq!(
            img.planes[1].position_y_unit.as_deref(),
            Some("reference frame")
        );
        assert_eq!(img.planes[1].position_z_unit, None);

        assert_eq!(ome.instruments.len(), 1);
        assert_eq!(ome.instruments[0].detectors.len(), 2);
        assert_eq!(ome.instruments[0].detectors[0].gain, Some(1.25));
        assert_eq!(ome.instruments[0].detectors[0].offset, Some(-3.5));
        assert_eq!(ome.instruments[0].detectors[1].gain, None);
        assert_eq!(ome.instruments[0].detectors[1].offset, None);
        assert_eq!(ome.instruments[0].objectives.len(), 1);
        let objective = &ome.instruments[0].objectives[0];
        assert_eq!(objective.id.as_deref(), Some("Objective:7"));
        assert_eq!(objective.nominal_magnification, Some(63.0));
        assert_eq!(objective.lens_na, Some(1.4));
        assert_eq!(objective.correction.as_deref(), Some("Plan-Apochromat"));
        assert_eq!(objective.immersion.as_deref(), Some("Oil"));
        assert_eq!(objective.working_distance, Some(210.0));
        assert_eq!(ome.experimenters.len(), 1);
        assert_eq!(ome.experimenters[0].id.as_deref(), Some("Experimenter:0"));
        assert_eq!(ome.experimenters[0].first_name.as_deref(), Some("Ada"));
        assert_eq!(ome.experimenters[0].last_name.as_deref(), Some("Lovelace"));
        assert_eq!(
            ome.experimenters[0].institution.as_deref(),
            Some("Analytical Engines")
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_shapes_stream_projects_representable_ome_rois() {
        let path = temp_path("shapes_roi");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)/Shapes").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 0, 0, 0, 33))
                .unwrap();
            comp.create_stream("/Image/Item(1)/Shapes/Contents")
                .unwrap()
                .write_all(&build_roi_stream(
                    12,
                    "polyline roi",
                    &[(1.0, 2.0), (3.0, 4.0), (5.0, 6.0)],
                ))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();

        assert_eq!(ome.rois.len(), 1);
        assert_eq!(ome.rois[0].id.as_deref(), Some("ROI:0"));
        assert_eq!(ome.rois[0].name.as_deref(), Some("polyline roi"));
        assert_eq!(ome.rois[0].shapes.len(), 1);
        match &ome.rois[0].shapes[0] {
            OmeShape::Polyline { points, .. } => {
                assert_eq!(points, &vec![(1.0, 2.0), (3.0, 4.0), (5.0, 6.0)]);
            }
            other => panic!("expected polyline ROI, got {other:?}"),
        }

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zvi_shapes_stream_respects_no_overlays_metadata_level() {
        let path = temp_path("shapes_no_overlays");
        {
            let mut comp = cfb::create(&path).unwrap();
            comp.create_storage_all("/Image/Item(1)/Shapes").unwrap();
            comp.create_stream("/Image/Item(1)/CONTENTS")
                .unwrap()
                .write_all(&build_item(0, 0, 0, 0, 44))
                .unwrap();
            comp.create_stream("/Image/Item(1)/Shapes/Contents")
                .unwrap()
                .write_all(&build_roi_stream(0, "point roi", &[(7.0, 8.0)]))
                .unwrap();
        }

        let mut reader = ZeissZviReader::new();
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::NoOverlays,
            original_metadata: true,
        });
        reader.set_id(&path).unwrap();
        assert!(reader.ome_metadata().unwrap().rois.is_empty());

        let _ = std::fs::remove_file(path);
    }
}
