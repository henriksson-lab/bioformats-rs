//! Zeiss CZI (ZISRAWFILE) format reader.
//!
//! Segments use a 32-byte header:
//!   bytes  0-15: segment type (ASCII, zero-padded) e.g. "ZISRAWFILE"
//!   bytes 16-23: allocated size (int64 LE)
//!   bytes 24-31: used size (int64 LE)
//!
//! Supported compressions: Uncompressed, JPEG (new-style), JPEG-XR, LZW, Zstd.

use crate::common::io::InputFile;
use std::collections::HashMap;
#[cfg(test)]
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::compressed::{
    mode_allowed, CompressedBytes, CompressedExtractionConstraint, CompressedExtractionSupport,
    CompressedLevelInfo, CompressedTile, CompressedTileMode, JpegColorSpace, LossyCodec,
};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue, ModuloAnnotation};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

// ---- pixel types (from DirectoryEntry) -------------------------------------

fn czi_pixel_type(code: i32) -> std::io::Result<(PixelType, u32)> {
    // Returns (pixel_type, samples_per_pixel)
    match code {
        0 => Ok((PixelType::Uint8, 1)),    // Gray8
        1 => Ok((PixelType::Uint16, 1)),   // Gray16
        2 => Ok((PixelType::Float32, 1)),  // GrayFloat
        3 => Ok((PixelType::Uint8, 3)),    // Bgr24
        4 => Ok((PixelType::Uint16, 3)),   // Bgr48
        8 => Ok((PixelType::Float32, 3)),  // BgrFloat
        9 => Ok((PixelType::Uint8, 4)),    // Bgra32
        10 => Ok((PixelType::Float32, 2)), // Complex (re+im)
        11 => Ok((PixelType::Float32, 2)), // ComplexFloat
        12 => Ok((PixelType::Uint32, 1)),  // Gray32
        13 => Ok((PixelType::Float64, 1)), // GrayDouble
        other => Err(czi_invalid_data(format!(
            "CZI unsupported pixel type code {other}"
        ))),
    }
}

// ---- segment header --------------------------------------------------------

const SEG_HEADER: usize = 32;

fn read_seg_type(data: &[u8]) -> String {
    let end = data[..16].iter().position(|&b| b == 0).unwrap_or(16);
    String::from_utf8_lossy(&data[..end]).into_owned()
}

fn read_i32(data: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_i64(data: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]))
}
fn read_u64(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]))
}

fn read_seg_sizes(data: &[u8]) -> (u64, u64) {
    let allocated = read_u64(data, 16);
    let mut used = read_u64(data, 24);
    if used == 0 {
        used = allocated;
    }
    (allocated, used)
}

fn valid_segment_position(pos: u64, file_len: u64) -> bool {
    pos > 0 && pos.saturating_add(SEG_HEADER as u64) <= file_len
}

/// Resolve a FileHeader segment pointer (directory or metadata) by trying each
/// candidate byte offset within the 80-byte file-header body and returning the
/// first one whose target position carries a segment header of `expected_type`.
///
/// CZI FileHeader stores 16-byte GUIDs, so directoryPosition/metadataPosition
/// live at offsets 52/60. Synthetic fixtures in this crate instead use 36/44.
/// Returns 0 when no candidate resolves to the expected segment.
fn resolve_segment_pointer<R: Read + Seek>(
    f: &mut R,
    fh: &[u8],
    candidate_offsets: &[usize],
    file_len: u64,
    expected_type: &str,
) -> std::io::Result<u64> {
    for &off in candidate_offsets {
        if off + 8 > fh.len() {
            continue;
        }
        let pos = read_u64(fh, off);
        if !valid_segment_position(pos, file_len) {
            continue;
        }
        f.seek(SeekFrom::Start(pos))?;
        let mut seg_hdr = vec![0u8; SEG_HEADER];
        if f.read_exact(&mut seg_hdr).is_err() {
            continue;
        }
        // Match leniently: a fixture may store a truncated segment-type string
        // (e.g. "ZISRAWDIRECT"), so accept any non-empty common prefix of the
        // expected type rather than requiring the full string.
        let seg_type = read_seg_type(&seg_hdr);
        if !seg_type.is_empty()
            && (seg_type.starts_with(expected_type) || expected_type.starts_with(&seg_type))
        {
            return Ok(pos);
        }
    }
    Ok(0)
}

// ---- DirectoryEntry (256 bytes) -------------------------------------------

#[derive(Debug, Clone)]
struct DirEntry {
    pixel_type: i32,
    file_position: i64,
    compression: i32,
    stage_x: Option<f64>,
    stage_y: Option<f64>,
    stage_z: Option<f64>,
    timestamp: Option<f64>,
    acquisition_time: Option<String>,
    exposure_time: Option<f64>,
    source_path: Option<PathBuf>,
    source_bytes: Option<std::sync::Arc<Vec<u8>>>,
    attachment_index: Option<usize>,
    data_offset: Option<u64>,
    data_size: u64,
    compressed_signature: std::sync::OnceLock<bool>,
    // Dimensions from DimensionEntry array
    dims: HashMap<String, (i32, i32)>, // dim_name -> (start, size)
    // storedSize per dimension (physical/decoded extent of the tile, which may
    // differ from `size` for downsampled or compressed subblocks).
    stored: HashMap<String, i32>, // dim_name -> storedSize
}

impl DirEntry {
    fn dim_start(&self, name: &str) -> i32 {
        self.dims.get(name).map(|&(start, _)| start).unwrap_or(0)
    }

    fn dim_size(&self, name: &str) -> i32 {
        self.dims.get(name).map(|&(_, size)| size).unwrap_or(1)
    }

    fn has_dim(&self, name: &str) -> bool {
        self.dims.contains_key(name)
    }

    /// Stored (physical) size of a dimension, falling back to the logical size.
    fn dim_stored_size(&self, name: &str) -> i32 {
        match self.stored.get(name) {
            Some(&s) if s > 0 => s,
            _ => self.dim_size(name),
        }
    }

    fn matches_plane(&self, z: u32, c: u32, t: u32) -> bool {
        self.dims
            .get("Z")
            .map(|&(s, _)| s as u32 == z)
            .unwrap_or(z == 0)
            && self
                .dims
                .get("C")
                .map(|&(s, _)| s as u32 == c)
                .unwrap_or(c == 0)
            && self
                .dims
                .get("T")
                .map(|&(s, _)| s as u32 == t)
                .unwrap_or(t == 0)
    }
}

#[derive(Debug, Clone)]
struct CziResolution {
    origin: (i32, i32),
    r: i32,
    scale_x: i32,
    scale_y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CziResolutionKey {
    r: i32,
    scale_x: i32,
    scale_y: i32,
}

impl CziResolutionKey {
    fn sort_key(self) -> (i32, i32, i32, i32) {
        let scale = self.scale_x.max(self.scale_y).max(1);
        (scale, self.r, self.scale_x.max(1), self.scale_y.max(1))
    }
}

/// One series corresponds to one combination of the CZI "extra" dimensions that
/// ZeissCZIReader.assignPlaneIndices folds into the series axis: scene ("S"),
/// acquisition ("B"), angle ("V") and — unless prestitched — mosaic ("M"). Each
/// series carries its own pyramid resolution list and per-pixel-type slot.
///
/// Port of the per-series core split: `seriesCount = positions * acquisitions *
/// angles * mosaics` (mosaics only when `maxResolution == 0` and not
/// prestitched), with an extra factor of `pixelTypes.size()` for the per-pixel-
/// type core split.
#[derive(Debug, Clone)]
struct CziSeries {
    /// Selector for the "S" dimension start, or `None` to match any scene.
    scene: Option<i32>,
    /// Selector for the "B" (acquisition) dimension start, or `None` to match any.
    acquisition: Option<i32>,
    /// Selector for the "V" (angle) dimension start, or `None` to match any.
    angle: Option<i32>,
    /// Selector for the "M" (mosaic) dimension start when mosaics are exposed as
    /// separate series (not prestitched). `None` => match any / stitch all M.
    mosaic: Option<i32>,
    /// Index into the distinct-pixel-type list (per-pixel-type core split).
    /// When `pixel_types.len() > 1`, this also selects the logical channel offset.
    pixel_type_index: usize,
    /// PALM series selector: the stored (X,Y) tile size that identifies which of
    /// the two PALM planes this series exposes (ZeissCZIReader:1155-1172 splits by
    /// stored size). `None` for non-PALM series.
    palm_size: Option<(u32, u32)>,
    attachment: Option<(usize, String, ImageMetadata)>,
    resolutions: Vec<CziResolution>,
}

fn parse_dir_entry(data: &[u8]) -> DirEntry {
    // schema 0-1 (2 bytes)
    let pixel_type = read_i32(data, 2);
    let file_position = read_i64(data, 6);
    let compression = read_i32(data, 18);
    let dim_count = read_i32(data, 28) as usize;

    let mut dims: HashMap<String, (i32, i32)> = HashMap::new();
    let mut stored: HashMap<String, i32> = HashMap::new();
    let dim_array_start = 32;
    for i in 0..dim_count {
        let off = dim_array_start + i * 20;
        if off + 20 > data.len() {
            break;
        }
        // DimensionEntry layout (20 bytes):
        //   0  dimension (4 chars)
        //   4  start (int)
        //   8  size (int)
        //   12 startCoordinate (float)
        //   16 storedSize (int)
        let dim_name = std::str::from_utf8(&data[off..off + 4])
            .unwrap_or("")
            .trim_end_matches('\0')
            .trim()
            .to_string();
        let start = read_i32(data, off + 4);
        let size = read_i32(data, off + 8);
        let stored_size = read_i32(data, off + 16);
        if !dim_name.is_empty() {
            dims.insert(dim_name.clone(), (start, size));
            stored.insert(dim_name, stored_size);
        }
    }

    DirEntry {
        source_path: None,
        source_bytes: None,
        attachment_index: None,
        data_offset: None,
        data_size: 0,
        compressed_signature: std::sync::OnceLock::new(),
        stage_x: None,
        stage_y: None,
        stage_z: None,
        timestamp: None,
        acquisition_time: None,
        exposure_time: None,
        pixel_type,
        file_position,
        compression,
        dims,
        stored,
    }
}

fn czi_invalid_data(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

fn parse_directory_entries(data: &[u8], entry_count: usize) -> std::io::Result<Vec<DirEntry>> {
    let mut entries = Vec::with_capacity(entry_count);

    if entry_count == 0 {
        return Ok(entries);
    }

    // Synthetic fixtures in this crate historically wrote each directory entry
    // into the 256-byte subblock slot. Real CZI directory segments store compact
    // entries: 32 bytes plus 20 bytes per DimensionEntry.
    let fixed_stride = if entry_count
        .checked_mul(256)
        .is_some_and(|bytes| data.len() >= bytes)
    {
        Some(256)
    } else {
        None
    };

    let mut off = 0usize;
    for entry_index in 0..entry_count {
        if off + 32 > data.len() {
            return Err(czi_invalid_data(format!(
                "CZI directory entry {entry_index} is truncated before its fixed header"
            )));
        }
        let dim_count = read_i32(data, off + 28).max(0) as usize;
        let compact_len = 32usize
            .checked_add(dim_count.checked_mul(20).ok_or_else(|| {
                czi_invalid_data(format!(
                    "CZI directory entry {entry_index} dimension table size overflows"
                ))
            })?)
            .ok_or_else(|| {
                czi_invalid_data(format!(
                    "CZI directory entry {entry_index} dimension table size overflows"
                ))
            })?;
        let entry_len = fixed_stride.unwrap_or(compact_len);
        let compact_end = off.checked_add(compact_len).ok_or_else(|| {
            czi_invalid_data(format!(
                "CZI directory entry {entry_index} offset overflows"
            ))
        })?;
        if compact_end > data.len() {
            return Err(czi_invalid_data(format!(
                "CZI directory entry {entry_index} is truncated: need {compact_len} bytes, have {}",
                data.len() - off
            )));
        }

        let parse_len = entry_len.min(data.len() - off);
        entries.push(parse_dir_entry(&data[off..off + parse_len]));
        off = off.checked_add(entry_len).ok_or_else(|| {
            czi_invalid_data(format!(
                "CZI directory entry {entry_index} offset overflows"
            ))
        })?;
    }

    Ok(entries)
}

// ---- file parsing ----------------------------------------------------------

struct CziParsed {
    meta_xml: String,
    entries: Vec<DirEntry>,
    z_count: u32,
    c_count: u32,
    t_count: u32,
    pixel_type: PixelType,
    spp: u32,
    /// One entry per series (extra-dimension combination). Always non-empty.
    series: Vec<CziSeries>,
    /// Distinct CZI pixel-type codes seen across subblocks, in first-seen order.
    /// `len() > 1` triggers the per-pixel-type core split.
    pixel_types: Vec<i32>,
    /// Modulo annotations (rotations->Z, illuminations->C, phases->T).
    modulo_z: Option<ModuloAnnotation>,
    modulo_c: Option<ModuloAnnotation>,
    modulo_t: Option<ModuloAnnotation>,
    /// Sub-dimension fold factors used by plane-index/selection math.
    rotations: i32,
    illuminations: i32,
    phases: i32,
    /// True when "R" acts as the rotation axis (folded into Z) rather than the
    /// pyramid-resolution selector.
    rotation_axis: bool,
    /// Bio-Formats-style maxResolution; positive when reduced-resolution
    /// pyramid data is present.
    max_resolution: i32,
    /// True when PALM data was detected and split into two series by stored size.
    palm: bool,
    /// Java `mosaics` / `prestitched` after the series-count collapse, read by
    /// translateInformation's scene CenterPosition fallback.
    mosaics: i32,
    prestitched: bool,
}

/// Counts of the CZI "extra" dimensions, computed like
/// ZeissCZIReader.calculateDimensions.
#[derive(Default)]
struct DimCounts {
    positions: i32,     // S
    acquisitions: i32,  // B
    angles: i32,        // V
    mosaics: i32,       // M
    rotations: i32,     // R -> modulo Z
    illuminations: i32, // I -> modulo C
    phases: i32,        // H -> modulo T
    /// True when "R" is a genuine rotation axis (some R.size > 1), as opposed to
    /// this crate's pyramid-resolution repurposing of "R".
    rotation_axis: bool,
    min_scene: i32,
    min_acq: i32,
    min_angle: i32,
    min_mosaic: i32,
}

struct CziAttachment {
    name: String,
    data: Vec<u8>,
}

// Java readSegments, usable for both disk files and embedded CZI attachments.
fn parse_czi_file<R: Read + Seek>(
    f: &mut R,
) -> std::io::Result<(String, Vec<DirEntry>, Vec<CziAttachment>)> {
    let file_len = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;

    // --- Read file header segment ---
    let mut hdr = vec![0u8; SEG_HEADER];
    f.read_exact(&mut hdr)?;
    let seg_type = read_seg_type(&hdr);
    if !seg_type.starts_with("ZISRAWFILE") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Not a CZI file",
        ));
    }

    // FileHeader data starts after the 32-byte segment header.
    // Layout (matching ZeissCZIReader.FileHeader.fillInData): the primary file
    // GUID and file GUID are 16-byte GUIDs (not 8-byte longs), so the file-
    // position pointers live further down than a naive long-based layout implies.
    //   0  majorVersion (int)
    //   4  minorVersion (int)
    //   8  reserved1 (int)
    //   12 reserved2 (int)
    //   16 primaryFileGUID (16 bytes)
    //   32 fileGUID (16 bytes)
    //   48 filePart (int)
    //   52 directoryPosition (long)
    //   60 metadataPosition (long)
    let mut fh = vec![0u8; 80];
    f.read_exact(&mut fh)?;
    // Resolve the directory/metadata segment pointers. The spec-correct offsets
    // are 52/60. Some synthetic fixtures in this crate write the pointers at the
    // legacy 36/44 offsets (a layout that assumes 8-byte GUIDs). Pick whichever
    // candidate actually lands on the expected segment header, so both real CZI
    // files and the test fixtures parse.
    let dir_position = resolve_segment_pointer(f, &fh, &[52, 36], file_len, "ZISRAWDIRECTORY")?;
    let meta_position = resolve_segment_pointer(f, &fh, &[60, 44], file_len, "ZISRAWMETADATA")?;

    // --- Read metadata segment ---
    let mut meta_xml = String::new();
    if meta_position > 0 {
        f.seek(SeekFrom::Start(meta_position))?;
        let mut seg_hdr = vec![0u8; SEG_HEADER];
        f.read_exact(&mut seg_hdr)?;
        // Metadata segment body: xml_size (i32), attach_size (i32), reserved (248), xml data
        let mut meta_body_hdr = vec![0u8; 256];
        f.read_exact(&mut meta_body_hdr)?;
        let xml_size = read_i32(&meta_body_hdr, 0) as usize;
        if xml_size > 0 {
            let mut xml_bytes = vec![0u8; xml_size];
            f.read_exact(&mut xml_bytes)?;
            meta_xml = String::from_utf8_lossy(&xml_bytes).into_owned();
        }
    }

    // --- Read directory segment ---
    let mut entries: Vec<DirEntry> = Vec::new();
    if dir_position > 0 {
        f.seek(SeekFrom::Start(dir_position))?;
        let mut seg_hdr = vec![0u8; SEG_HEADER];
        f.read_exact(&mut seg_hdr)?;
        let (allocated_size, used_size) = read_seg_sizes(&seg_hdr);
        // Directory body: entry_count (i32), reserved (124), DirectoryEntry[]
        let mut dir_hdr = vec![0u8; 128];
        f.read_exact(&mut dir_hdr)?;
        let entry_count = read_i32(&dir_hdr, 0) as usize;
        let body_size = used_size.max(allocated_size).saturating_sub(128);
        let remaining = file_len.saturating_sub(f.stream_position()?);
        let body_size = body_size.min(remaining);
        if body_size > 0 {
            let mut entry_bytes = vec![0u8; body_size as usize];
            f.read_exact(&mut entry_bytes)?;
            entries = parse_directory_entries(&entry_bytes, entry_count)?;
        }
    }

    let mut attachments = Vec::new();
    let mut local_entries = Vec::new();
    let mut position = 0u64;
    while position.saturating_add(SEG_HEADER as u64) <= file_len {
        f.seek(SeekFrom::Start(position))?;
        let mut header = [0u8; SEG_HEADER];
        f.read_exact(&mut header)?;
        let kind = read_seg_type(&header);
        let (allocated, used) = read_seg_sizes(&header);
        if kind == "ZISRAWSUBBLOCK" {
            let mut body = [0u8; 48];
            f.read_exact(&mut body)?;
            let count = read_i32(&body, 44);
            let entry = if count > 0 && count <= 64 {
                let length = 32 + count as usize * 20;
                let mut bytes = vec![0; length];
                bytes[..32].copy_from_slice(&body[16..]);
                f.read_exact(&mut bytes[32..])?;
                let mut entry = parse_dir_entry(&bytes);
                entry.file_position = position as i64;
                Some(entry)
            } else {
                entries
                    .iter()
                    .find(|entry| entry.file_position == position as i64)
                    .cloned()
            };
            if let Some(entry) = entry {
                local_entries.push(entry);
            }
        } else if kind == "ZISRAWMETADATA" && meta_xml.is_empty() {
            let mut body = [0u8; 256];
            f.read_exact(&mut body)?;
            let length = read_i32(&body, 0);
            if length > 0 {
                let offset = position + SEG_HEADER as u64 + 256;
                if length as u64 > file_len.saturating_sub(offset) {
                    return Err(czi_invalid_data("CZI metadata exceeds file bounds"));
                }
                let mut data = vec![0; length as usize];
                f.read_exact(&mut data)?;
                meta_xml = String::from_utf8_lossy(&data).into_owned();
            }
        } else if kind == "ZISRAWATTACH" {
            let mut body = [0u8; 256];
            f.read_exact(&mut body)?;
            let length = read_i32(&body, 0);
            let name = String::from_utf8_lossy(&body[64..144])
                .trim_matches(char::from(0))
                .trim()
                .to_string();
            if length > 0 && ["Label", "SlidePreview", "TimeStamps"].contains(&name.as_str()) {
                let offset = position + SEG_HEADER as u64 + 256;
                if length as u64 > file_len.saturating_sub(offset) {
                    return Err(czi_invalid_data("CZI attachment exceeds file bounds"));
                }
                let mut data = vec![0; length as usize];
                f.read_exact(&mut data)?;
                attachments.push(CziAttachment { name, data });
            }
        }
        // The specification stores body sizes. Older generated fixtures store
        // header-inclusive sizes, so verify the next candidate's segment ID.
        let mut next = None;
        for raw in [
            position
                .saturating_add(SEG_HEADER as u64)
                .saturating_add(allocated),
            position.saturating_add(allocated),
            position
                .saturating_add(SEG_HEADER as u64)
                .saturating_add(used),
        ] {
            for candidate in [raw, raw.saturating_add(31) / 32 * 32] {
                if candidate <= position || candidate.saturating_add(SEG_HEADER as u64) > file_len {
                    continue;
                }
                f.seek(SeekFrom::Start(candidate))?;
                let mut signature = [0u8; SEG_HEADER];
                f.read_exact(&mut signature)?;
                let id = read_seg_type(&signature);
                if id.starts_with("ZISRAW") || id == "DELETED" {
                    next = Some(candidate);
                    break;
                }
            }
            if next.is_some() {
                break;
            }
        }
        match next {
            Some(value) => position = value,
            None => break,
        }
    }
    // Directory records may also reference other file parts; only local segment
    // records are loaded here. The outer reader aggregates the numbered files.
    if !local_entries.is_empty() {
        entries = local_entries;
    } else {
        entries.clear();
    }

    // SubBlock.parseMetadata: each pixel subblock has its own acquisition tags.
    // These values belong to that source plane, not to the global XML image.
    for entry in &mut entries {
        if entry.file_position < 0 {
            return Err(czi_invalid_data("CZI subblock has negative file position"));
        }
        f.seek(SeekFrom::Start(
            entry.file_position as u64 + SEG_HEADER as u64,
        ))?;
        let mut subblock_header = [0u8; 48];
        f.read_exact(&mut subblock_header)?;
        let metadata_size = read_i32(&subblock_header, 0);
        let dimension_count = read_i32(&subblock_header, 44).max(0) as u64;
        let header_size = (16 + 32 + 20 * dimension_count).max(256);
        let metadata_offset = entry.file_position as u64 + SEG_HEADER as u64 + header_size;
        entry.data_offset = Some(metadata_offset + metadata_size.max(0) as u64);
        entry.data_size = read_u64(&subblock_header, 8);
        if metadata_size <= 0 {
            continue;
        }
        if metadata_size as u64 > file_len.saturating_sub(metadata_offset) {
            return Err(czi_invalid_data(
                "CZI subblock metadata exceeds file bounds",
            ));
        }
        f.seek(SeekFrom::Start(metadata_offset))?;
        let mut bytes = vec![0; metadata_size as usize];
        f.read_exact(&mut bytes)?;
        let xml = String::from_utf8_lossy(&bytes);
        if let Some(tags) = first_element_body(&xml, "Tags") {
            entry.stage_x = child_value(tags, "StageXPosition").and_then(|v| v.parse().ok());
            entry.stage_y = child_value(tags, "StageYPosition").and_then(|v| v.parse().ok());
            entry.stage_z = child_value(tags, "FocusPosition").and_then(|v| v.parse().ok());
            entry.acquisition_time = child_value(tags, "AcquisitionTime");
            entry.timestamp = entry
                .acquisition_time
                .as_deref()
                .and_then(czi_timestamp_seconds);
            entry.exposure_time = child_value(tags, "ExposureTime").and_then(|v| v.parse().ok());
        }
    }
    Ok((meta_xml, entries, attachments))
}

/// Adapter for Java Timestamp.valueOf(...).asInstant().getMillis() / 1000d.
fn czi_timestamp_seconds(value: &str) -> Option<f64> {
    let date_time = value.get(..19)?;
    if date_time.as_bytes().get(4) != Some(&b'-') || date_time.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let mut year = date_time.get(0..4)?.parse::<i64>().ok()?;
    let month = date_time.get(5..7)?.parse::<i64>().ok()?;
    let day = date_time.get(8..10)?.parse::<i64>().ok()?;
    let hour = date_time.get(11..13)?.parse::<i64>().ok()?;
    let minute = date_time.get(14..16)?.parse::<i64>().ok()?;
    let second = date_time.get(17..19)?.parse::<i64>().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    year -= i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    let tail = value.get(19..)?;
    let offset_start = tail.find(['+', '-']).unwrap_or(tail.len());
    let fractional = tail
        .get(..offset_start)?
        .trim_end_matches('Z')
        .trim_start_matches('.');
    let millis = if fractional.is_empty() {
        0
    } else {
        let mut digits = fractional.chars().take(3).collect::<String>();
        while digits.len() < 3 {
            digits.push('0');
        }
        digits.parse::<i64>().ok()?
    };
    let offset = if offset_start < tail.len() {
        let zone = &tail[offset_start..];
        let hours = zone.get(1..3)?.parse::<i64>().ok()?;
        let minutes = zone.get(4..6)?.parse::<i64>().ok()?;
        (hours * 3600 + minutes * 60) * if zone.starts_with('-') { -1 } else { 1 }
    } else {
        0
    };
    Some(
        (days * 86400 + hour * 3600 + minute * 60 + second - offset) as f64
            + millis as f64 / 1000.0,
    )
}

/// Port of ZeissCZIReader.calculateDimensions + the prestitching / series-split /
/// per-pixel-type core split machinery (the part of `initFile` from
/// calculateDimensions through assignPlaneIndices and the mosaic tile min/max
/// row-col logic).
fn build_dimensions(meta_xml: String, entries: Vec<DirEntry>) -> std::io::Result<CziParsed> {
    if entries.is_empty() {
        return Err(czi_invalid_data("CZI directory contains no subblocks"));
    }
    // --- calculateDimensions: per-dimension extents (ZeissCZIReader:1942-2048) ---
    let mut max_z = 0i32;
    let mut max_c = 0i32;
    // Largest Z.size seen: a single subblock may encode the full Z range via its
    // dimension.size rather than per-Z starts (ZeissCZIReader:1982-1983).
    let mut max_z_size = 0i32;
    // Distinct T index values across all subblocks: Java accumulates a uniqueT set
    // over [start, start+size) and uses its cardinality (ZeissCZIReader:1986-1995).
    let mut unique_t: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let mut first_pixel_type = 0i32;

    // Distinct pixel-type codes in first-seen order (ZeissCZIReader:969-977).
    let mut pixel_types: Vec<i32> = Vec::new();

    let mut c = DimCounts {
        positions: 1,
        acquisitions: 1,
        angles: 1,
        mosaics: 1,
        rotations: 1,
        illuminations: 1,
        phases: 1,
        rotation_axis: false,
        min_scene: 0,
        min_acq: 0,
        min_angle: 0,
        min_mosaic: 0,
    };

    let (mut min_s, mut max_s) = (i32::MAX, i32::MIN);
    let (mut min_b, mut max_b) = (i32::MAX, i32::MIN);
    let (mut min_v, mut max_v) = (i32::MAX, i32::MIN);
    let (mut min_m, mut max_m) = (i32::MAX, i32::MIN);
    let (mut min_r, mut max_r) = (i32::MAX, i32::MIN);
    // Java-style rotation extent (start + size) and the largest R.size seen, used
    // to distinguish genuine rotation files from the pyramid repurposing of "R".
    let (mut min_rot, mut max_rot) = (i32::MAX, i32::MIN);
    let mut max_r_size = 0i32;
    // Max stored X/Y tile size observed at each R level, used to tell a
    // downscaled pyramid (stored sizes differ across R) from a rotation axis
    // (stored sizes equal across R).
    let mut r_level_stored_size: HashMap<i32, (i32, i32)> = HashMap::new();
    let (mut min_i, mut max_i) = (i32::MAX, i32::MIN);
    let (mut min_h, mut max_h) = (i32::MAX, i32::MIN);

    for e in &entries {
        if pixel_types.is_empty() {
            first_pixel_type = e.pixel_type;
        }
        if !pixel_types.contains(&e.pixel_type) {
            pixel_types.push(e.pixel_type);
        }

        // C/Z/T (logical max, ZeissCZIReader case 'C'/'Z'/'T').
        if let Some(&(start, size)) = e.dims.get("Z") {
            // ZeissCZIReader:1978-1984. Prefer the per-Z start extent; otherwise a
            // single subblock may encode the whole Z range via its dimension.size.
            if start > 0 && start > max_z {
                max_z = start;
            } else if size > max_z_size {
                max_z_size = size;
            }
        }
        if let Some(&(start, _)) = e.dims.get("C") {
            if start > max_c {
                max_c = start;
            }
        }
        if let Some(&(start, size)) = e.dims.get("T") {
            // ZeissCZIReader:1986-1995. Count distinct T values over [start,start+size).
            for i in start..start + size.max(1) {
                unique_t.insert(i);
            }
        }
        // Extra/modulo dimensions (ZeissCZIReader case 'S'/'I'/'B'/'M'/'H'/'V').
        //
        // The "R" dimension carries two distinct meanings in CZI files:
        //
        //   * Upstream ZeissCZIReader treats "R" as the *rotation* axis and folds
        //     it into Z via a moduloZ annotation (ZeissCZIReader:1997-1999,
        //     2043-2044, 846-849, 2216-2217). There, `rotations = maxRotation -
        //     minRotation` with `maxRotation = max(start + size)`. Resolution is
        //     instead derived from a scale-factor pyramid (ZeissCZIReader:772-784):
        //     a higher pyramid level stores a *smaller* X/Y tile.
        //
        //   * This crate repurposes the "R" *start* as the discrete pyramid
        //     resolution level (see czi_selects_pyramid_resolution_level), since it
        //     does not implement the scale-factor pyramid detection.
        //
        // Both rotation and the pyramid repurposing typically write R.size == 1 and
        // vary only the start, so size alone cannot disambiguate. We instead apply
        // Java's pyramid signal: distinct R levels are a *pyramid* iff their X tile
        // size differs (downscaling); if every R level shares the same X size, "R"
        // is a genuine rotation axis (no downsampling) and folds into Z. R.size > 1
        // is also treated as an explicit rotation signal.
        if let Some(&(start, size)) = e.dims.get("R") {
            min_r = min_r.min(start);
            max_r = max_r.max(start + 1);
            // Java-style rotation extent: maxRotation = max(start + size).
            min_rot = min_rot.min(start);
            max_rot = max_rot.max(start + size);
            max_r_size = max_r_size.max(size);
            // Track the stored X/Y tile size seen at each R level to detect
            // downscaling. Java's pyramid signal is reduced stored X/Y, not only
            // the presence of a distinct R start.
            let x_size = e.dim_stored_size("X").max(0);
            let y_size = e.dim_stored_size("Y").max(0);
            let cur = r_level_stored_size.entry(start).or_insert((x_size, y_size));
            cur.0 = cur.0.max(x_size);
            cur.1 = cur.1.max(y_size);
        }
        if let Some(&(start, _)) = e.dims.get("S") {
            min_s = min_s.min(start);
            max_s = max_s.max(start);
        }
        if let Some(&(start, size)) = e.dims.get("I") {
            min_i = min_i.min(start);
            max_i = max_i.max(start + size);
        }
        if let Some(&(start, _)) = e.dims.get("B") {
            min_b = min_b.min(start);
            max_b = max_b.max(start);
        }
        if let Some(&(start, _)) = e.dims.get("M") {
            min_m = min_m.min(start);
            max_m = max_m.max(start);
        }
        if let Some(&(start, size)) = e.dims.get("H") {
            min_h = min_h.min(start);
            max_h = max_h.max(start + size);
        }
        if let Some(&(start, _)) = e.dims.get("V") {
            min_v = min_v.min(start);
            max_v = max_v.max(start);
        }
    }

    // ZeissCZIReader:2037-2048. positions = maxS - minS + 1; acquisitions/angles/
    // mosaics use start+1 (max start + 1); illuminations/phases use
    // max(start+size) - min(start), i.e. a range count.
    if max_s != i32::MIN {
        c.positions = (max_s - min_s + 1).max(1);
        c.min_scene = min_s;
    }
    if max_b != i32::MIN {
        c.acquisitions = (max_b + 1).max(1);
        c.min_acq = min_b;
    }
    if max_v != i32::MIN {
        c.angles = (max_v + 1).max(1);
        c.min_angle = min_v;
    }
    if max_m != i32::MIN {
        c.mosaics = (max_m + 1).max(1);
        c.min_mosaic = min_m;
    }
    // Rotation -> moduloZ (ZeissCZIReader:2043-2044). Treat "R" as a rotation axis
    // (rather than the crate's pyramid repurposing) when either:
    //   * some subblock explicitly records R.size > 1, or
    //   * there are multiple R levels that all share the same X tile size (i.e.
    //     no downscaling, so they are not a pyramid).
    // When R levels have differing X sizes, "R" is a downscaled pyramid and stays
    // the resolution selector.
    let distinct_r_levels = r_level_stored_size.len();
    let all_r_same_stored_size = {
        let mut sizes = r_level_stored_size.values().copied();
        match sizes.next() {
            Some(first) => sizes.all(|s| s == first),
            None => true,
        }
    };
    let rotation_axis = max_r_size > 1 || (distinct_r_levels > 1 && all_r_same_stored_size);
    if rotation_axis && max_rot != i32::MIN && min_rot != i32::MAX {
        c.rotations = (max_rot - min_rot).max(1);
        c.rotation_axis = true;
    }
    let _ = min_r;
    if max_i != i32::MIN && min_i != i32::MAX {
        c.illuminations = (max_i - min_i).max(1);
    }
    if max_h != i32::MIN && min_h != i32::MAX {
        c.phases = (max_h - min_h).max(1);
    }

    // sizeZ: max of the per-Z-start extent (max_z + 1) and any single subblock
    // that spanned the whole Z range via dimension.size (ZeissCZIReader:1978-1984).
    let mut z_count = ((max_z + 1) as u32).max(max_z_size.max(0) as u32);
    let mut c_count = (max_c + 1) as u32;
    // sizeT = |uniqueT| (ZeissCZIReader:1986-1995), falling back to 1 when no
    // subblock declared a T dimension.
    let mut t_count = (unique_t.len() as u32).max(1);

    let (pt, spp) = czi_pixel_type(first_pixel_type)?;

    // --- modulo annotations (ZeissCZIReader:832-860) ---
    // rotations -> modulo Z, illuminations -> modulo C, phases -> modulo T.
    let mut modulo_z = None;
    let mut modulo_c = None;
    let mut modulo_t = None;
    // Rotation/illumination/phase labels parsed from "...|Rotations|" etc. keys in
    // the metadata XML (ZeissCZIReader:3733-3741).
    let rotation_labels = parse_modulo_labels(&meta_xml, "Rotations");
    let illumination_labels = parse_modulo_labels(&meta_xml, "Illuminations");
    let phase_labels = parse_modulo_labels(&meta_xml, "Phases");
    if c.rotations > 1 {
        // ZeissCZIReader:846-849. step = original sizeZ, end = sizeZ*(rotations-1).
        // When rotation labels are present, Java collapses end to start
        // (ZeissCZIReader:1246-1249) since the labels enumerate the axis.
        let mut end = (z_count as i32 * (c.rotations - 1)) as f64;
        if !rotation_labels.is_empty() {
            end = 0.0;
        }
        modulo_z = Some(ModuloAnnotation {
            parent_dimension: "Z".into(),
            modulo_type: "rotation".into(),
            type_description: None,
            start: 0.0,
            step: z_count as f64,
            end,
            unit: String::new(),
            labels: rotation_labels,
        });
        z_count *= c.rotations as u32;
    }
    if c.illuminations > 1 {
        let mut end = (c_count as i32 * (c.illuminations - 1)) as f64;
        if !illumination_labels.is_empty() {
            end = 0.0;
        }
        modulo_c = Some(ModuloAnnotation {
            parent_dimension: "C".into(),
            modulo_type: "illumination".into(),
            type_description: None,
            start: 0.0,
            step: c_count as f64,
            end,
            unit: String::new(),
            labels: illumination_labels,
        });
        c_count *= c.illuminations as u32;
    }
    if c.phases > 1 {
        let mut end = (t_count as i32 * (c.phases - 1)) as f64;
        if !phase_labels.is_empty() {
            end = 0.0;
        }
        modulo_t = Some(ModuloAnnotation {
            parent_dimension: "T".into(),
            modulo_type: "phase".into(),
            type_description: None,
            start: 0.0,
            step: t_count as f64,
            end,
            unit: String::new(),
            labels: phase_labels,
        });
        t_count *= c.phases as u32;
    }

    // --- maxResolution / pyramid scale detection ---
    // The "R" dimension supplies discrete resolution levels in this crate's model,
    // UNLESS it is acting as a rotation axis (R.size > 1). In the rotation case the
    // R start indexes rotation (folded into Z), so there is a single resolution.
    let max_resolution = if !c.rotation_axis {
        let mut keys: Vec<CziResolutionKey> = Vec::new();
        for e in &entries {
            let key = resolution_key(e, false);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        (keys.len() as i32 - 1).max(0)
    } else {
        0
    };

    // --- seriesCount and prestitching (ZeissCZIReader:864-1003) ---
    // seriesCount = positions * acquisitions * angles, *= mosaics only when there
    // is no pyramid (maxResolution == 0); otherwise prestitched = true.
    let mut prestitched = false;
    let mosaics_as_series = if max_resolution == 0 {
        c.mosaics > 1 && c.mosaics_exposed_as_series()
    } else {
        prestitched = true;
        false
    };
    if c.mosaics > 1 && !mosaics_as_series {
        // Mosaic tiles are stitched into a single image per series.
        prestitched = true;
    }

    // --- mosaic image-fusion series rebalancing (ZeissCZIReader:941-1003) ---
    //
    // Faithful port of Java's plane-count-driven `seriesCount` collapse. When the
    // calculated plane budget (`imageCount * seriesCount`) exceeds what the file
    // actually stores (`planes.size() * scanDim`), the mosaics were fused at
    // acquisition time and Java collapses or re-balances the series count. This
    // is independent of the scale-factor pyramid model: it depends only on the
    // integer relationships between imageCount / seriesCount / plane count /
    // sizeZ / sizeT / positions / mosaics, all of which this crate already has.
    //
    // Scope: ported for the non-pyramid case (`max_resolution == 0`). When a
    // pyramid is present Java's `planes.size()` excludes reduced-resolution
    // subblocks (which this crate keeps as "R" buckets in `entries`) and `scanDim`
    // is derived from the size/planeSize ratio (not computed here), so the
    // precondition cannot be reproduced faithfully; in that case Java already
    // forces `prestitched = true` and the relevant collapse branches at 999-1003
    // only fire when `max_resolution == 0` regardless.
    //
    // `scanDim` is the line-scan-cytometry stored/plane size ratio
    // (ZeissCZIReader:804/817). This crate does not detect line-scan cytometry, so
    // every full-resolution plane has ratio 1, i.e. scanDim == 1.
    //
    // `seriesCount` here is the extra-dimension product *before* the per-pixel-
    // type split (Java applies the per-pixel-type multiplication afterwards at
    // 979-993). `image_count_full` is Java's `getImageCount()` (sizeZ * logical
    // sizeC * sizeT) computed before the per-pixel-type sizeC division.
    let image_count_full = z_count * c_count * t_count;
    let scan_dim: u32 = 1;
    // Number of valid full-resolution planes. With no pyramid, every directory
    // entry is a full-resolution plane (Java's `planes.size()` / `fullResBlockCount`
    // after removing reduced-resolution subblocks).
    let plane_count = entries.len() as u32;
    let mut series_count = (c.positions * c.acquisitions * c.angles).max(1);
    if max_resolution == 0 {
        series_count *= c.mosaics.max(1);
    }
    // When the collapse fires (952-960) we drop all extra-dimension splitting and
    // expose a single series matching every subblock. When only positions are
    // collapsed (947-950 / 999-1003), the surviving series no longer split by S,
    // so the scene selector must match every position.
    let mut collapse_all = false;
    let mut position_collapsed = false;
    let is_group_files = true;
    if max_resolution == 0 && plane_count > 0 {
        let lhs = image_count_full as u64 * series_count as u64;
        let rhs = plane_count as u64 * scan_dim as u64;
        if lhs > rhs {
            let sz = z_count.max(1);
            if plane_count != image_count_full
                && plane_count != t_count
                && (plane_count % (series_count as u32 * sz)) == 0
            {
                // ZeissCZIReader:947-950 is guarded by `!isGroupFiles()`.
                // Java readers group files by default (FormatReader.group =
                // true, and this crate groups numbered "(n).czi" parts like
                // Java), so the guard is false and positions never collapse
                // here.
                if !is_group_files
                    && c.positions > 1
                    && plane_count == (image_count_full * series_count as u32) / c.positions as u32
                {
                    series_count /= c.positions;
                    c.positions = 1;
                    position_collapsed = true;
                }
            } else if plane_count == t_count
                || plane_count == image_count_full
                || (!is_group_files && c.positions > 1)
            {
                // ZeissCZIReader:952-960: image was fully fused; collapse to one
                // series. The `!isGroupFiles() && positions > 1` alternative is
                // false under Java's default grouping (see above).
                c.positions = 1;
                c.acquisitions = 1;
                c.mosaics = 1;
                c.angles = 1;
                series_count = 1;
                collapse_all = true;
            } else if series_count > c.mosaics && c.mosaics > 1 && prestitched {
                // ZeissCZIReader:961-964.
                series_count /= c.mosaics;
                c.mosaics = 1;
            }
        }
    }

    // ZeissCZIReader:999-1003: a prestitched image whose series count equals
    // mosaics * positions is a big single image expecting (absent) pyramids;
    // expose one series per position.
    if prestitched
        && max_resolution == 0
        && series_count == (c.mosaics.max(1) * c.positions.max(1))
        && series_count != c.positions
    {
        series_count = c.positions.max(1);
        c.mosaics = 1;
    }
    let _ = series_count;

    // --- per-pixel-type core split (ZeissCZIReader:969-995) ---
    // Each distinct pixel type yields its own core/series with sizeC divided.
    let original_c = c_count;
    let pixel_type_count = pixel_types.len().max(1);
    if pixel_type_count > 1 {
        c_count = (original_c / pixel_type_count as u32).max(1);
    }

    // --- build the extra-dimension series list (assignPlaneIndices) ---
    // Series = positions * acquisitions * angles * (mosaics if exposed) *
    // pixel_type_count. Each series selects its subblocks via the extra-dim
    // selectors; resolutions come from the "R" buckets within that selection.
    let mosaic_factor = if mosaics_as_series { c.mosaics } else { 1 };

    let mut series: Vec<CziSeries> = Vec::new();
    for ptype in 0..pixel_type_count {
        for s_idx in 0..c.positions {
            for b_idx in 0..c.acquisitions {
                for v_idx in 0..c.angles {
                    for m_idx in 0..mosaic_factor {
                        // When the fusion rebalancing collapsed everything into a
                        // single series (ZeissCZIReader:952-960), the series must
                        // match every subblock regardless of S/B/V/M, so leave all
                        // extra-dimension selectors unset.
                        let scene = if !collapse_all && !position_collapsed && max_s != i32::MIN {
                            Some(c.min_scene + s_idx)
                        } else {
                            None
                        };
                        let acquisition = if !collapse_all && max_b != i32::MIN {
                            Some(c.min_acq + b_idx)
                        } else {
                            None
                        };
                        let angle = if !collapse_all && max_v != i32::MIN {
                            Some(c.min_angle + v_idx)
                        } else {
                            None
                        };
                        let mosaic = if mosaics_as_series {
                            Some(c.min_mosaic + m_idx)
                        } else {
                            None
                        };
                        let resolutions = compute_resolutions(
                            &entries,
                            scene,
                            acquisition,
                            angle,
                            mosaic,
                            c.rotation_axis,
                        )?;
                        series.push(CziSeries {
                            scene,
                            acquisition,
                            angle,
                            mosaic,
                            pixel_type_index: ptype,
                            palm_size: None,
                            attachment: None,
                            resolutions,
                        });
                    }
                }
            }
        }
    }
    if series.is_empty() {
        series.push(CziSeries {
            scene: None,
            acquisition: None,
            angle: None,
            mosaic: None,
            pixel_type_index: 0,
            palm_size: None,
            attachment: None,
            resolutions: vec![CziResolution {
                origin: (0, 0),
                r: 0,
                scale_x: 1,
                scale_y: 1,
                width: 0,
                height: 0,
            }],
        });
    }

    // --- PALM detection and per-size series split (ZeissCZIReader:1123-1193) ---
    // PALM requires <= 2 planes and an image count of <= 2; if the XML marks the
    // file as PALM, the two planes are split into two series (one channel each)
    // when they have *different* stored sizes (a same-size pair is reverted to a
    // single 2-channel series, ZeissCZIReader:1174-1192).
    let image_count = z_count * c_count * t_count;
    let mut palm = false;
    if entries.len() <= 2 && image_count <= 2 && check_palm(&meta_xml) {
        // Distinct stored-size buckets among the (<= 2) subblocks.
        let mut sizes: Vec<(u32, u32)> = Vec::new();
        for e in &entries {
            let sx = e.dim_stored_size("X").max(0) as u32;
            let sy = e.dim_stored_size("Y").max(0) as u32;
            if !sizes.contains(&(sx, sy)) {
                sizes.push((sx, sy));
            }
        }
        if sizes.len() == 2 {
            // Genuine PALM: split into two single-channel series, each sized to its
            // own stored tile (ZeissCZIReader:1150-1173).
            palm = true;
            c_count = 1;
            series.clear();
            for &(sx, sy) in &sizes {
                series.push(CziSeries {
                    scene: None,
                    acquisition: None,
                    angle: None,
                    mosaic: None,
                    pixel_type_index: 0,
                    palm_size: Some((sx, sy)),
                    attachment: None,
                    resolutions: vec![CziResolution {
                        origin: (0, 0),
                        r: 0,
                        scale_x: 1,
                        scale_y: 1,
                        width: sx,
                        height: sy,
                    }],
                });
            }
        }
        // Same-size pair => not PALM; leave the existing 2-channel series untouched.
    }

    Ok(CziParsed {
        meta_xml,
        entries,
        z_count: z_count.max(1),
        c_count: c_count.max(1),
        t_count: t_count.max(1),
        pixel_type: pt,
        spp,
        series,
        pixel_types: if pixel_types.is_empty() {
            vec![first_pixel_type]
        } else {
            pixel_types
        },
        modulo_z,
        modulo_c,
        modulo_t,
        rotations: c.rotations,
        illuminations: c.illuminations,
        phases: c.phases,
        rotation_axis: c.rotation_axis,
        max_resolution,
        palm,
        mosaics: c.mosaics,
        prestitched,
    })
}

/// Port of ZeissCZIReader.checkPALM (ZeissCZIReader:2277-2335). The file is PALM
/// when either:
///
/// 1. the metadata XML carries a `CustomAttributes` block whose descendant
///    `LsmTag` elements include a `Name` attribute starting with "palm"
///    (case-insensitive), or
/// 2. the `Experiment → ExperimentBlocks → AcquisitionBlock → MultiTrackSetup →
///    TrackSetup → PalmSlider` element graph exists and the `PalmSlider` text
///    content parses (Java `Boolean.parseBoolean`) as `true`.
///
/// Java's control flow is preserved exactly: the `LsmTag` check comes first; if
/// no `Experiment` element is present the method returns `false`; and the
/// `PalmSlider` value is only consulted after walking the full nested path
/// (`getFirstNode` descends to the first matching descendant at each step). The
/// crate keeps the metadata as a raw XML string (no DOM), so the nested walk uses
/// `first_element_body` to slice each successive container before searching it.
fn check_palm(xml: &str) -> bool {
    if xml.is_empty() {
        return false;
    }

    // (1) CustomAttributes/LsmTag with Name starting "palm" (ZeissCZIReader:2293).
    // getElementsByTagName("LsmTag") returns *descendants* of the first
    // CustomAttributes block, so restrict the LsmTag scan to that block's body.
    if let Some(custom) = first_element_body(xml, "CustomAttributes") {
        let lower = custom.to_ascii_lowercase();
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find("<lsmtag") {
            let tag_start = search_from + rel;
            let tag_end = lower[tag_start..]
                .find('>')
                .map(|e| tag_start + e)
                .unwrap_or(lower.len());
            let tag = &lower[tag_start..tag_end];
            if let Some(npos) = tag.find("name=") {
                let rest = &tag[npos + 5..];
                let trimmed = rest.trim_start_matches(['"', '\'']);
                if trimmed.starts_with("palm") {
                    return true;
                }
            }
            search_from = tag_end.max(tag_start + 1);
        }
    }

    // (2) Experiment → ExperimentBlocks → AcquisitionBlock → MultiTrackSetup →
    // TrackSetup → PalmSlider (ZeissCZIReader:2310-2334). Each `getFirstNode`
    // step must succeed (the whole path must exist) or Java returns false; an
    // absent `Experiment` short-circuits the same way.
    let Some(experiment) = first_element_body(xml, "Experiment") else {
        return false;
    };
    let Some(blocks) = first_element_body(experiment, "ExperimentBlocks") else {
        return false;
    };
    let Some(acquisition) = first_element_body(blocks, "AcquisitionBlock") else {
        return false;
    };
    let Some(multi_track) = first_element_body(acquisition, "MultiTrackSetup") else {
        return false;
    };
    let Some(track_setup) = first_element_body(multi_track, "TrackSetup") else {
        return false;
    };
    let Some(palm_slider) = first_element_body(track_setup, "PalmSlider") else {
        return false;
    };
    // Boolean.parseBoolean: true only for an exact (case-insensitive) "true".
    palm_slider.trim().eq_ignore_ascii_case("true")
}

/// Parse a space-separated modulo label list from the metadata XML for a key
/// ending in `|<name>|` (ZeissCZIReader:3733-3741, e.g. "...|Rotations|").
/// The crate keeps metadata as a raw XML/key-value string, so we scan for the
/// `<Key>...|Name|</Key><Value>label0 label1 ...</Value>` pairing heuristically.
fn parse_modulo_labels(xml: &str, name: &str) -> Vec<String> {
    if xml.is_empty() {
        return Vec::new();
    }
    // Match an element whose tag name ends with the modulo name, e.g.
    // <Rotations>a b c</Rotations>, which is how CZI metadata stores these axes.
    if let Some(body) = first_element_body(xml, name) {
        let value = crate::common::xml::decode_xml_escaped_str(body);
        let labels: Vec<String> = value.split_whitespace().map(|s| s.to_string()).collect();
        if labels.len() > 1 {
            return labels;
        }
    }
    Vec::new()
}

/// Read the significant ("valid") bit depth Java exposes as `getBitsPerPixel`.
///
/// ZeissCZIReader (`translateInformation`) sets `core.bitsPerPixel` from the
/// first `<ComponentBitCount>` value under the `<Image>` node (12 for a 16-bit
/// camera storing 12 significant bits). When absent, callers fall back to the
/// storage bit depth (8 * bytes-per-sample).
fn parse_component_bit_count(xml: &str) -> Option<u8> {
    if xml.is_empty() {
        return None;
    }
    child_value(xml, "ComponentBitCount")?
        .trim()
        .parse::<u8>()
        .ok()
}

/// Slice out the body of the first `<{tag}> ... </{tag}>` element (case
/// sensitive, matching CZI's mixed-case element names). Returns the inner text
/// between the open and close tags, or `None` if not found.
fn first_element_body<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let (start, qname, after_open) = find_start_tag(xml, tag, 0)?;
    if xml[start..after_open].trim_end().ends_with("/>") {
        return Some(&xml[after_open..after_open]);
    }
    let mut depth = 1usize;
    let mut position = after_open;
    while let Some(relative) = xml[position..].find('<') {
        let current = position + relative;
        if xml[current..].starts_with("<!--") {
            position = current + xml[current..].find("-->")? + 3;
            continue;
        }
        if xml[current..].starts_with("<![CDATA[") {
            position = current + xml[current..].find("]]>")? + 3;
            continue;
        }
        let current_tag = start_tag_slice(xml, current)?;
        if let Some(closing) = current_tag.strip_prefix("</") {
            let name = closing.trim_end_matches('>').trim();
            if name == qname {
                depth -= 1;
                if depth == 0 {
                    return Some(&xml[after_open..current]);
                }
            }
        } else if start_tag_name(current_tag) == Some(qname)
            && !current_tag.trim_end().ends_with("/>")
        {
            depth += 1;
        }
        position = current + current_tag.len();
    }
    None
}

fn find_start_tag<'a>(
    xml: &'a str,
    local_name: &str,
    from: usize,
) -> Option<(usize, &'a str, usize)> {
    let mut search_from = from;
    while let Some(rel) = xml[search_from..].find('<') {
        let start = search_from + rel;
        let next = xml[start + 1..].chars().next()?;
        if matches!(next, '/' | '?' | '!') {
            search_from = start + 1;
            continue;
        }
        let tag = start_tag_slice(xml, start)?;
        let qname = start_tag_name(tag)?;
        if xml_local_name(qname) == local_name {
            return Some((start, qname, start + tag.len()));
        }
        search_from = start + 1;
    }
    None
}

fn start_tag_slice(xml: &str, pos: usize) -> Option<&str> {
    let mut quote = None;
    for (rel, ch) in xml[pos..].char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '>' => return Some(&xml[pos..pos + rel + ch.len_utf8()]),
            None => {}
        }
    }
    None
}

fn start_tag_name(tag: &str) -> Option<&str> {
    let body = tag.strip_prefix('<')?.trim_start();
    let end = body
        .find(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .unwrap_or(body.len());
    if end == 0 {
        None
    } else {
        Some(&body[..end])
    }
}

fn xml_local_name(name: &str) -> &str {
    name.rsplit_once(':')
        .map(|(_, local)| local)
        .unwrap_or(name)
}

/// Value of a direct child element `<{child}>value</{child}>` within `block`.
fn child_value(block: &str, child: &str) -> Option<String> {
    let v = crate::common::xml::decode_xml_escaped_str(first_element_body(block, child)?.trim());
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Iterate the `<Channel ...> ... </Channel>` elements directly contained in the
/// first `<Channels>` block found inside `scope` (the CZI `Dimensions` or
/// `DisplaySetting` subtree). Returns one block string per channel.
fn channel_blocks(scope: &str) -> Vec<&str> {
    let Some(channels) = first_element_body(scope, "Channels") else {
        return Vec::new();
    };
    channel_blocks_in_channels(channels)
}

fn channel_blocks_in_channels(channels: &str) -> Vec<&str> {
    element_blocks(channels, "Channel")
}

fn element_blocks<'a>(scope: &'a str, tag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((start, _, after_open)) = find_start_tag(scope, tag, pos) {
        let end = if scope[start..after_open].trim_end().ends_with("/>") {
            after_open
        } else {
            let Some(body) = first_element_body(&scope[start..], tag) else {
                break;
            };
            let closing = after_open + body.len();
            let Some(closing_tag) = start_tag_slice(scope, closing) else {
                break;
            };
            closing + closing_tag.len()
        };
        out.push(&scope[start..end]);
        pos = end;
    }
    out
}

/// The `Name` attribute of a `<Channel ... Name="...">` start tag.
fn channel_name_attr(block: &str) -> Option<String> {
    let tag = start_tag_slice(block, 0)?;
    let v = xml_start_tag_attr(tag, "Name")?.trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn xml_start_tag_attr(tag: &str, attr_name: &str) -> Option<String> {
    let mut body = tag.strip_prefix('<')?;
    body = body.trim_end_matches('>').trim_end_matches('/').trim();
    let mut i = body
        .find(|ch: char| ch.is_whitespace())
        .unwrap_or(body.len());
    let bytes = body.as_bytes();
    while i < body.len() {
        while i < body.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < body.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = &body[name_start..i];
        while i < body.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= body.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < body.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= body.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            while i < body.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        i += 1;
        let value_start = i;
        while i < body.len() && bytes[i] != quote {
            i += 1;
        }
        let value = &body[value_start..i.min(body.len())];
        if name == attr_name {
            return Some(crate::common::xml::decode_xml_escaped_str(value));
        }
        i += 1;
    }
    None
}

fn parse_czi_channel_color(color: &str) -> Option<i32> {
    let mut hex = color.trim().trim_start_matches('#');
    if hex.len() > 6 {
        let end = hex.len().min(8);
        hex = &hex[2..end];
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|rgb| ((rgb << 8) | 0xff) as i32)
}

/// Build the per-channel OME metadata the way ZeissCZIReader does:
///   1. `Information/Image/Dimensions/Channels` provides the channel count plus
///      emission/excitation wavelengths.
///   2. `DisplaySetting/Channels` provides the channel `Name` (overriding),
///      colour, and dye wavelength overrides, indexed positionally.
///      The unrelated `Experiment/.../Channels` setup blocks are *not* counted.
fn build_czi_channels(xml: &str) -> Vec<crate::common::ome_metadata::OmeChannel> {
    use crate::common::ome_metadata::OmeChannel;

    // Pass 1: Dimensions/Channels — count + wavelengths.
    let mut channels: Vec<OmeChannel> = Vec::new();
    if let Some(information) = first_element_body(xml, "Information") {
        if let Some(image) = first_element_body(information, "Image") {
            let mut blocks = Vec::new();
            if let Some(dims) = first_element_body(image, "Dimensions") {
                if let Some(channels_body) = first_element_body(dims, "Channels") {
                    blocks = channel_blocks_in_channels(channels_body);
                } else {
                    blocks = element_blocks(image, "Channel");
                }
            }
            for block in blocks {
                channels.push(OmeChannel {
                    name: channel_name_attr(block),
                    samples_per_pixel: 1,
                    pinhole_size: child_value(block, "PinholeSize").and_then(|v| v.parse().ok()),
                    illumination_type: child_value(block, "IlluminationType"),
                    acquisition_mode: child_value(block, "AcquisitionMode"),
                    detector_settings_binning: first_element_body(block, "DetectorSettings")
                        .and_then(|v| child_value(v, "Binning"))
                        .map(|v| v.replace(',', "x")),
                    detector_ref: first_element_body(block, "DetectorSettings").and_then(|scope| {
                        let (start, _, _) = find_start_tag(scope, "Detector", 0)?;
                        let id = xml_start_tag_attr(start_tag_slice(scope, start)?, "Id")?;
                        let id: String = id.chars().filter(|c| !c.is_whitespace()).collect();
                        Some(if id.starts_with("Detector:") {
                            id
                        } else {
                            format!("Detector:{id}")
                        })
                    }),
                    filter_set_ref: find_start_tag(block, "FilterSetRef", 0).and_then(
                        |(start, _, _)| xml_start_tag_attr(start_tag_slice(block, start)?, "Id"),
                    ),
                    color: child_value(block, "Color").and_then(|s| {
                        // Extra Rust support: Java only reads CZI false colors from
                        // DisplaySetting/Channels, but pack Dimensions/Channels
                        // colors identically when they are present.
                        parse_czi_channel_color(&s)
                    }),
                    emission_wavelength: child_value(block, "EmissionWavelength")
                        .and_then(|s| s.parse().ok()),
                    excitation_wavelength: child_value(block, "ExcitationWavelength")
                        .and_then(|s| s.parse().ok()),
                    ..Default::default()
                });
            }
        }
    }

    // Pass 2: DisplaySetting/Channels — name + colour (positional, may extend).
    for ds in element_blocks(xml, "DisplaySetting") {
        for (i, block) in channel_blocks(ds).into_iter().enumerate() {
            while channels.len() <= i {
                channels.push(OmeChannel {
                    samples_per_pixel: 1,
                    ..Default::default()
                });
            }
            if let Some(name) = channel_name_attr(block) {
                channels[i].name = Some(name);
            }
            let color = child_value(block, "Color")
                .or_else(|| child_value(block, "OriginalColor"))
                .and_then(|s| parse_czi_channel_color(&s));
            if color.is_some() {
                channels[i].color = color;
            }
            if let Some(fluor) =
                child_value(block, "DyeName").or_else(|| child_value(block, "ShortName"))
            {
                channels[i].fluor = Some(fluor);
            }
            if let Some(emission) =
                child_value(block, "DyeMaxEmission").and_then(|s| s.parse().ok())
            {
                channels[i].emission_wavelength = Some(emission);
            }
            if let Some(excitation) =
                child_value(block, "DyeMaxExcitation").and_then(|s| s.parse().ok())
            {
                channels[i].excitation_wavelength = Some(excitation);
            }
        }
    }

    channels
}

fn czi_physical_size(xml: &str, axis: &str) -> Option<f64> {
    let scaling = first_element_body(xml, "Scaling")?;
    let items = first_element_body(scaling, "Items")?;
    let mut pos = 0usize;
    while let Some((start, qname, after_open)) = find_start_tag(items, "Distance", pos) {
        let tag = start_tag_slice(items, start)?;
        let close = format!("</{}>", qname);
        let Some(end_rel) = items[after_open..].find(&close) else {
            break;
        };
        let end = after_open + end_rel;
        if xml_start_tag_attr(tag, "Id").as_deref() == Some(axis) {
            let metres = child_value(&items[start..end], "Value")?
                .trim()
                .parse::<f64>()
                .ok()?;
            let micrometres = metres * 1_000_000.0;
            if micrometres > 0.0 {
                return Some(micrometres);
            }
        }
        pos = end + close.len();
    }
    None
}

impl DimCounts {
    /// Whether mosaics should be exposed as separate series rather than stitched.
    /// Mirrors the assignPlaneIndices guard that only adds 'M' to the extra-dim
    /// order when `mosaics <= seriesCount && (!prestitched || !autostitching)`.
    /// This crate always allows autostitching, so mosaics are stitched whenever
    /// there is more than one tile; they are exposed as series only when there is
    /// genuinely no overlap to stitch (single mosaic). In practice this means
    /// mosaics are always prestitched here.
    fn mosaics_exposed_as_series(&self) -> bool {
        false
    }
}

/// Build the sorted resolution list for one series selection. Each "R" level
/// becomes a resolution; the X/Y extent is the stitched bounding box of all
/// subblocks matching the selection at that level (mosaic prestitching).
fn resolution_scale(logical: i32, stored: i32) -> i32 {
    if logical > 0 && stored > 0 && logical > stored {
        1 + (logical - 1) / stored
    } else {
        1
    }
}

fn resolution_key(e: &DirEntry, rotation_axis: bool) -> CziResolutionKey {
    if rotation_axis {
        return CziResolutionKey {
            r: 0,
            scale_x: 1,
            scale_y: 1,
        };
    }
    CziResolutionKey {
        r: e.dim_start("R"),
        scale_x: resolution_scale(e.dim_size("X"), e.dim_stored_size("X")),
        scale_y: resolution_scale(e.dim_size("Y"), e.dim_stored_size("Y")),
    }
}

fn compute_resolutions(
    entries: &[DirEntry],
    scene: Option<i32>,
    acquisition: Option<i32>,
    angle: Option<i32>,
    mosaic: Option<i32>,
    rotation_axis: bool,
) -> std::io::Result<Vec<CziResolution>> {
    // Resolution key -> (min_col, min_row, max_x_end, max_y_end)
    //
    // The stitched extent is the bounding box of all subblocks in the selection;
    // this collapses to a single tile's size when there is only one tile, and to
    // the full mosaic span when there are several (ZeissCZIReader prestitching /
    // the calculateDimensions(s, true) min/max row-col logic at 1034-1076).
    let mut buckets: HashMap<CziResolutionKey, (i64, i64, i64, i64)> = HashMap::new();
    for e in entries {
        if !entry_in_series(e, scene, acquisition, angle, mosaic) {
            continue;
        }
        let key = resolution_key(e, rotation_axis);
        // Logical positions are signed and need not be multiples of the
        // downsampling factor. Subtract the origin before scaling.
        let col = i64::from(e.dim_start("X"));
        let row = i64::from(e.dim_start("Y"));
        let dx = i64::from(e.dim_stored_size("X").max(0)) * i64::from(key.scale_x);
        let dy = i64::from(e.dim_stored_size("Y").max(0)) * i64::from(key.scale_y);
        let entry = buckets.entry(key).or_insert((col, row, col + dx, row + dy));
        entry.0 = entry.0.min(col);
        entry.1 = entry.1.min(row);
        entry.2 = entry.2.max(col + dx);
        entry.3 = entry.3.max(row + dy);
    }

    let mut resolutions = Vec::with_capacity(buckets.len());
    for (key, (left, top, right, bottom)) in buckets {
        resolutions.push(CziResolution {
            origin: (left as i32, top as i32),
            r: key.r,
            scale_x: key.scale_x,
            scale_y: key.scale_y,
            width: u32::try_from((right - left) / i64::from(key.scale_x))
                .map_err(|_| czi_invalid_data("CZI mosaic width overflows"))?,
            height: u32::try_from((bottom - top) / i64::from(key.scale_y))
                .map_err(|_| czi_invalid_data("CZI mosaic height overflows"))?,
        });
    }
    resolutions.sort_by_key(|res| {
        CziResolutionKey {
            r: res.r,
            scale_x: res.scale_x,
            scale_y: res.scale_y,
        }
        .sort_key()
    });
    // ZeissCZIReader:1094-1103 sizes each reduced level as the base level's
    // size divided by the level's downsampling factor, and openBytes
    // (ZeissCZIReader:395-439) places every reduced tile relative to the base
    // level's minimum row/column before dividing by that factor. A reduced
    // level's own stored-tile bounding box can be offset and a few pixels
    // larger or smaller, so derive reduced extents from the base level.
    if let Some(base) = resolutions
        .first()
        .filter(|base| base.scale_x == 1 && base.scale_y == 1)
        .cloned()
    {
        for res in resolutions.iter_mut().skip(1) {
            if res.scale_x > 1 || res.scale_y > 1 {
                res.origin = base.origin;
                res.width = base.width / res.scale_x as u32;
                res.height = base.height / res.scale_y as u32;
            }
        }
    }
    if resolutions.is_empty() {
        resolutions.push(CziResolution {
            origin: (0, 0),
            r: 0,
            scale_x: 1,
            scale_y: 1,
            width: 0,
            height: 0,
        });
    }
    Ok(resolutions)
}

impl CziResolution {
    /// Tile position in this level's pixel grid. Signed: a reduced-level tile
    /// may start before the base level's minimum row/column, which Java's
    /// Region intersection simply clips (ZeissCZIReader:433-441).
    fn tile_origin(&self, entry: &DirEntry) -> (i64, i64) {
        if entry.dim_stored_size("X") as u32 == self.width
            && entry.dim_stored_size("Y") as u32 == self.height
        {
            return (0, 0);
        }
        let x = i64::from(entry.dim_start("X")) - i64::from(self.origin.0);
        let y = i64::from(entry.dim_start("Y")) - i64::from(self.origin.1);
        (x / i64::from(self.scale_x), y / i64::from(self.scale_y))
    }
}

/// Whether a directory entry belongs to the given series selection.
fn entry_in_series(
    e: &DirEntry,
    scene: Option<i32>,
    acquisition: Option<i32>,
    angle: Option<i32>,
    mosaic: Option<i32>,
) -> bool {
    let ok = |sel: Option<i32>, name: &str| -> bool {
        match sel {
            // Selector active: entry must match (or lack the dimension entirely,
            // matching the "single position" fallback in calculateDimensions).
            Some(v) => !e.has_dim(name) || e.dim_start(name) == v,
            None => true,
        }
    };
    ok(scene, "S") && ok(acquisition, "B") && ok(angle, "V") && ok(mosaic, "M")
}

// ---- decompression ---------------------------------------------------------

fn decompress_subblock(
    data: &[u8],
    compression: i32,
    tile_width: usize,
    tile_height: usize,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    match compression {
        0 => Ok(data.to_vec()), // Uncompressed
        1 => {
            // JPEG
            crate::common::codec::decompress_jpeg(data)
        }
        2 => {
            // LZW
            use weezl::{decode::Decoder, BitOrder};
            let mut dec = Decoder::with_tiff_size_switch(BitOrder::Msb, 8);
            dec.decode(data)
                .map_err(|e| BioFormatsError::Codec(e.to_string()))
        }
        4 => {
            // JPEG-XR
            match crate::common::codec::decompress_jpegxr(data) {
                Ok(decoded) => Ok(decoded),
                Err(_) if data.len() == max_bytes => Ok(data.to_vec()),
                Err(_) => Ok(vec![0; max_bytes]),
            }
        }
        5 => {
            // Zstd
            crate::common::codec::zstd_decode_all(data)
        }
        6 => decompress_zstd_1(data),
        104 => {
            // Camera-specific 12-bit packed pixels, with column reversal.
            // (matches ZeissCZIReader case 104)
            let mut decoded = decode_12bit_camera(data, max_bytes)?;
            reverse_columns_16bit(&mut decoded, tile_width, tile_height);
            Ok(decoded)
        }
        504 => {
            // Camera-specific 12-bit packed pixels without column reversal.
            decode_12bit_camera(data, max_bytes)
        }
        _ => Err(BioFormatsError::UnsupportedFormat(format!(
            "CZI: unknown compression {}",
            compression
        ))),
    }
}

/// Decode 12-bit camera-packed pixel data into 16-bit samples.
///
/// Port of ZeissCZIReader.decode12BitCamera: unpacks the input into 4-bit
/// nibbles (3 nibbles per 2 output bytes), performs an in-place nibble reorder,
/// then reassembles 16-bit values.
fn decode_12bit_camera(data: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut decoded = vec![0u8; max_bytes];

    let four_bits_len = (max_bytes / 2) * 3;
    let required_bytes = four_bits_len.div_ceil(2);
    if data.len() < required_bytes {
        return Err(BioFormatsError::InvalidData(format!(
            "CZI 12-bit camera payload is too short: got {}, expected at least {required_bytes}",
            data.len()
        )));
    }
    let mut four_bits = vec![0u8; four_bits_len];

    // Read 4-bit groups MSB-first from the packed input.
    let mut bit_pos = 0usize;
    for nibble in four_bits.iter_mut() {
        let byte_index = bit_pos / 8;
        let in_byte_shift = 4 - (bit_pos % 8);
        *nibble = (data[byte_index] >> in_byte_shift) & 0x0f;
        bit_pos += 4;
    }

    // In-place nibble reordering (matches the Java reference loop).
    if four_bits_len > 1 {
        for index in 1..four_bits_len - 1 {
            if (index as isize - 3) % 6 == 0 {
                let middle = four_bits[index];
                let last = four_bits[index + 1];
                let first = four_bits[index - 1];
                four_bits[index + 1] = middle;
                four_bits[index] = first;
                four_bits[index - 1] = last;
            }
        }
    }

    // Reassemble 16-bit values from the nibble stream.
    let mut current_byte = 0usize;
    let mut index = 0usize;
    while index < four_bits_len && current_byte < decoded.len() {
        if index % 3 == 0 {
            decoded[current_byte] = four_bits[index];
            current_byte += 1;
            index += 1;
        } else {
            let hi = four_bits[index];
            index += 1;
            let lo = if index < four_bits_len {
                four_bits[index]
            } else {
                0
            };
            index += 1;
            decoded[current_byte] = (hi << 4) | lo;
            current_byte += 1;
        }
    }

    Ok(decoded)
}

/// Reverse the column order of 16-bit pixels, row by row.
/// Port of the column-reversal loop in ZeissCZIReader case 104.
fn reverse_columns_16bit(data: &mut [u8], width: usize, height: usize) {
    if width == 0 {
        return;
    }
    for row in 0..height {
        for col in 0..width / 2 {
            let left = row * width * 2 + col * 2;
            let right = row * width * 2 + (width - col - 1) * 2;
            if right + 1 >= data.len() {
                continue;
            }
            data.swap(left, right);
            data.swap(left + 1, right + 1);
        }
    }
}

fn read_czi_varint(data: &[u8], offset: &mut usize) -> Result<i32> {
    if *offset >= data.len() {
        return Err(BioFormatsError::InvalidData(
            "CZI ZSTD_1 truncated varint".into(),
        ));
    }
    let a = data[*offset];
    *offset += 1;
    if a & 0x80 == 0 {
        return Ok(a as i32);
    }

    if *offset >= data.len() {
        return Err(BioFormatsError::InvalidData(
            "CZI ZSTD_1 truncated varint".into(),
        ));
    }
    let b = data[*offset];
    *offset += 1;
    if b & 0x80 == 0 {
        return Ok(((b as i32) << 7) | ((a & 0x7f) as i32));
    }

    if *offset >= data.len() {
        return Err(BioFormatsError::InvalidData(
            "CZI ZSTD_1 truncated varint".into(),
        ));
    }
    let c = data[*offset];
    *offset += 1;
    Ok(((c as i8 as i32) << 14) | (((b & 0x7f) as i32) << 7) | ((a & 0x7f) as i32))
}

fn decompress_zstd_1(data: &[u8]) -> Result<Vec<u8>> {
    let mut offset = 0usize;
    let header_end = read_czi_varint(data, &mut offset)?;
    if header_end < 0 || header_end as usize > data.len() || (header_end as usize) < offset {
        return Err(BioFormatsError::InvalidData(
            "CZI ZSTD_1 invalid header size".into(),
        ));
    }
    let header_end = header_end as usize;

    let mut high_low_unpacking = false;
    while offset < header_end {
        let chunk_id = read_czi_varint(data, &mut offset)?;
        match chunk_id {
            1 => {
                if offset >= header_end {
                    return Err(BioFormatsError::InvalidData(
                        "CZI ZSTD_1 missing chunk payload".into(),
                    ));
                }
                high_low_unpacking = (data[offset] & 1) == 1;
                offset += 1;
            }
            _ => {
                return Err(BioFormatsError::InvalidData(format!(
                    "CZI ZSTD_1 invalid chunk ID {chunk_id}"
                )));
            }
        }
    }

    let decoded = crate::common::codec::zstd_decode_all(&data[header_end..])?;
    if !high_low_unpacking {
        return Ok(decoded);
    }
    let second_half = decoded.len() / 2;
    let mut out = vec![0; decoded.len()];
    for i in 0..decoded.len() {
        let half_offset = i / 2;
        out[i] = if i % 2 == 0 {
            decoded[half_offset]
        } else {
            decoded[second_half + half_offset]
        };
    }
    Ok(out)
}

// ---- reader ----------------------------------------------------------------

pub struct ZeissCziReader {
    channel_colors: Vec<Option<i32>>,
    base_metadata: Option<ImageMetadata>,
    timestamps: Vec<f64>,
    flattened_resolutions: bool,
    current_public_series: usize,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    entries: Vec<DirEntry>,
    meta_xml: String,
    packed_spp: u32,
    /// One series per extra-dimension combination (scene/acquisition/angle/
    /// mosaic/pixel-type). Each carries its own resolution list and selectors.
    series: Vec<CziSeries>,
    /// Distinct CZI pixel-type codes (per-pixel-type core split).
    pixel_types: Vec<i32>,
    /// Sub-dimension fold factors (rotations->Z, illuminations->C, phases->T).
    rotations: u32,
    illuminations: u32,
    phases: u32,
    /// True when "R" is the rotation axis folded into Z (vs. pyramid resolution).
    rotation_axis: bool,
    /// Bio-Formats-style maxResolution from dimension parsing.
    max_resolution: i32,
    /// Java `mosaics` / `prestitched` (see `CziParsed`).
    mosaics: i32,
    prestitched: bool,
    current_series: usize,
    current_resolution: usize,
}

impl ZeissCziReader {
    pub fn new() -> Self {
        ZeissCziReader {
            channel_colors: Vec::new(),
            base_metadata: None,
            timestamps: Vec::new(),
            flattened_resolutions: true,
            current_public_series: 0,
            path: None,
            meta: None,
            entries: Vec::new(),
            meta_xml: String::new(),
            packed_spp: 1,
            series: Vec::new(),
            pixel_types: Vec::new(),
            rotations: 1,
            illuminations: 1,
            phases: 1,
            rotation_axis: false,
            max_resolution: 0,
            mosaics: 1,
            prestitched: false,
            current_series: 0,
            current_resolution: 0,
        }
    }

    /// Resolution list for the active series.
    fn current_resolutions(&self) -> &[CziResolution] {
        self.series
            .get(self.current_series)
            .map(|s| s.resolutions.as_slice())
            .unwrap_or(&[])
    }

    fn matching_entries_at_resolution(
        &self,
        plane_index: u32,
        resolution_index: usize,
        logical_series: usize,
    ) -> Option<Vec<&DirEntry>> {
        let series = self.series.get(logical_series)?;
        // Java caches thumbReader.openBytes(0) when loading an attachment and
        // returns that same plane for every valid attachment plane index.
        if let Some((attachment_index, _, _)) = &series.attachment {
            let res = series.resolutions.get(resolution_index)?;
            let key = CziResolutionKey {
                r: res.r,
                scale_x: res.scale_x.max(1),
                scale_y: res.scale_y.max(1),
            };
            let entries: Vec<_> = self
                .entries
                .iter()
                .filter(|entry| {
                    entry.attachment_index == Some(*attachment_index)
                        && entry_in_series(
                            entry,
                            series.scene,
                            series.acquisition,
                            series.angle,
                            series.mosaic,
                        )
                        && resolution_key(entry, false) == key
                        && self.pixel_types.get(series.pixel_type_index) == Some(&entry.pixel_type)
                })
                .collect();
            let first_channel = entries.iter().map(|entry| entry.dim_start("C")).min()?;
            let entries: Vec<_> = entries
                .into_iter()
                .filter(|entry| entry.matches_plane(0, first_channel as u32, 0))
                .collect();
            return (!entries.is_empty()).then_some(entries);
        }
        let plane_meta = series
            .attachment
            .as_ref()
            .map(|v| &v.2)
            .or(self.base_metadata.as_ref())
            .or(self.meta.as_ref())?;
        let sc =
            (plane_meta.image_count / plane_meta.size_z.max(1) / plane_meta.size_t.max(1)).max(1);
        let z = (plane_index / sc) % plane_meta.size_z.max(1);
        let c = plane_index % sc;
        let t = plane_index / (sc * plane_meta.size_z.max(1));
        let res = series.resolutions.get(resolution_index)?;
        let r = res.r;
        let want_resolution_key = CziResolutionKey {
            r: res.r,
            scale_x: res.scale_x.max(1),
            scale_y: res.scale_y.max(1),
        };

        // Invert the modulo folding (ZeissCZIReader:2216-2223). The requested
        // expanded z/c/t decompose into the per-subblock coordinate plus the
        // rotation/illumination/phase sub-index. origZ = sizeZ / rotations etc.
        let meta = plane_meta;
        let orig_z = (meta.size_z / self.rotations.max(1)).max(1);
        let logical_channels = (meta.image_count / meta.size_z.max(1) / meta.size_t.max(1)).max(1);
        let orig_c = (logical_channels / self.illuminations.max(1)).max(1);
        let orig_t = (meta.size_t / self.phases.max(1)).max(1);
        let rotation = z / orig_z; // R.start when rotation_axis
        let z = z % orig_z;
        let illum = c / orig_c; // I.start
        let c = c % orig_c;
        let phase = t / orig_t; // H.start
        let t = t % orig_t;

        // Per-pixel-type core split: the logical channel of an entry is its "C"
        // start minus the pixel-type index (ZeissCZIReader:2152), so entries with
        // the active pixel type carry channels [ptype*sizeC .. ). We select by the
        // entry's pixel-type rank within the distinct list.
        let want_pt = self.pixel_types.get(series.pixel_type_index).copied();
        let multi_pt = self.pixel_types.len() > 1 && series.attachment.is_none();
        // Logical-channel offset for the per-pixel-type split (ZeissCZIReader:2152
        // `c = dimension.start - plane.pixelTypeIndex`): the requested channel `c`
        // corresponds to entry C-start `c + pixelTypeIndex`.
        let c_with_offset = c + if multi_pt {
            series.pixel_type_index as u32
        } else {
            0
        };

        // "R" selects rotation (rotation_axis) or pyramid resolution otherwise.
        let want_r = if self.rotation_axis {
            rotation as i32
        } else {
            r
        };
        let match_resolution = |e: &DirEntry| -> bool {
            if self.rotation_axis {
                if !e.has_dim("R") {
                    // Subblocks without an explicit R default to rotation 0.
                    want_r == 0
                } else {
                    e.dim_start("R") == want_r
                }
            } else {
                resolution_key(e, false) == want_resolution_key
            }
        };
        // Illumination ("I") and phase ("H") sub-index selectors. Subblocks lacking
        // the dimension default to sub-index 0.
        let match_sub = |e: &DirEntry, name: &str, want: u32| -> bool {
            if !e.has_dim(name) {
                want == 0
            } else {
                e.dim_start(name) as u32 == want
            }
        };

        let entries: Vec<_> = self
            .entries
            .iter()
            .filter(|e| {
                e.attachment_index == series.attachment.as_ref().map(|v| v.0)
                    && entry_in_series(e, series.scene, series.acquisition, series.angle, series.mosaic)
                    && match_resolution(e)
                    && (self.illuminations <= 1 || match_sub(e, "I", illum))
                    && (self.phases <= 1 || match_sub(e, "H", phase))
                    && e.matches_plane(z, c_with_offset, t)
                    && (!multi_pt || want_pt == Some(e.pixel_type))
                    && (series.attachment.is_none() || want_pt == Some(e.pixel_type))
                    // PALM: a series exposes only the subblock matching its stored
                    // tile size (ZeissCZIReader:1155-1172).
                    && series.palm_size.is_none_or(|(sx, sy)| {
                        e.dim_stored_size("X").max(0) as u32 == sx
                            && e.dim_stored_size("Y").max(0) as u32 == sy
                    })
            })
            .collect();
        (!entries.is_empty()).then_some(entries)
    }

    fn matching_entries(&self, plane_index: u32) -> Option<Vec<&DirEntry>> {
        self.matching_entries_at_resolution(
            plane_index,
            self.current_resolution,
            self.current_series,
        )
    }

    /// Apply the active series/resolution's X/Y size to the cached metadata.
    fn refresh_meta_dimensions(&mut self) {
        self.meta = self
            .series
            .get(self.current_series)
            .and_then(|series| series.attachment.as_ref().map(|v| v.2.clone()))
            .or_else(|| self.base_metadata.clone())
            .or_else(|| self.meta.clone());
        let (width, height, res_count) = {
            let resolutions = self.current_resolutions();
            let res_count = resolutions.len().max(1) as u32;
            let res = resolutions.get(self.current_resolution);
            (
                res.map(|r| r.width).unwrap_or(0),
                res.map(|r| r.height).unwrap_or(0),
                res_count,
            )
        };
        let is_attachment = self
            .series
            .get(self.current_series)
            .is_some_and(|series| series.attachment.is_some());
        let pixel_type = self
            .series
            .get(self.current_series)
            .and_then(|series| self.pixel_types.get(series.pixel_type_index))
            .and_then(|code| czi_pixel_type(*code).ok());
        if let Some(meta) = self.meta.as_mut() {
            meta.size_x = width;
            meta.size_y = height;
            if let Some((pixel_type, spp)) = pixel_type {
                let logical_channels =
                    (meta.image_count / meta.size_z.max(1) / meta.size_t.max(1)).max(1);
                self.packed_spp = spp;
                meta.pixel_type = pixel_type;
                meta.is_rgb = spp >= 3;
                meta.is_interleaved = meta.is_rgb;
                meta.size_c = logical_channels * if meta.is_rgb { spp } else { 1 };
                if !is_attachment {
                    meta.bits_per_pixel = parse_component_bit_count(&self.meta_xml)
                        .map(u16::from)
                        .unwrap_or((pixel_type.bytes_per_sample() * 8) as u16);
                }
                meta.series_metadata.insert(
                    "rgb_channel_count".into(),
                    MetadataValue::Int(if meta.is_rgb { spp as i64 } else { 1 }),
                );
                if meta.is_rgb {
                    meta.is_indexed = false;
                }
            }
            meta.resolution_count = if self.flattened_resolutions {
                1
            } else {
                res_count
            };
        }
    }

    fn read_subblock(path: &Path, entry: &DirEntry, pixel_bytes: usize) -> Result<Vec<u8>> {
        let (data_offset, data_size) = Self::subblock_data_range(path, entry)?;
        let mut compressed = vec![0u8; data_size as usize];
        if let Some(source) = &entry.source_bytes {
            let data = source
                .get(data_offset as usize..data_offset as usize + data_size as usize)
                .ok_or_else(|| {
                    BioFormatsError::Format("CZI embedded byte range is invalid".into())
                })?;
            compressed.copy_from_slice(data);
        } else {
            let mut f = InputFile::open(entry.source_path.as_deref().unwrap_or(path))
                .map_err(BioFormatsError::Io)?;
            f.seek(SeekFrom::Start(data_offset))
                .map_err(BioFormatsError::Io)?;
            f.read_exact(&mut compressed).map_err(BioFormatsError::Io)?;
        }

        // For compressed/downsampled tiles Java uses the stored (physical) X/Y
        // sizes to size the decoded buffer.
        let tile_w = entry.dim_stored_size("X").max(0) as usize;
        let tile_h = entry.dim_stored_size("Y").max(0) as usize;
        let max_bytes = tile_w
            .checked_mul(tile_h)
            .and_then(|n| n.checked_mul(pixel_bytes))
            .ok_or_else(|| BioFormatsError::Format("CZI tile byte count overflows".into()))?;
        if entry.compression == 0 {
            return Ok(compressed);
        }
        match decompress_subblock(&compressed, entry.compression, tile_w, tile_h, max_bytes) {
            Ok(decoded) => Ok(decoded),
            Err(_err) if entry.compression == 4 && compressed.len() == max_bytes => Ok(compressed),
            Err(_err) if entry.compression == 4 => Ok(vec![0; max_bytes]),
            Err(err) => Err(err),
        }
    }

    fn subblock_data_range(path: &Path, entry: &DirEntry) -> Result<(u64, u64)> {
        if let Some(offset) = entry.data_offset {
            let length = entry.data_size;
            let source_length = match &entry.source_bytes {
                Some(source) => source.len() as u64,
                None => crate::common::io::input_len(entry.source_path.as_deref().unwrap_or(path))?,
            };
            if length == 0
                || offset
                    .checked_add(length)
                    .is_none_or(|end| end > source_length)
            {
                return Err(BioFormatsError::Format(
                    "CZI source byte range is invalid".into(),
                ));
            }
            return Ok((offset, length));
        }
        if entry.file_position < 0 {
            return Err(BioFormatsError::Format(
                "CZI subblock has negative file position".into(),
            ));
        }
        let mut f = InputFile::open(entry.source_path.as_deref().unwrap_or(path))
            .map_err(BioFormatsError::Io)?;
        f.seek(SeekFrom::Start(entry.file_position as u64))
            .map_err(BioFormatsError::Io)?;
        let mut seg_hdr = vec![0u8; SEG_HEADER];
        f.read_exact(&mut seg_hdr).map_err(BioFormatsError::Io)?;

        let mut sb_hdr = vec![0u8; 16];
        f.read_exact(&mut sb_hdr).map_err(BioFormatsError::Io)?;
        let metadata_size = read_i32(&sb_hdr, 0).max(0) as u64;
        let data_size = read_u64(&sb_hdr, 8);

        let mut de_hdr = vec![0u8; 32];
        f.read_exact(&mut de_hdr).map_err(BioFormatsError::Io)?;
        let dim_count = read_i32(&de_hdr, 28).max(0) as u64;
        let dir_entry_len = 32u64 + 20u64 * dim_count;
        let padding = 256u64.saturating_sub(16 + dir_entry_len);
        let data_offset = (entry.file_position as u64)
            .checked_add(SEG_HEADER as u64)
            .and_then(|v| v.checked_add(16))
            .and_then(|v| v.checked_add(dir_entry_len))
            .and_then(|v| v.checked_add(padding))
            .and_then(|v| v.checked_add(metadata_size))
            .ok_or_else(|| BioFormatsError::Format("CZI subblock data offset overflows".into()))?;
        let file_len = f.len()?;
        if data_size == 0
            || data_offset
                .checked_add(data_size)
                .is_none_or(|end| end > file_len)
        {
            return Err(BioFormatsError::Format(
                "CZI subblock compressed byte range is invalid".into(),
            ));
        }
        Ok((data_offset, data_size))
    }

    // CZI compression code 4 may contain raw pixels or an empty replacement
    // block. Check the stored container before exposing an original file range.
    fn has_compressed_signature(path: &Path, entry: &DirEntry) -> Result<bool> {
        if let Some(valid) = entry.compressed_signature.get() {
            return Ok(*valid);
        }
        let (offset, len) = Self::subblock_data_range(path, entry)?;
        let valid = if let Some(bytes) = &entry.source_bytes {
            let mut reader = std::io::Cursor::new(bytes.as_slice());
            czi_compressed_signature(&mut reader, offset, len, entry.compression)?
        } else {
            let mut reader = BufReader::new(InputFile::open(
                entry.source_path.as_deref().unwrap_or(path),
            )?);
            czi_compressed_signature(&mut reader, offset, len, entry.compression)?
        };
        let _ = entry.compressed_signature.set(valid);
        Ok(valid)
    }

    fn compressed_codec_for_entry(entry: &DirEntry) -> Option<LossyCodec> {
        match entry.compression {
            1 => Some(LossyCodec::Jpeg {
                color_space: match czi_pixel_type(entry.pixel_type).ok().map(|(_, spp)| spp) {
                    Some(1) => JpegColorSpace::Gray,
                    Some(3..) => JpegColorSpace::Unknown,
                    _ => JpegColorSpace::Unknown,
                },
                subsampling: None,
            }),
            4 => Some(LossyCodec::JpegXr),
            _ => None,
        }
    }

    fn czi_unsupported_compression_reason(entries: &[&DirEntry]) -> String {
        let mut codes: Vec<i32> = entries.iter().map(|e| e.compression).collect();
        codes.sort_unstable();
        codes.dedup();
        format!(
            "CZI compressed extraction only supports clean single JPEG/JPEG-XR subblocks; found compression code(s) {:?}",
            codes
        )
    }
}

fn czi_compressed_signature<R: Read + Seek>(
    source: &mut R,
    start: u64,
    len: u64,
    compression: i32,
) -> Result<bool> {
    source.seek(SeekFrom::Start(start))?;
    if compression == 1 {
        if len < 4 {
            return Ok(false);
        }
        let mut soi = [0; 3];
        source.read_exact(&mut soi)?;
        return Ok(soi == [0xff, 0xd8, 0xff]);
    }
    if compression != 4 || len < 10 {
        return Ok(false);
    }
    // JPEG XR stores the WMPHOTO stream in a TIFF-like little-endian
    // container. Validate its directory and range without decoding pixels.
    let mut header = [0; 8];
    source.read_exact(&mut header)?;
    if &header[..4] != b"II\xbc\x01" {
        return Ok(false);
    }
    let directory = u64::from(u32::from_le_bytes(header[4..].try_into().unwrap()));
    if directory < 8 || directory + 2 > len {
        return Ok(false);
    }
    source.seek(SeekFrom::Start(start + directory))?;
    let mut count = [0; 2];
    source.read_exact(&mut count)?;
    let count = u16::from_le_bytes(count);
    if directory + 2 + u64::from(count) * 12 > len {
        return Ok(false);
    }
    let (mut offset, mut size) = (0, 0);
    for _ in 0..count {
        let mut field = [0; 12];
        source.read_exact(&mut field)?;
        let value = u64::from(u32::from_le_bytes(field[8..].try_into().unwrap()));
        match u16::from_le_bytes([field[0], field[1]]) {
            0xbcc0 => offset = value,
            0xbcc1 => size = value,
            _ => {}
        }
    }
    if size < 8 || offset + size > len {
        return Ok(false);
    }
    source.seek(SeekFrom::Start(start + offset))?;
    source.read_exact(&mut header)?;
    Ok(&header[..7] == b"WMPHOTO")
}

// Zeiss sometimes stores one extra column and one extra row. A linear
// truncation shifts each successive row left by one pixel.
fn czi_row_stride(width: u32, height: u32, pixel_bytes: usize, len: usize) -> Result<usize> {
    let (width, height) = (width as usize, height as usize);
    let padded = (width + 1)
        .checked_mul(height + 1)
        .and_then(|n| n.checked_mul(pixel_bytes))
        == Some(len);
    let stride = (width + usize::from(padded))
        .checked_mul(pixel_bytes)
        .filter(|pitch| pitch.checked_mul(height).is_some())
        .ok_or_else(|| BioFormatsError::Format("CZI tile byte count overflows".into()))?;
    Ok(stride)
}

impl Default for ZeissCziReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for ZeissCziReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("czi"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(b"ZISRAWFILE")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = path.file_stem().and_then(|v| v.to_str()).unwrap_or("");
        if stem.ends_with(')') {
            if let Some(open) = stem.rfind('(') {
                if stem[open + 1..stem.len() - 1].parse::<u32>().is_ok() {
                    let master = parent.join(format!("{}.czi", stem[..open].trim_end()));
                    if master.exists() && master != path {
                        return self.set_id(&master);
                    }
                }
            }
        }
        self.close()?;
        let mut parts = Vec::new();
        for entry in std::fs::read_dir(parent)
            .map_err(BioFormatsError::Io)?
            .flatten()
        {
            let file = entry.path();
            let Some(name) = file.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            if !file
                .extension()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.eq_ignore_ascii_case("czi"))
            {
                continue;
            }
            let Some(suffix) = name.strip_prefix(stem) else {
                continue;
            };
            let suffix = suffix.trim_start();
            if let Some(number) = suffix
                .strip_prefix('(')
                .and_then(|v| v.strip_suffix(')'))
                .and_then(|v| v.parse::<u32>().ok())
            {
                parts.push((number, file));
            }
        }
        parts.sort_by_key(|v| v.0);
        let mut files = vec![path.to_path_buf()];
        files.extend(parts.into_iter().map(|v| v.1));
        let mut meta_xml = String::new();
        let mut entries = Vec::new();
        let mut attachments = Vec::new();
        for file in files {
            let mut input = BufReader::new(InputFile::open(&file)?);
            let (xml, mut local, mut extra) =
                parse_czi_file(&mut input).map_err(BioFormatsError::Io)?;
            if meta_xml.is_empty() && !xml.is_empty() {
                meta_xml = xml;
            }
            for entry in &mut local {
                entry.source_path = Some(file.clone());
            }
            entries.append(&mut local);
            attachments.append(&mut extra);
        }
        let mut parsed = build_dimensions(meta_xml, entries).map_err(BioFormatsError::Io)?;
        let mut seen = std::collections::HashSet::new();
        for attachment in attachments {
            if attachment.name == "TimeStamps" {
                for bytes in attachment.data.get(8..).unwrap_or(&[]).as_chunks::<8>().0 {
                    self.timestamps.push(f64::from_le_bytes(*bytes));
                }
                continue;
            }
            if !seen.insert(attachment.name.clone()) {
                continue;
            }
            let source = std::sync::Arc::new(attachment.data);
            let (xml, mut local, _) = parse_czi_file(&mut std::io::Cursor::new(source.as_slice()))
                .map_err(BioFormatsError::Io)?;
            let child = build_dimensions(xml, local.clone()).map_err(BioFormatsError::Io)?;
            if child.z_count > 1 || child.t_count > 1 {
                continue;
            }
            let index = parsed.series.len();
            let mut series = child.series[0].clone();
            let pixel_index = parsed
                .pixel_types
                .iter()
                .position(|v| *v == child.pixel_types[0])
                .unwrap_or_else(|| {
                    parsed.pixel_types.push(child.pixel_types[0]);
                    parsed.pixel_types.len() - 1
                });
            series.pixel_type_index = pixel_index;
            series.resolutions.truncate(1);
            let meta = ImageMetadata {
                size_x: series.resolutions[0].width,
                size_y: series.resolutions[0].height,
                size_z: 1,
                size_t: 1,
                size_c: child.c_count * if child.spp >= 3 { child.spp } else { 1 },
                pixel_type: child.pixel_type,
                bits_per_pixel: parse_component_bit_count(&child.meta_xml)
                    .map(u16::from)
                    .unwrap_or((child.pixel_type.bytes_per_sample() * 8) as u16),
                image_count: child.c_count,
                is_rgb: child.spp >= 3,
                is_interleaved: child.spp >= 3,
                is_little_endian: true,
                dimension_order: DimensionOrder::XYCZT,
                resolution_count: 1,
                thumbnail: true,
                ..Default::default()
            };
            series.attachment = Some((
                index,
                if attachment.name == "Label" {
                    "label image"
                } else {
                    "macro image"
                }
                .into(),
                meta,
            ));
            for entry in &mut local {
                entry.source_bytes = Some(source.clone());
                entry.attachment_index = Some(index);
            }
            parsed.entries.append(&mut local);
            parsed.series.push(series);
        }

        let image_count = parsed.z_count * parsed.c_count * parsed.t_count;
        // Java reports the significant/valid bit depth (`<ComponentBitCount>`,
        // e.g. 12 for a 16-bit camera), falling back to the storage bit depth.
        let storage_bps = (parsed.pixel_type.bytes_per_sample() * 8) as u8;
        let bps = parse_component_bit_count(&parsed.meta_xml).unwrap_or(storage_bps);
        let is_rgb = parsed.spp >= 3;
        let czi_channels = build_czi_channels(&parsed.meta_xml);
        // Java decode12BitCamera flips the core endian flag after unpacking
        // camera-specific 12-bit payloads (compression 104/504).
        let camera_packed_12bit = parsed
            .entries
            .iter()
            .any(|entry| matches!(entry.compression, 104 | 504));
        let is_indexed = !is_rgb
            && czi_channels
                .first()
                .and_then(|channel| channel.color)
                .is_some();

        let mut series_metadata: HashMap<String, MetadataValue> = HashMap::new();
        series_metadata.insert(
            "czi_subblocks".into(),
            MetadataValue::Int(parsed.entries.len() as i64),
        );
        if parsed.palm {
            series_metadata.insert("czi_palm".into(), MetadataValue::Bool(true));
        }

        let first = parsed.series.first();
        let (init_w, init_h, init_res_count) = first
            .and_then(|s| {
                s.resolutions
                    .first()
                    .map(|r| (r.width, r.height, s.resolutions.len()))
            })
            .unwrap_or((0, 0, 1));

        self.meta = Some(ImageMetadata {
            size_x: init_w,
            size_y: init_h,
            size_z: parsed.z_count,
            size_c: parsed.c_count * if is_rgb { parsed.spp } else { 1 },
            size_t: parsed.t_count,
            pixel_type: parsed.pixel_type,
            bits_per_pixel: (bps).into(),
            image_count,
            dimension_order: DimensionOrder::XYCZT,
            is_rgb,
            is_interleaved: is_rgb,
            is_indexed,
            is_little_endian: !camera_packed_12bit,
            resolution_count: init_res_count as u32,
            thumbnail: false,
            false_color: true,
            series_metadata,
            lookup_table: None,
            modulo_z: parsed.modulo_z,
            modulo_c: parsed.modulo_c,
            modulo_t: parsed.modulo_t,
        });
        self.channel_colors = czi_channels.iter().map(|ch| ch.color).collect();
        self.packed_spp = parsed.spp.max(1);
        self.entries = parsed.entries;
        self.series = parsed.series;
        self.pixel_types = parsed.pixel_types;
        self.rotations = parsed.rotations.max(1) as u32;
        self.illuminations = parsed.illuminations.max(1) as u32;
        self.phases = parsed.phases.max(1) as u32;
        self.rotation_axis = parsed.rotation_axis;
        self.max_resolution = parsed.max_resolution;
        self.mosaics = parsed.mosaics;
        self.prestitched = parsed.prestitched;
        self.current_series = 0;
        self.current_resolution = 0;
        self.meta_xml = parsed.meta_xml;
        self.path = Some(path.to_path_buf());
        self.base_metadata = self.meta.clone();
        self.set_series(0)
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.base_metadata = None;
        self.timestamps.clear();
        self.channel_colors.clear();
        self.current_public_series = 0;
        self.meta = None;
        self.entries.clear();
        self.meta_xml.clear();
        self.packed_spp = 1;
        self.series.clear();
        self.pixel_types.clear();
        self.rotations = 1;
        self.illuminations = 1;
        self.phases = 1;
        self.rotation_axis = false;
        self.max_resolution = 0;
        self.current_series = 0;
        self.current_resolution = 0;
        Ok(())
    }

    fn series_count(&self) -> usize {
        if self.meta.is_none() {
            return 0;
        }
        if self.flattened_resolutions {
            self.series
                .iter()
                .map(|v| v.resolutions.len().max(1))
                .sum::<usize>()
                .max(1)
        } else {
            self.series.len().max(1)
        }
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.series_count() {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        self.current_public_series = s;
        self.current_series = s;
        self.current_resolution = 0;
        if self.flattened_resolutions {
            let mut offset = s;
            for (logical, series) in self.series.iter().enumerate() {
                let count = series.resolutions.len().max(1);
                if offset < count {
                    self.current_series = logical;
                    self.current_resolution = offset;
                    break;
                }
                offset -= count;
            }
        }
        self.refresh_meta_dimensions();
        Ok(())
    }
    fn series(&self) -> usize {
        self.current_public_series
    }
    fn has_flattened_resolutions(&self) -> bool {
        self.flattened_resolutions
    }
    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if self.path.is_some() {
            return Err(BioFormatsError::Format(
                "set_flattened_resolutions must be called before set_id".into(),
            ));
        }
        self.flattened_resolutions = flattened;
        Ok(())
    }
    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn lookup_table(&mut self, plane: u32) -> Result<Option<crate::LookupTable>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane));
        }
        if !meta.is_indexed {
            return Ok(None);
        }
        let max = match meta.pixel_type {
            PixelType::Uint8 | PixelType::Int8 => 255u32,
            PixelType::Uint16 | PixelType::Int16 => 65535,
            _ => return Ok(None),
        };
        // Plane order is XYCZT. Illumination repeats the original C axis.
        let count = (meta.size_c / self.illuminations.max(1)).max(1);
        let channel = (plane % count) as usize + self.series[self.current_series].pixel_type_index;
        let Some(Some(color)) = self.channel_colors.get(channel) else {
            return Ok(None);
        };
        let [red, green, blue, _] = color.to_be_bytes();
        let ramp = |value: u8| {
            (0..=max)
                .map(|i| (i * u32::from(value) / 255) as u16)
                .collect()
        };
        Ok(Some(crate::LookupTable {
            red: ramp(red),
            green: ramp(green),
            blue: ramp(blue),
        }))
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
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
        validate_region("CZI", meta.size_x, meta.size_y, x, y, w, h)?;
        let path = self
            .path
            .as_deref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let bps = meta.pixel_type.bytes_per_sample();
        let pixel_bytes = self.packed_spp as usize * bps;
        let len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(pixel_bytes))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| BioFormatsError::Format("CZI region byte count overflows".into()))?;
        let mut out = vec![czi_initial_plane_fill(meta, self.max_resolution); len];
        let res = &self.current_resolutions()[self.current_resolution];
        for entry in self.matching_entries(plane_index).unwrap_or_default() {
            let (tile_x, tile_y) = res.tile_origin(entry);
            let tile_w = i64::from(entry.dim_stored_size("X").max(0));
            let tile_h = i64::from(entry.dim_stored_size("Y").max(0));
            if tile_x >= i64::from(meta.size_x) || tile_y >= i64::from(meta.size_y) {
                return Err(BioFormatsError::Format(
                    "CZI tile bounds exceed output plane".into(),
                ));
            }
            let left = i64::from(x).max(tile_x);
            let top = i64::from(y).max(tile_y);
            let right = i64::from(x + w).min(tile_x + tile_w);
            let bottom = i64::from(y + h).min(tile_y + tile_h);
            if left >= right || top >= bottom {
                continue;
            }
            // Every value below is now inside the requested region, so the
            // differences and coordinates are non-negative.
            let (x, y) = (i64::from(x), i64::from(y));
            let tile = Self::read_subblock(path, entry, pixel_bytes)?;
            let tile_stride =
                czi_row_stride(tile_w as u32, tile_h as u32, pixel_bytes, tile.len())?;
            let copy_bytes = (right - left) as usize * pixel_bytes;
            let w = w as usize;
            let swap =
                czi_should_swap_bgr_to_rgb(meta, self.packed_spp as usize, entry.compression);
            for row in top..bottom {
                let src =
                    (row - tile_y) as usize * tile_stride + (left - tile_x) as usize * pixel_bytes;
                let dst = ((row - y) as usize * w + (left - x) as usize) * pixel_bytes;
                let output = &mut out[dst..dst + copy_bytes];
                let available = tile.len().saturating_sub(src).min(copy_bytes);
                if available > 0 {
                    output[..available].copy_from_slice(&tile[src..src + available]);
                }
                output[available..].fill(0);
                if swap {
                    swap_bgr_to_rgb(output, bps, self.packed_spp as usize);
                }
            }
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        crate::common::thumbnail::open_thumb_bytes(self, plane_index, None)
    }

    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        if self.flattened_resolutions && level != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(level));
        }
        let resolution_index = if self.flattened_resolutions {
            self.current_resolution
        } else {
            level as usize
        };

        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let Some(res) = self.current_resolutions().get(resolution_index) else {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!("CZI resolution level {level} is out of range"),
            });
        };
        let Some(entries) =
            self.matching_entries_at_resolution(plane_index, resolution_index, self.current_series)
        else {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "CZI plane has no source subblocks at requested resolution".into(),
            });
        };
        let Some(codec) = Self::compressed_codec_for_entry(entries[0]) else {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: Self::czi_unsupported_compression_reason(&entries),
            });
        };
        if entries
            .iter()
            .any(|entry| Self::compressed_codec_for_entry(entry) != Some(codec.clone()))
        {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: Self::czi_unsupported_compression_reason(&entries),
            });
        }

        let tile_width = entries[0].dim_stored_size("X").max(0) as u32;
        let tile_height = entries[0].dim_stored_size("Y").max(0) as u32;
        if tile_width == 0 || tile_height == 0 {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "CZI compressed subblock dimensions are zero".into(),
            });
        }
        if entries.iter().any(|entry| {
            entry.dim_stored_size("X").max(0) as u32 != tile_width
                || entry.dim_stored_size("Y").max(0) as u32 != tile_height
        }) {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "CZI compressed extraction requires a uniform subblock grid".into(),
            });
        }

        let tiles_across = u64::from(res.width).div_ceil(u64::from(tile_width));
        let tiles_down = u64::from(res.height).div_ceil(u64::from(tile_height));
        let mut occupied = std::collections::HashSet::with_capacity(entries.len());
        for entry in &entries {
            let (x, y) = res.tile_origin(entry);
            let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
                return Ok(CompressedExtractionSupport::NotSupported {
                    reason: "CZI compressed subblock starts before the level origin".into(),
                });
            };
            if x % tile_width != 0
                || y % tile_height != 0
                || x >= res.width
                || y >= res.height
                || !occupied.insert((x, y))
            {
                return Ok(CompressedExtractionSupport::NotSupported {
                    reason: "CZI compressed subblocks overlap or do not align to a regular grid"
                        .into(),
                });
            }
        }
        if occupied.len() as u64 != tiles_across * tiles_down {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "CZI compressed subblock grid is incomplete".into(),
            });
        }
        let path = self
            .path
            .as_deref()
            .ok_or(BioFormatsError::NotInitialized)?;
        for entry in entries {
            if !Self::has_compressed_signature(path, entry)? {
                return Ok(CompressedExtractionSupport::NotSupported {
                    reason: "CZI subblock does not contain the declared compressed payload".into(),
                });
            }
        }
        let mut constraints = Vec::new();
        if res.width % tile_width != 0 || res.height % tile_height != 0 {
            constraints.push(CompressedExtractionConstraint::EdgeTilesMayBePartial);
        }
        Ok(CompressedExtractionSupport::Supported(
            CompressedLevelInfo {
                plane_index,
                level,
                width: u64::from(res.width),
                height: u64::from(res.height),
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
        if self.flattened_resolutions && level != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(level));
        }
        let resolution_index = if self.flattened_resolutions {
            self.current_resolution
        } else {
            level as usize
        };

        if !mode_allowed(preferred_modes, CompressedTileMode::OriginalBytes) {
            return Err(BioFormatsError::UnsupportedFormat(
                "requested compressed tile modes are not available for CZI subblocks".into(),
            ));
        }
        let support = self.compressed_level_info(plane_index, level)?;
        let CompressedExtractionSupport::Supported(info) = support else {
            return Err(BioFormatsError::UnsupportedFormat(
                "CZI plane is not available as compressed source subblocks".into(),
            ));
        };
        if col >= info.tiles_across || row >= info.tiles_down {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let entries = self
            .matching_entries_at_resolution(plane_index, resolution_index, self.current_series)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        let res = self
            .current_resolutions()
            .get(resolution_index)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        for entry in entries {
            let (x, y) = res.tile_origin(entry);
            let (Ok(origin_x), Ok(origin_y)) = (u64::try_from(x), u64::try_from(y)) else {
                continue;
            };
            if origin_x / u64::from(info.tile_width) != col
                || origin_y / u64::from(info.tile_height) != row
            {
                continue;
            }
            if origin_x % u64::from(info.tile_width) != 0
                || origin_y % u64::from(info.tile_height) != 0
            {
                return Err(BioFormatsError::UnsupportedFormat(
                    "CZI compressed subblocks do not align to a regular tile grid".into(),
                ));
            }
            let (offset, length) = Self::subblock_data_range(path, entry)?;
            let width = info
                .tile_width
                .min((info.width - origin_x).try_into().unwrap_or(u32::MAX));
            let height = info
                .tile_height
                .min((info.height - origin_y).try_into().unwrap_or(u32::MAX));
            return Ok(CompressedTile {
                plane_index,
                level,
                col,
                row,
                origin_x,
                origin_y,
                width,
                height,
                nominal_tile_width: info.tile_width,
                nominal_tile_height: info.tile_height,
                codec: info.codec,
                mode: CompressedTileMode::OriginalBytes,
                bytes: if let Some(source) = &entry.source_bytes {
                    CompressedBytes::Owned(
                        source[offset as usize..offset as usize + length as usize].to_vec(),
                    )
                } else {
                    CompressedBytes::from_input_range(
                        entry.source_path.as_deref().unwrap_or(path),
                        offset,
                        length,
                    )?
                },
            });
        }

        Err(BioFormatsError::UnsupportedFormat(
            "CZI requested compressed tile is missing from the source subblocks".into(),
        ))
    }

    fn resolution_count(&self) -> usize {
        if self.flattened_resolutions {
            1
        } else {
            self.current_resolutions().len().max(1)
        }
    }

    fn set_resolution(&mut self, level: usize) -> Result<()> {
        if self.flattened_resolutions {
            return if level == 0 {
                Ok(())
            } else {
                Err(BioFormatsError::PlaneOutOfRange(level as u32))
            };
        }
        let count = self.current_resolutions().len();
        if level >= count {
            return Err(BioFormatsError::Format(format!(
                "CZI resolution level {} out of range (max {})",
                level,
                count.saturating_sub(1)
            )));
        }
        self.current_resolution = level;
        self.refresh_meta_dimensions();
        Ok(())
    }

    fn resolution(&self) -> usize {
        if self.flattened_resolutions {
            0
        } else {
            self.current_resolution
        }
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let base_meta = self.base_metadata.as_ref().or(self.meta.as_ref())?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_czi_xml(&self.meta_xml);
        let information = first_element_body(&self.meta_xml, "Information");
        let instrument_xml = information.and_then(|v| first_element_body(v, "Instrument"));
        let light_sources = instrument_xml
            .map(|v| element_blocks(v, "LightSource"))
            .unwrap_or_default();
        let filter_sets = instrument_xml
            .map(|v| element_blocks(v, "FilterSet"))
            .unwrap_or_default();
        if ome.instruments.is_empty()
            && (!light_sources.is_empty()
                || !filter_sets.is_empty()
                || instrument_xml.is_some_and(|v| find_start_tag(v, "Objective", 0).is_some()))
        {
            ome.instruments
                .push(crate::common::ome_metadata::OmeInstrument {
                    id: Some(crate::common::ome_metadata::create_lsid("Instrument", &[0])),
                    ..Default::default()
                });
        }
        if let Some(instrument) = ome.instruments.first_mut() {
            if let Some(scope) = instrument_xml {
                let objectives = element_blocks(scope, "Objective");
                if !objectives.is_empty() {
                    instrument.objectives.clear();
                    for block in objectives {
                        let manufacturer = first_element_body(block, "Manufacturer");
                        instrument
                            .objectives
                            .push(crate::common::ome_metadata::OmeObjective {
                                id: start_tag_slice(block, 0)
                                    .and_then(|v| xml_start_tag_attr(v, "Id")),
                                model: manufacturer.and_then(|v| child_value(v, "Model")),
                                manufacturer: manufacturer
                                    .and_then(|v| child_value(v, "Manufacturer")),
                                serial_number: manufacturer
                                    .and_then(|v| child_value(v, "SerialNumber")),
                                nominal_magnification: child_value(block, "NominalMagnification")
                                    .or_else(|| child_value(block, "Magnification"))
                                    .and_then(|v| v.parse().ok()),
                                lens_na: child_value(block, "LensNA").and_then(|v| v.parse().ok()),
                                correction: child_value(block, "Correction"),
                                immersion: child_value(block, "Immersion"),
                                working_distance: child_value(block, "WorkingDistance")
                                    .and_then(|v| v.parse().ok()),
                                ..Default::default()
                            });
                    }
                }
                for (filter, block) in instrument
                    .filters
                    .iter_mut()
                    .zip(element_blocks(scope, "Filter"))
                {
                    filter.id = start_tag_slice(block, 0).and_then(|v| xml_start_tag_attr(v, "Id"));
                    if let Some(manufacturer) = first_element_body(block, "Manufacturer") {
                        filter.model = child_value(manufacturer, "Model").or(filter.model.take());
                        filter.manufacturer = child_value(manufacturer, "Manufacturer");
                    }
                }
                for (dichroic, block) in instrument
                    .dichroics
                    .iter_mut()
                    .zip(element_blocks(scope, "Dichroic"))
                {
                    dichroic.id = start_tag_slice(block, 0)
                        .and_then(|v| xml_start_tag_attr(v, "Id"))
                        .map(|v| format!("Dichroic:{v}"));
                    if let Some(manufacturer) = first_element_body(block, "Manufacturer") {
                        dichroic.model =
                            child_value(manufacturer, "Model").or(dichroic.model.take());
                        dichroic.manufacturer = child_value(manufacturer, "Manufacturer");
                    }
                }
                if let Some(microscope) = first_element_body(scope, "Microscope") {
                    // translateInformation: setMicroscopeManufacturer/Model(
                    // getFirstNodeValue(manufacturerNode, ...)), null (not the
                    // Microscope Name) when there is no <Manufacturer>.
                    let manufacturer = first_element_body(microscope, "Manufacturer");
                    instrument.microscope_model =
                        manufacturer.and_then(|v| child_value(v, "Model"));
                    instrument.microscope_manufacturer =
                        manufacturer.and_then(|v| child_value(v, "Manufacturer"));
                    instrument.microscope_type = child_value(microscope, "Type");
                }
                for detector in &mut instrument.detectors {
                    for block in element_blocks(scope, "Detector") {
                        let Some(tag) = start_tag_slice(block, 0) else {
                            continue;
                        };
                        let Some(id) = xml_start_tag_attr(tag, "Id") else {
                            continue;
                        };
                        let id: String = id.chars().filter(|c| !c.is_whitespace()).collect();
                        let id = if id.starts_with("Detector:") {
                            id
                        } else {
                            format!("Detector:{id}")
                        };
                        if detector.id.as_deref() != Some(id.as_str()) {
                            continue;
                        }
                        if let Some(manufacturer) = first_element_body(block, "Manufacturer") {
                            detector.model =
                                child_value(manufacturer, "Model").or(detector.model.take());
                            detector.manufacturer = child_value(manufacturer, "Manufacturer");
                            detector.serial_number = child_value(manufacturer, "SerialNumber");
                            detector.lot_number = child_value(manufacturer, "LotNumber");
                        }
                        detector.zoom = child_value(block, "Zoom")
                            .and_then(|v| v.split(',').next()?.parse().ok());
                        detector.amplification_gain =
                            child_value(block, "AmplificationGain").and_then(|v| v.parse().ok());
                    }
                }
            }
            for (index, block) in light_sources.iter().enumerate() {
                let manufacturer = first_element_body(block, "Manufacturer");
                let name = start_tag_slice(block, 0).and_then(|v| xml_start_tag_attr(v, "Name"));
                let mut model = manufacturer.and_then(|v| child_value(v, "Model"));
                let kind = first_element_body(block, "LightSourceType").map(|body| {
                    // Java distinguishes an absent type from an existing empty
                    // element. Only absent type plus absent model infers by Name.
                    ["Laser", "Arc", "LightEmittingDiode", "Filament"]
                        .into_iter()
                        .find(|tag| find_start_tag(body, tag, 0).is_some())
                        .unwrap_or(body.trim())
                });
                let kind = if kind.is_none() && model.is_none() {
                    model = Some(name.unwrap_or_default());
                    Some(
                        if model
                            .as_deref()
                            .is_some_and(|value| value.starts_with("LED"))
                        {
                            "LightEmittingDiode"
                        } else {
                            "Laser"
                        },
                    )
                } else {
                    kind
                };
                let Some(kind @ ("Laser" | "Arc" | "LightEmittingDiode" | "Filament")) = kind
                else {
                    continue;
                };
                instrument
                    .light_sources
                    .push(crate::common::ome_metadata::OmeLightSource {
                        id: Some(crate::common::ome_metadata::create_lsid(
                            "LightSource",
                            &[0, index],
                        )),
                        model,
                        manufacturer: manufacturer.and_then(|v| child_value(v, "Manufacturer")),
                        serial_number: manufacturer.and_then(|v| child_value(v, "SerialNumber")),
                        lot_number: manufacturer.and_then(|v| child_value(v, "LotNumber")),
                        light_source_type: Some(kind.into()),
                        power: child_value(block, "Power").and_then(|v| v.parse().ok()),
                        ..Default::default()
                    });
            }
            for block in &filter_sets {
                let manufacturer = first_element_body(block, "Manufacturer");
                let mut set = crate::common::ome_metadata::OmeFilterSet {
                    id: start_tag_slice(block, 0).and_then(|v| xml_start_tag_attr(v, "Id")),
                    model: manufacturer.and_then(|v| child_value(v, "Model")),
                    manufacturer: manufacturer.and_then(|v| child_value(v, "Manufacturer")),
                    serial_number: manufacturer.and_then(|v| child_value(v, "SerialNumber")),
                    lot_number: manufacturer.and_then(|v| child_value(v, "LotNumber")),
                    ..Default::default()
                };
                for (tag, target) in [
                    ("ExcitationFilterRef", &mut set.excitation_filter_ids),
                    ("EmissionFilterRef", &mut set.emission_filter_ids),
                ] {
                    let mut pos = 0;
                    while let Some((start, _, after)) = find_start_tag(block, tag, pos) {
                        let value = child_value(&block[start..], tag)
                            .or_else(|| xml_start_tag_attr(start_tag_slice(block, start)?, "Id"));
                        if let Some(value) = value {
                            target.push(value);
                        }
                        pos = after;
                    }
                }
                set.dichroic_ref = child_value(block, "DichroicRef").or_else(|| {
                    find_start_tag(block, "DichroicRef", 0).and_then(|(start, _, _)| {
                        xml_start_tag_attr(start_tag_slice(block, start)?, "Id")
                    })
                });
                instrument.filter_sets.push(set);
            }
        }
        let hardware = first_element_body(&self.meta_xml, "HardwareSetting");
        let objective_changer =
            hardware.and_then(|body| first_element_body(body, "ObjectiveChanger"));
        let mut hardware_objective_index = None;
        if let Some(hardware) = hardware {
            if ome.instruments.is_empty() {
                ome.instruments
                    .push(crate::common::ome_metadata::OmeInstrument {
                        id: Some(crate::common::ome_metadata::create_lsid("Instrument", &[0])),
                        ..Default::default()
                    });
            }
            let instrument = &mut ome.instruments[0];
            if let Some(microscope) = find_start_tag(hardware, "Microscope", 0)
                .and_then(|(start, _, _)| start_tag_slice(hardware, start))
            {
                instrument.microscope_model =
                    Some(xml_start_tag_attr(microscope, "Name").unwrap_or_default());
            }
            if let Some(changer) = objective_changer {
                let objectives = element_blocks(changer, "Objective");
                let position = child_value(changer, "Position")
                    .and_then(|value| value.parse::<usize>().ok())
                    .and_then(|value| value.checked_sub(1));
                let settings_id = information
                    .and_then(|body| first_element_body(body, "Image"))
                    .and_then(|body| first_element_body(body, "ObjectiveSettings"))
                    .and_then(|body| {
                        find_start_tag(body, "ObjectiveRef", 0).and_then(|(start, _, _)| {
                            xml_start_tag_attr(start_tag_slice(body, start)?, "Id")
                        })
                    });
                for (index, block) in objectives.iter().enumerate() {
                    if instrument.objectives.len() <= index {
                        instrument.objectives.push(Default::default());
                    }
                    let objective = &mut instrument.objectives[index];
                    let tag = start_tag_slice(block, 0).unwrap_or("");
                    objective.id = Some(crate::common::ome_metadata::create_lsid(
                        "Objective",
                        &[0, index],
                    ));
                    objective.model = Some(xml_start_tag_attr(tag, "Model").unwrap_or_default());
                    objective.serial_number =
                        Some(xml_start_tag_attr(tag, "UniqueName").unwrap_or_default());
                    objective.immersion = Some(
                        child_value(block, "Immersions")
                            .filter(|value| {
                                [
                                    "Air",
                                    "Oil",
                                    "Water",
                                    "WaterDipping",
                                    "Multi",
                                    "Glycerol",
                                    "Other",
                                ]
                                .contains(&value.as_str())
                            })
                            .unwrap_or_else(|| "Other".into()),
                    );
                    objective.correction = Some("Other".into());
                    objective.nominal_magnification = child_value(block, "Magnification")
                        .and_then(|value| value.parse().ok())
                        .or(objective.nominal_magnification);
                    objective.lens_na = child_value(block, "NumericalAperture")
                        .and_then(|value| value.parse().ok())
                        .or(objective.lens_na);
                    objective.working_distance = child_value(block, "WorkingDistance")
                        .and_then(|value| value.parse().ok())
                        .or(objective.working_distance);
                    if position == Some(index) || (objectives.len() == 1 && settings_id.is_some()) {
                        hardware_objective_index = Some(index);
                    }
                }
            }
        }
        let template = ome.images.first().cloned().unwrap_or_default();
        ome.images.clear();
        let mut channels = build_czi_channels(&self.meta_xml);
        let channel_xml = information
            .and_then(|v| first_element_body(v, "Image"))
            .and_then(|v| first_element_body(v, "Dimensions"))
            .and_then(|v| first_element_body(v, "Channels"))
            .map(channel_blocks_in_channels)
            .unwrap_or_default();
        for (index, channel) in channels.iter_mut().enumerate() {
            if let Some(instrument) = ome.instruments.first() {
                if channel.detector_ref.as_deref().is_some_and(|id| {
                    !instrument
                        .detectors
                        .iter()
                        .any(|v| v.id.as_deref() == Some(id))
                }) {
                    channel.detector_ref = None;
                    channel.detector_settings_binning = None;
                }
            } else {
                channel.detector_ref = None;
                channel.detector_settings_binning = None;
            }
            if let Some(block) = channel_xml.get(index) {
                let light_id = find_start_tag(block, "LightSource", 0).and_then(|(start, _, _)| {
                    xml_start_tag_attr(start_tag_slice(block, start)?, "Id")
                });
                if let Some((light_id, intensity)) = light_id.zip(child_value(block, "Intensity")) {
                    if let Some(light_index) = light_sources.iter().position(|source| {
                        start_tag_slice(source, 0)
                            .and_then(|v| xml_start_tag_attr(v, "Id"))
                            .as_deref()
                            == Some(light_id.as_str())
                    }) {
                        let id = crate::common::ome_metadata::create_lsid(
                            "LightSource",
                            &[0, light_index],
                        );
                        if !ome.instruments.first().is_some_and(|instrument| {
                            instrument
                                .light_sources
                                .iter()
                                .any(|source| source.id.as_deref() == Some(id.as_str()))
                        }) {
                            continue;
                        }
                        channel.light_source_settings_id = Some(id);
                        let attenuation = intensity
                            .replace([' ', '%'], "")
                            .parse::<f64>()
                            .ok()
                            .map(|v| 1.0 - v / 100.0);
                        channel.light_source_settings_attenuation = attenuation
                            .filter(|v| *v > 1e-6 && 1.0 - *v > 1e-6)
                            .map(|v| v as f32 as f64);
                    }
                }
            }
        }
        // translateExperiment: Experiment > ExperimentBlocks > AcquisitionBlock
        // > MultiTrackSetup (getFirstNode is a descendant search).
        let tracks = first_element_body(&self.meta_xml, "Experiment")
            .and_then(|v| first_element_body(v, "ExperimentBlocks"))
            .and_then(|v| first_element_body(v, "AcquisitionBlock"))
            .and_then(|v| first_element_body(v, "MultiTrackSetup"))
            .map(|v| element_blocks(v, "Track"))
            .unwrap_or_default();
        let mut exposures = Vec::new();
        for (index, track) in tracks.iter().enumerate() {
            while channels.len() <= index {
                channels.push(Default::default());
            }
            let channel = first_element_body(track, "Channel");
            channels[index].detector_settings_gain = channel
                .and_then(|v| child_value(v, "EMGain"))
                .and_then(|v| v.parse().ok());
            exposures.push(
                channel
                    .and_then(|v| child_value(v, "ExposureTime"))
                    .and_then(|v| v.parse::<f64>().ok())
                    .map(|v| v / 1000.0),
            );
        }
        let filename = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|v| v.to_str())
            .unwrap_or("");
        let width = self.series_count().to_string().len();
        let image_xml = first_element_body(&self.meta_xml, "Information")
            .and_then(|v| first_element_body(v, "Image"));
        let acquired_date = image_xml.and_then(|v| child_value(v, "AcquisitionDateAndTime"));
        let acquisition_start = acquired_date.as_deref().and_then(czi_timestamp_seconds);
        // store.setImageAcquisitionDate(new Timestamp(acquiredDate), i): the
        // Timestamp re-prints the UTC instant as ISO 8601, with milliseconds
        // only when non-zero (".9017488Z" -> ".901").
        let acquired_date = acquired_date.map(|value| match acquisition_start {
            Some(seconds) => {
                let millis = (seconds * 1000.0).round() as i64;
                crate::common::date_tools::convert_date(
                    millis,
                    crate::common::date_tools::UNIX,
                    if millis % 1000 != 0 {
                        crate::common::date_tools::ISO8601_FORMAT_MS
                    } else {
                        crate::common::date_tools::ISO8601_FORMAT
                    },
                )
            }
            None => value,
        });
        // ZeissCZIReader.initFile ~1356-1363: Experimenter 0 from the
        // translateInformation <User> values; UserName falls back to the
        // <Document> UserName only when <User> has none.
        let user = information.and_then(|v| first_element_body(v, "User"));
        let document = information.and_then(|v| first_element_body(v, "Document"));
        let user_value = |name: &str| user.and_then(|v| child_value(v, name));
        let user_name = match user.and_then(|v| first_element_body(v, "UserName")) {
            Some(_) => user_value("UserName"),
            None => document.and_then(|v| child_value(v, "UserName")),
        };
        ome.experimenters = vec![crate::common::ome_metadata::OmeExperimenter {
            id: Some(crate::common::ome_metadata::create_lsid(
                "Experimenter",
                &[0],
            )),
            user_name,
            first_name: user_value("FirstName"),
            last_name: user_value("LastName"),
            email: user_value("Email"),
            institution: user_value("Institution"),
        }];
        let objective_settings = image_xml.and_then(|v| first_element_body(v, "ObjectiveSettings"));
        let scene_xml = image_xml
            .and_then(|v| first_element_body(v, "Dimensions"))
            .and_then(|v| first_element_body(v, "S"));
        let scenes = scene_xml
            .map(|v| element_blocks(v, "Scene"))
            .unwrap_or_default();
        // ZeissCZIReader.translateExperiment: positionsX/Y/Z are allocated with
        // core.size() entries only when an <Experiment> exists; TilesSetup
        // PositionGroup positions are in metres, RegionsSetup SingleTileRegion
        // positions in micrometres.
        let core_size: usize = self.series.iter().map(|s| s.resolutions.len().max(1)).sum();
        let mut positions_x: Option<Vec<Option<(f64, &str)>>> = None;
        let mut positions_y: Option<Vec<Option<(f64, &str)>>> = None;
        let mut positions_z: Option<Vec<Option<(f64, &str)>>> = None;
        if let Some(experiment) = first_element_body(&self.meta_xml, "Experiment") {
            let mut px: Vec<Option<(f64, &str)>> = vec![None; core_size];
            let mut py: Vec<Option<(f64, &str)>> = vec![None; core_size];
            let mut pz: Vec<Option<(f64, &str)>> = vec![None; core_size];
            let acquisition = first_element_body(experiment, "ExperimentBlocks")
                .and_then(|v| first_element_body(v, "AcquisitionBlock"));
            let tiles_setup = acquisition.and_then(|v| first_element_body(v, "TilesSetup"));
            // getGrandchildren(tilesSetup, "PositionGroup"): null unless a
            // <PositionGroups> element exists.
            let groups = tiles_setup
                .and_then(|v| first_element_body(v, "PositionGroups"))
                .map(|v| element_blocks(v, "PositionGroup"));
            if let Some(groups) = groups {
                for (i, group) in groups.iter().enumerate() {
                    let position = find_start_tag(group, "Position", 0)
                        .and_then(|(start, _, _)| start_tag_slice(group, start));
                    let tiles_x_value = first_element_body(group, "TilesX");
                    let tiles_y_value = first_element_body(group, "TilesY");
                    if let (Some(position), Some(tiles_x_value), Some(tiles_y_value)) =
                        (position, tiles_x_value, tiles_y_value)
                    {
                        if tiles_x_value.is_empty() || tiles_y_value.is_empty() {
                            continue;
                        }
                        let tiles_x = tiles_x_value.trim().parse::<usize>().ok();
                        let tiles_y = tiles_y_value.trim().parse::<usize>().ok();
                        // new Length(Double.valueOf(x), UNITS.METRE)
                        let attr = |name: &str| {
                            xml_start_tag_attr(position, name)
                                .and_then(|v| v.trim().parse::<f64>().ok())
                                .map(|v| (v, "m"))
                        };
                        let (x_pos, y_pos, z_pos) = (attr("X"), attr("Y"), attr("Z"));
                        let (tiles_x, tiles_y) = (tiles_x.unwrap_or(0), tiles_y.unwrap_or(0));
                        let num_tiles = tiles_x * tiles_y;
                        for tile in 0..num_tiles {
                            let mut index = i * tiles_x * tiles_y + tile;
                            if groups.len() == core_size {
                                index = i;
                            }
                            if index < px.len() {
                                px[index] = x_pos;
                                py[index] = y_pos;
                                pz[index] = z_pos;
                            }
                        }
                    }
                }
            } else if let Some((start, _, _)) =
                acquisition.and_then(|v| find_start_tag(v, "RegionsSetup", 0))
            {
                let acquisition = acquisition.unwrap_or_default();
                let activated = start_tag_slice(acquisition, start)
                    .and_then(|tag| xml_start_tag_attr(tag, "IsActivated"));
                let sample_holder = first_element_body(&acquisition[start..], "RegionsSetup")
                    .and_then(|v| first_element_body(v, "SampleHolder"));
                if let Some(sample_holder) = sample_holder
                    .filter(|_| !activated.is_some_and(|v| v.eq_ignore_ascii_case("false")))
                {
                    let mut position_index = 0usize;
                    for array in element_blocks(sample_holder, "SingleTileRegionArray") {
                        for region in element_blocks(array, "SingleTileRegion") {
                            // new Length(Double.valueOf(text), UNITS.MICROMETER)
                            let text = |name: &str| {
                                first_element_body(region, name)
                                    .and_then(|v| v.trim().parse::<f64>().ok())
                                    .map(|v| (v, "µm"))
                            };
                            if position_index < px.len() {
                                px[position_index] = text("X");
                                py[position_index] = text("Y");
                                pz[position_index] = text("Z");
                            }
                            position_index += 1;
                        }
                    }
                }
            }
            positions_x = Some(px);
            positions_y = Some(py);
            positions_z = Some(pz);
        }
        // ZeissCZIReader.translateInformation: scene <Position> (only into
        // empty slots) or, without one, <CenterPosition> when
        // mosaics <= 1 || prestitched; micrometres.
        if let (Some(px), Some(py), Some(pz)) = (
            positions_x.as_mut(),
            positions_y.as_mut(),
            positions_z.as_mut(),
        ) {
            let mut next_position = 0usize;
            for scene in &scenes {
                let mut positions = 0usize;
                let mut pos = 0usize;
                while let Some((start, _, after_open)) = find_start_tag(scene, "Position", pos) {
                    positions += 1;
                    pos = after_open;
                    let Some(position) = start_tag_slice(scene, start) else {
                        continue;
                    };
                    let attr = |name: &str| {
                        xml_start_tag_attr(position, name)
                            .and_then(|v| v.trim().parse::<f64>().ok())
                            .map(|v| (v, "µm"))
                    };
                    if next_position < px.len() && px[next_position].is_none() {
                        px[next_position] = attr("X");
                        py[next_position] = attr("Y");
                        pz[next_position] = attr("Z");
                        next_position += 1;
                    }
                }
                if positions == 0 && (self.mosaics <= 1 || self.prestitched) {
                    let center = first_element_body(scene, "CenterPosition");
                    if let Some(center) = center.filter(|_| next_position < px.len()) {
                        let pos: Vec<&str> = center.split(',').collect();
                        px[next_position] = pos
                            .first()
                            .and_then(|v| v.trim().parse::<f64>().ok())
                            .map(|v| (v, "µm"));
                        py[next_position] = pos
                            .get(1)
                            .and_then(|v| v.trim().parse::<f64>().ok())
                            .map(|v| (v, "µm"));
                    }
                    next_position += 1;
                }
            }
        }
        let z_step = czi_physical_size(&self.meta_xml, "Z");
        let mut position_index: isize = -1;
        // Image index of each logical series' full-resolution image, i.e.
        // Java's coreIndexToSeries(img) for the base core index `img`.
        let mut series_base_images = Vec::with_capacity(self.series.len());
        for (logical_series, series) in self.series.iter().enumerate() {
            let count = if self.flattened_resolutions {
                series.resolutions.len().max(1)
            } else {
                1
            };
            for resolution in 0..count {
                let mut meta = series
                    .attachment
                    .as_ref()
                    .map(|v| v.2.clone())
                    .unwrap_or_else(|| base_meta.clone());
                let logical_channels =
                    (meta.image_count / meta.size_z.max(1) / meta.size_t.max(1)).max(1);
                let spp = self
                    .pixel_types
                    .get(series.pixel_type_index)
                    .and_then(|code| czi_pixel_type(*code).ok())
                    .map(|(pixel_type, spp)| {
                        meta.pixel_type = pixel_type;
                        spp
                    })
                    .unwrap_or(1);
                meta.is_rgb = spp >= 3;
                meta.size_c = logical_channels * if meta.is_rgb { spp } else { 1 };
                meta.series_metadata.insert(
                    "rgb_channel_count".into(),
                    MetadataValue::Int(if meta.is_rgb { spp as i64 } else { 1 }),
                );

                if let Some(level) = series.resolutions.get(resolution) {
                    meta.size_x = level.width;
                    meta.size_y = level.height;
                }
                meta.resolution_count = if self.flattened_resolutions {
                    1
                } else {
                    series.resolutions.len().max(1) as u32
                };
                let image_index = ome.images.len();
                if resolution == 0 {
                    series_base_images.push(image_index);
                }
                if let Some((_, name, _)) = &series.attachment {
                    ome.images.push(crate::common::ome_metadata::OmeImage {
                        name: Some(name.clone()),
                        instrument_ref: (!ome.instruments.is_empty()).then_some(0),
                        acquisition_date: acquired_date.clone(),
                        // ZeissCZIReader.java:1385-1387
                        experimenter_ref: Some(crate::common::ome_metadata::create_lsid(
                            "Experimenter",
                            &[0],
                        )),
                        // translateScaling: an extra image (label/macro) is its
                        // own base resolution, so the unscaled size is stored.
                        physical_size_x: czi_physical_size(&self.meta_xml, "X"),
                        physical_size_y: czi_physical_size(&self.meta_xml, "Y"),
                        physical_size_z: czi_physical_size(&self.meta_xml, "Z"),
                        planes: czi_default_ome_planes(&meta),
                        ..Default::default()
                    });
                    let _ = ome.populate_pixels(&meta, image_index);
                    continue;
                }
                let mut image = template.clone();
                // Java: else if (planes.get(0).timestamp != null) { long timestamp =
                // (long) (planes.get(0).timestamp * 1000);
                // DateTools.convertDate(timestamp, DateTools.UNIX) }
                image.acquisition_date = acquired_date.clone().or_else(|| {
                    self.entries
                        .first()
                        .and_then(|v| v.timestamp)
                        .map(|timestamp| {
                            crate::common::date_tools::convert_date(
                                (timestamp * 1000.0) as i64,
                                crate::common::date_tools::UNIX,
                                crate::common::date_tools::ISO8601_FORMAT,
                            )
                        })
                });
                // ZeissCZIReader.java:1385-1387: setImageExperimenterRef(experimenterID, i)
                image.experimenter_ref = Some(crate::common::ome_metadata::create_lsid(
                    "Experimenter",
                    &[0],
                ));
                if let Some(settings) = objective_settings {
                    image.objective_settings_refractive_index =
                        child_value(settings, "RefractiveIndex").and_then(|v| v.parse().ok());
                    image.objective_settings_correction_collar =
                        child_value(settings, "CorrectionCollar").and_then(|v| v.parse().ok());
                    image.objective_settings_medium = child_value(settings, "Medium");
                }
                if let Some(objectives) = ome.instruments.first().map(|v| &v.objectives) {
                    let selected = objective_settings.and_then(|scope| {
                        find_start_tag(scope, "ObjectiveRef", 0).and_then(|(start, _, _)| {
                            xml_start_tag_attr(start_tag_slice(scope, start)?, "Id")
                        })
                    });
                    if let Some(id) = selected {
                        image.objective_ref = objectives
                            .iter()
                            .position(|v| v.id.as_deref() == Some(id.as_str()));
                    }
                    if image.objective_ref.is_none() && objectives.len() == 1 {
                        image.objective_ref = Some(0);
                    }
                    if let Some(index) = hardware_objective_index {
                        image.objective_ref = Some(index);
                    }
                }
                image.time_increment = image_xml
                    .and_then(|v| first_element_body(v, "Dimensions"))
                    .and_then(|v| first_element_body(v, "T"))
                    .and_then(|v| first_element_body(v, "Positions"))
                    .and_then(|v| first_element_body(v, "Interval"))
                    .and_then(|v| child_value(v, "Increment"))
                    .and_then(|v| v.parse().ok());

                image.name = Some(if self.flattened_resolutions {
                    format!("{filename} #{:0width$}", image_index + 1)
                } else if self.series.len() == 1 {
                    String::new()
                } else {
                    format!("Scene #{:0width$}", image_index + 1)
                });
                image.physical_size_x = czi_physical_size(&self.meta_xml, "X");
                image.physical_size_y = czi_physical_size(&self.meta_xml, "Y");
                image.physical_size_z = czi_physical_size(&self.meta_xml, "Z");
                if series.palm_size.is_none() {
                    if let (Some(base), Some(level)) = (
                        series.resolutions.first(),
                        series.resolutions.get(resolution),
                    ) {
                        if level.width > 0 {
                            image.physical_size_x = image
                                .physical_size_x
                                .map(|v| v * base.width as f64 / level.width as f64);
                        }
                        if level.height > 0 {
                            image.physical_size_y = image
                                .physical_size_y
                                .map(|v| v * base.height as f64 / level.height as f64);
                        }
                    }
                }
                if !channels.is_empty() {
                    image.channels = channels.clone();
                }
                image.channels.truncate(logical_channels as usize);
                if series.palm_size.is_some() {
                    if let (Some(first), Some(source)) =
                        (image.channels.first_mut(), channels.get(logical_series))
                    {
                        first.name = source.name.clone();
                    }
                }
                if meta.is_rgb {
                    for channel in &mut image.channels {
                        channel.color = None;
                        channel.samples_per_pixel = spp;
                    }
                }
                if !ome.instruments.is_empty() {
                    image.instrument_ref = Some(0);
                }
                image.planes = czi_default_ome_planes(&meta);
                let mut first_plane = true;
                let mut start_time = acquisition_start;
                for (plane_index, plane) in image.planes.iter_mut().enumerate() {
                    let Some(entries) = self.matching_entries_at_resolution(
                        plane_index as u32,
                        resolution,
                        logical_series,
                    ) else {
                        continue;
                    };
                    let Some(first) = entries.first() else {
                        continue;
                    };
                    if first_plane {
                        if !self.flattened_resolutions {
                            position_index = image_index as isize;
                        } else if resolution == 0 {
                            position_index += 1;
                        }
                        first_plane = false;
                    }
                    let slot = usize::try_from(position_index).ok();
                    let range_x = entries.iter().filter_map(|v| v.stage_x).fold(
                        None,
                        |range: Option<(f64, f64)>, v| {
                            Some(range.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))))
                        },
                    );
                    let range_y = entries.iter().filter_map(|v| v.stage_y).fold(
                        None,
                        |range: Option<(f64, f64)>, v| {
                            Some(range.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))))
                        },
                    );
                    // ZeissCZIReader.initFile ~1551-1631: the subblock stage
                    // range centre (stored back into positionsX/Y so every
                    // pyramid resolution shares it), else the XML-defined
                    // positionsX/Y[positionIndex], else the subblock column/row
                    // as a reference-frame position.
                    let x = if let Some((lo, hi)) = range_x {
                        let x = (lo + (hi - lo) / 2.0, "µm");
                        if let (Some(px), Some(slot)) = (positions_x.as_mut(), slot) {
                            if let Some(entry) = px.get_mut(slot) {
                                *entry = Some(x);
                            }
                        }
                        x
                    } else if let Some(p) = positions_x
                        .as_ref()
                        .zip(slot)
                        .and_then(|(px, slot)| px.get(slot).copied().flatten())
                    {
                        p
                    } else {
                        (first.dim_start("X") as f64, "reference frame")
                    };
                    plane.position_x = Some(x.0);
                    plane.position_x_unit = Some(x.1.into());

                    let y = if let Some((lo, hi)) = range_y {
                        let y = (lo + (hi - lo) / 2.0, "µm");
                        if let (Some(py), Some(slot)) = (positions_y.as_mut(), slot) {
                            if let Some(entry) = py.get_mut(slot) {
                                *entry = Some(y);
                            }
                        }
                        y
                    } else if let Some(p) = positions_y
                        .as_ref()
                        .zip(slot)
                        .and_then(|(py, slot)| py.get(slot).copied().flatten())
                    {
                        p
                    } else {
                        (first.dim_start("Y") as f64, "reference frame")
                    };
                    plane.position_y = Some(y.0);
                    plane.position_y_unit = Some(y.1.into());

                    let z = if let Some(stage_z) = first.stage_z {
                        Some((stage_z, "µm"))
                    } else if let Some((value, unit)) = positions_z
                        .as_ref()
                        .zip(slot)
                        .and_then(|(pz, slot)| pz.get(slot).copied().flatten())
                    {
                        let z_index = plane.the_z as f64;
                        match z_step {
                            // positionsZ.value(zStep.unit()) + zIndex * zStep
                            Some(step) => {
                                let value = if unit == "m" {
                                    value * 1_000_000.0
                                } else {
                                    value
                                };
                                Some((value + z_index * step, "µm"))
                            }
                            None => Some((value, unit)),
                        }
                    } else {
                        None
                    };
                    plane.position_z = z.map(|v| v.0);
                    plane.position_z_unit = z.map(|v| v.1.into());
                    if start_time.is_none() {
                        start_time = first.timestamp;
                    }
                    plane.delta_t = first
                        .timestamp
                        .zip(start_time)
                        .map(|(value, start)| value - start)
                        .or_else(|| {
                            self.timestamps
                                .get(if self.timestamps.len() == meta.image_count as usize {
                                    plane_index
                                } else {
                                    plane.the_t as usize
                                })
                                .copied()
                        });
                    plane.exposure_time = first
                        .exposure_time
                        .or_else(|| exposures.get(plane.the_c as usize).copied().flatten());
                    if plane_index == 0 {
                        image.stage_label = Some(crate::common::ome_metadata::OmeStageLabel {
                            name: Some(format!("Scene position #{image_index}")),
                            x: plane.position_x,
                            y: plane.position_y,
                            z: plane.position_z,
                            x_unit: plane.position_x_unit.clone(),
                            y_unit: plane.position_y_unit.clone(),
                            z_unit: plane.position_z_unit.clone(),
                        });
                    }
                }

                ome.images.push(image);
                // Deliberate difference: Java stores SignificantBits before
                // translateInformation reads ComponentBitCount, so it reports the
                // full pixel-type depth (16) for e.g. 12-bit data; the real
                // ComponentBitCount is kept here.
                let _ = ome.populate_pixels(&meta, image_index);
            }
        }

        // ZeissCZIReader.translateExperiment (RegionsSetup branch, taken only
        // when TilesSetup has no PositionGroups): sample-holder template shape
        // grid, well shape ids and tile-region field names.
        let mut plate_rows = 0i32;
        let mut plate_columns = 0i32;
        let mut plate_positions: Vec<String> = Vec::new();
        let mut field_names: Vec<String> = Vec::new();
        let acquisition = first_element_body(&self.meta_xml, "Experiment")
            .and_then(|v| first_element_body(v, "ExperimentBlocks"))
            .and_then(|v| first_element_body(v, "AcquisitionBlock"));
        if let Some(acquisition) = acquisition {
            let has_position_groups = first_element_body(acquisition, "TilesSetup")
                .is_some_and(|v| find_start_tag(v, "PositionGroups", 0).is_some());
            let regions_setup = (!has_position_groups)
                .then(|| find_start_tag(acquisition, "RegionsSetup", 0))
                .flatten();
            if let Some((start, _, _)) = regions_setup {
                let activated = start_tag_slice(acquisition, start)
                    .and_then(|tag| xml_start_tag_attr(tag, "IsActivated"));
                let sample_holder = first_element_body(&acquisition[start..], "RegionsSetup")
                    .and_then(|v| first_element_body(v, "SampleHolder"));
                if let Some(sample_holder) = sample_holder
                    .filter(|_| !activated.is_some_and(|v| v.eq_ignore_ascii_case("false")))
                {
                    if let Some(template) = first_element_body(sample_holder, "Template") {
                        // Java parses rows then columns in one try block.
                        if let Some(rows) = child_value(template, "ShapeRows") {
                            if let Ok(rows) = rows.parse() {
                                plate_rows = rows;
                                if let Some(Ok(columns)) =
                                    child_value(template, "ShapeColumns").map(|v| v.parse())
                                {
                                    plate_columns = columns;
                                }
                            }
                        } else if let Some(Ok(columns)) =
                            child_value(template, "ShapeColumns").map(|v| v.parse())
                        {
                            plate_columns = columns;
                        }
                        let mut wells = element_blocks(sample_holder, "SingleTileRegionArray");
                        if wells.is_empty() {
                            wells = element_blocks(sample_holder, "TileRegion");
                        }
                        for well in wells {
                            if let Some(value) = child_value(well, "TemplateShapeId") {
                                plate_positions.push(value);
                            }
                        }
                    }
                    for array in element_blocks(sample_holder, "SingleTileRegionArray") {
                        for region in element_blocks(array, "SingleTileRegion") {
                            field_names.push(
                                start_tag_slice(region, 0)
                                    .and_then(|tag| xml_start_tag_attr(tag, "Name"))
                                    .unwrap_or_default(),
                            );
                        }
                    }
                }
            }
        }
        // ZeissCZIReader.translateInformation: for plates, the scene shapes
        // replace the well ids and the scene names become the field names.
        if scene_xml.is_some() && !plate_positions.is_empty() {
            plate_positions.clear();
            field_names.clear();
            for scene in &scenes {
                let scene_name = start_tag_slice(scene, 0)
                    .and_then(|tag| xml_start_tag_attr(tag, "Name"))
                    .unwrap_or_default();
                for shape in element_blocks(scene, "Shape") {
                    let id = start_tag_slice(shape, 0)
                        .and_then(|tag| xml_start_tag_attr(tag, "Id"))
                        .unwrap_or_default();
                    if !plate_positions.contains(&id) {
                        plate_positions.push(id);
                    }
                    field_names.push(scene_name.clone());
                }
            }
        }
        // ZeissCZIReader.initFile:1297-1352: Plate/Well/WellSample.
        if plate_rows > 0 && plate_columns > 0 && !plate_positions.is_empty() {
            let mut plate = crate::common::ome_metadata::OmePlate {
                id: Some(crate::common::ome_metadata::create_lsid("Plate", &[0])),
                rows: plate_rows as u32,
                columns: plate_columns as u32,
                ..Default::default()
            };
            let fields_per_well = if field_names.is_empty() {
                1
            } else {
                field_names.len() / plate_positions.len()
            };
            let mut next_well = 0usize;
            let mut next_field = 0usize;
            for &image_index in &series_base_images {
                let Some(position) = plate_positions.get(next_well) else {
                    continue;
                };
                let index: Vec<&str> = position.split('-').collect();
                if index.len() != 2 {
                    continue;
                }
                let (Ok(row), Ok(column)) = (index[0].parse::<i32>(), index[1].parse::<i32>())
                else {
                    continue;
                };
                let (row, column) = (row - 1, column - 1);
                if row >= 0 && column >= 0 {
                    while plate.wells.len() <= next_well {
                        plate.wells.push(Default::default());
                    }
                    let well = &mut plate.wells[next_well];
                    well.id = Some(crate::common::ome_metadata::create_lsid(
                        "Well",
                        &[0, next_well],
                    ));
                    well.row = row as u32;
                    well.column = column as u32;
                    while well.well_samples.len() <= next_field {
                        well.well_samples.push(Default::default());
                    }
                    let sample = &mut well.well_samples[next_field];
                    sample.id = Some(crate::common::ome_metadata::create_lsid(
                        "WellSample",
                        &[0, next_well, next_field],
                    ));
                    sample.image_ref = Some(image_index);
                    sample.index = image_index as u32;
                    next_field += 1;
                    if next_field == fields_per_well {
                        next_field = 0;
                        next_well += 1;
                    }
                }
            }
            ome.plates.push(plate);
        }
        Some(ome)
    }
}

fn czi_default_ome_planes(meta: &ImageMetadata) -> Vec<crate::common::ome_metadata::OmePlane> {
    let size_z = meta.size_z.max(1) as usize;
    let size_t = meta.size_t.max(1) as usize;
    let size_c = (meta.image_count as usize / size_z / size_t).max(1);
    let mut planes = Vec::with_capacity(meta.image_count as usize);
    for plane in 0..meta.image_count as usize {
        let (the_z, the_c, the_t) =
            czi_zct_coords(meta.dimension_order, size_z, size_c, size_t, plane);
        planes.push(crate::common::ome_metadata::OmePlane {
            the_z,
            the_c,
            the_t,
            ..Default::default()
        });
    }
    planes
}

fn czi_zct_coords(
    order: DimensionOrder,
    size_z: usize,
    size_c: usize,
    size_t: usize,
    plane: usize,
) -> (u32, u32, u32) {
    let axes: &[char] = match order {
        DimensionOrder::XYZCT => &['Z', 'C', 'T'],
        DimensionOrder::XYZTC => &['Z', 'T', 'C'],
        DimensionOrder::XYCZT => &['C', 'Z', 'T'],
        DimensionOrder::XYCTZ => &['C', 'T', 'Z'],
        DimensionOrder::XYTCZ => &['T', 'C', 'Z'],
        DimensionOrder::XYTZC => &['T', 'Z', 'C'],
    };
    let mut rem = plane;
    let mut z = 0usize;
    let mut c = 0usize;
    let mut t = 0usize;
    // FormatTools.getZCTCoords: the first axis after XY varies fastest.
    for axis in axes.iter() {
        match axis {
            'Z' => {
                z = rem % size_z;
                rem /= size_z;
            }
            'C' => {
                c = rem % size_c;
                rem /= size_c;
            }
            'T' => {
                t = rem % size_t;
                rem /= size_t;
            }
            _ => {}
        }
    }
    (z as u32, c as u32, t as u32)
}

fn swap_bgr_to_rgb(buf: &mut [u8], bytes_per_sample: usize, samples_per_pixel: usize) {
    if samples_per_pixel < 3 || bytes_per_sample == 0 {
        return;
    }

    let pixel_bytes = bytes_per_sample * samples_per_pixel;
    for pixel in buf.chunks_exact_mut(pixel_bytes) {
        for i in 0..bytes_per_sample {
            pixel.swap(i, 2 * bytes_per_sample + i);
        }
    }
}

fn czi_initial_plane_fill(meta: &ImageMetadata, max_resolution: i32) -> u8 {
    if meta.is_rgb && max_resolution > 0 {
        0xff
    } else {
        0
    }
}

fn czi_should_swap_bgr_to_rgb(
    meta: &ImageMetadata,
    samples_per_pixel: usize,
    compression: i32,
) -> bool {
    meta.is_rgb && samples_per_pixel >= 3 && compression != 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    /// Minimal Experiment → ExperimentBlocks → AcquisitionBlock → MultiTrackSetup
    /// → TrackSetup → PalmSlider graph (ZeissCZIReader.checkPALM path) with a
    /// `true` PalmSlider, i.e. a file that checkPALM should flag as PALM.
    const PALM_EXPERIMENT_TRUE_XML: &str = "<Experiment><ExperimentBlocks>\
        <AcquisitionBlock><MultiTrackSetup><TrackSetup>\
        <PalmSlider>true</PalmSlider></TrackSetup></MultiTrackSetup>\
        </AcquisitionBlock></ExperimentBlocks></Experiment>";

    /// Same nested graph but with a `false` PalmSlider (not PALM).
    const PALM_EXPERIMENT_FALSE_XML: &str = "<Experiment><ExperimentBlocks>\
        <AcquisitionBlock><MultiTrackSetup><TrackSetup>\
        <PalmSlider>false</PalmSlider></TrackSetup></MultiTrackSetup>\
        </AcquisitionBlock></ExperimentBlocks></Experiment>";

    #[test]
    fn czi_track_exposure_comes_from_experiment_acquisition_block() {
        // translateExperiment reads MultiTrackSetup > Track > Channel >
        // ExposureTime (ms) under Experiment > ExperimentBlocks >
        // AcquisitionBlock; with no subblock ExposureTime tag every plane takes
        // its channel's value. Bio-Formats 9.0.0 on Plate1-Blue-A-25.czi.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/czi/Plate1-Blue-A-25.czi");
        if !path.exists() {
            eprintln!("SKIP {} (not downloaded)", path.display());
            return;
        }
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let planes = &ome.images[0].planes;
        for (plane, expected) in [(0, 0.31999999999874), (31, 0.015), (62, 0.04)] {
            let got = planes[plane].exposure_time.unwrap();
            assert!((got - expected).abs() < 1e-12, "plane {plane}: {got}");
        }
    }

    #[test]
    fn czi_12bit_camera_rejects_truncated_payload() {
        let err = decode_12bit_camera(&[0xab, 0xcd], 8).unwrap_err();
        assert!(
            err.to_string()
                .contains("12-bit camera payload is too short"),
            "unexpected error: {err}"
        );
    }

    fn put_i32(buf: &mut [u8], off: usize, value: i32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_i64(buf: &mut [u8], off: usize, value: i64) {
        buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(buf: &mut [u8], off: usize, value: u64) {
        buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn segment_header(name: &str, used_size: u64) -> Vec<u8> {
        let mut header = vec![0; SEG_HEADER];
        header[..name.len()].copy_from_slice(name.as_bytes());
        put_u64(&mut header, 16, used_size);
        put_u64(&mut header, 24, used_size);
        header
    }

    fn dimension_entry(name: &str, start: i32, size: i32) -> [u8; 20] {
        dimension_entry_stored(name, start, size, 0)
    }

    fn dimension_entry_stored(name: &str, start: i32, size: i32, stored_size: i32) -> [u8; 20] {
        let mut dim = [0; 20];
        dim[..name.len()].copy_from_slice(name.as_bytes());
        put_i32(&mut dim, 4, start);
        put_i32(&mut dim, 8, size);
        put_i32(&mut dim, 16, stored_size);
        dim
    }

    fn directory_entry(pixel_type: i32, file_position: i64, c: i32, x: i32, y: i32) -> Vec<u8> {
        directory_entry_dims(pixel_type, file_position, c, 0, 0, x, y, 0)
    }

    fn directory_entry_dims(
        pixel_type: i32,
        file_position: i64,
        c: i32,
        x_start: i32,
        y_start: i32,
        x_size: i32,
        y_size: i32,
        r: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i64(&mut entry, 6, file_position);
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 4);
        entry[32..52].copy_from_slice(&dimension_entry("X", x_start, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", y_start, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("C", c, 1));
        entry[92..112].copy_from_slice(&dimension_entry("R", r, 1));
        entry
    }

    /// Directory entry carrying X/Y tile placement plus one extra dimension
    /// (e.g. "M" mosaic, "B" acquisition, "V" angle) with the given start.
    /// Used to exercise mosaic stitching and the extra-dimension series split.
    fn directory_entry_extra(
        pixel_type: i32,
        x_start: i32,
        y_start: i32,
        x_size: i32,
        y_size: i32,
        extra_dim: &str,
        extra_start: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 5);
        entry[32..52].copy_from_slice(&dimension_entry("X", x_start, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", y_start, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("C", 0, 1));
        entry[92..112].copy_from_slice(&dimension_entry("R", 0, 1));
        entry[112..132].copy_from_slice(&dimension_entry(extra_dim, extra_start, 1));
        entry
    }

    /// Directory entry carrying an explicit scene ("S") dimension, used to test
    /// the multi-series scene split (one series per S position).
    fn directory_entry_scene(
        pixel_type: i32,
        file_position: i64,
        scene: i32,
        x_size: i32,
        y_size: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i64(&mut entry, 6, file_position);
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 5);
        entry[32..52].copy_from_slice(&dimension_entry("X", 0, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", 0, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("C", 0, 1));
        entry[92..112].copy_from_slice(&dimension_entry("R", 0, 1));
        entry[112..132].copy_from_slice(&dimension_entry("S", scene, 1));
        entry
    }

    /// Directory entry carrying both a scene ("S") and a Z dimension, used to
    /// exercise the mosaic image-fusion series rebalancing
    /// (ZeissCZIReader:941-960).
    fn directory_entry_scene_z(
        pixel_type: i32,
        scene: i32,
        z: i32,
        x_size: i32,
        y_size: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 5);
        entry[32..52].copy_from_slice(&dimension_entry("X", 0, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", 0, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("Z", z, 1));
        entry[92..112].copy_from_slice(&dimension_entry("R", 0, 1));
        entry[112..132].copy_from_slice(&dimension_entry("S", scene, 1));
        entry
    }

    fn directory_entry_zc_dims(
        pixel_type: i32,
        file_position: i64,
        z: i32,
        c: i32,
        x_size: i32,
        y_size: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i64(&mut entry, 6, file_position);
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 5);
        entry[32..52].copy_from_slice(&dimension_entry("X", 0, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", 0, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("Z", z, 1));
        entry[92..112].copy_from_slice(&dimension_entry("C", c, 1));
        entry[112..132].copy_from_slice(&dimension_entry("R", 0, 1));
        entry
    }

    fn directory_entry_stored_xy(
        pixel_type: i32,
        compression: i32,
        x_start: i32,
        y_start: i32,
        x_size: i32,
        y_size: i32,
        x_stored: i32,
        y_stored: i32,
        r: i32,
    ) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, pixel_type);
        put_i32(&mut entry, 18, compression);
        put_i32(&mut entry, 28, 4);
        entry[32..52].copy_from_slice(&dimension_entry_stored("X", x_start, x_size, x_stored));
        entry[52..72].copy_from_slice(&dimension_entry_stored("Y", y_start, y_size, y_stored));
        entry[72..92].copy_from_slice(&dimension_entry("C", 0, 1));
        entry[92..112].copy_from_slice(&dimension_entry("R", r, 1));
        entry
    }

    fn with_compression(mut entry: Vec<u8>, compression: i32) -> Vec<u8> {
        put_i32(&mut entry, 18, compression);
        entry
    }

    fn write_synthetic_bgr_czi(name: &str, pixel_type: i32, planes: &[Vec<u8>]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bioformats_czi_{name}_{}_{}.czi",
            std::process::id(),
            planes.len()
        ));
        let width = 2;
        let height = 1;
        let file_header_size = SEG_HEADER + 80;
        let dir_size = SEG_HEADER + 128 + planes.len() * 256;
        // Java-correct subblock layout: the fixed body (from body_start) is 256
        // bytes total, which includes the 16-byte size header. Pixel data follows.
        let subblock_size = |plane: &Vec<u8>| SEG_HEADER + 256 + plane.len();
        let dir_pos = file_header_size as u64;
        let mut subblock_pos = (file_header_size + dir_size) as u64;

        let mut data = Vec::new();
        data.extend_from_slice(&segment_header("ZISRAWFILE", file_header_size as u64));
        let mut file_header = vec![0; 80];
        put_u64(&mut file_header, 36, dir_pos);
        data.extend_from_slice(&file_header);

        data.extend_from_slice(&segment_header("ZISRAWDIRECTORY", dir_size as u64));
        let mut dir_header = vec![0; 128];
        put_i32(&mut dir_header, 0, planes.len() as i32);
        data.extend_from_slice(&dir_header);
        let mut entries = Vec::new();
        for (c, plane) in planes.iter().enumerate() {
            entries.push(directory_entry(
                pixel_type,
                subblock_pos as i64,
                c as i32,
                width,
                height,
            ));
            subblock_pos += subblock_size(plane) as u64;
        }
        for entry in &entries {
            data.extend_from_slice(entry);
        }

        for (_entry, plane) in entries.iter().zip(planes) {
            let used_size = (SEG_HEADER + 256 + plane.len()) as u64;
            data.extend_from_slice(&segment_header("ZISRAWSUBBLOCK", used_size));
            // 256-byte fixed body: 16-byte size header followed by 240 reserved bytes.
            let mut subblock_body = vec![0; 256];
            put_u64(&mut subblock_body, 8, plane.len() as u64);
            data.extend_from_slice(&subblock_body);
            data.extend_from_slice(plane);
        }

        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&data).unwrap();
        path
    }

    fn write_synthetic_czi_entries(
        name: &str,
        entries_and_pixels: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bioformats_czi_{name}_{}_{}.czi",
            std::process::id(),
            entries_and_pixels.len()
        ));
        let file_header_size = SEG_HEADER + 80;
        let dir_size = SEG_HEADER + 128 + entries_and_pixels.len() * 256;
        let dir_pos = file_header_size as u64;
        let mut subblock_pos = (file_header_size + dir_size) as u64;
        let mut entries = Vec::new();

        for (mut entry, pixels) in entries_and_pixels {
            put_i64(&mut entry, 6, subblock_pos as i64);
            subblock_pos += (SEG_HEADER + 256 + pixels.len()) as u64;
            entries.push((entry, pixels));
        }

        let mut data = Vec::new();
        data.extend_from_slice(&segment_header("ZISRAWFILE", file_header_size as u64));
        let mut file_header = vec![0; 80];
        put_u64(&mut file_header, 36, dir_pos);
        data.extend_from_slice(&file_header);

        data.extend_from_slice(&segment_header("ZISRAWDIRECTORY", dir_size as u64));
        let mut dir_header = vec![0; 128];
        put_i32(&mut dir_header, 0, entries.len() as i32);
        data.extend_from_slice(&dir_header);
        for (entry, _) in &entries {
            data.extend_from_slice(entry);
        }

        for (_entry, pixels) in &entries {
            let used_size = (SEG_HEADER + 256 + pixels.len()) as u64;
            data.extend_from_slice(&segment_header("ZISRAWSUBBLOCK", used_size));
            // 256-byte fixed body: 16-byte size header followed by 240 reserved bytes.
            let mut subblock_body = vec![0; 256];
            put_u64(&mut subblock_body, 8, pixels.len() as u64);
            data.extend_from_slice(&subblock_body);
            data.extend_from_slice(pixels);
        }

        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&data).unwrap();
        path
    }

    /// Like `write_synthetic_czi_entries` but also writes a metadata (ZISRAWMETADATA)
    /// segment carrying `xml`, wiring its file-header offset so `set_id` parses it.
    /// Used to exercise XML-guided behavior (PALM detection, modulo labels).
    fn write_synthetic_czi_with_xml(
        name: &str,
        entries_and_pixels: Vec<(Vec<u8>, Vec<u8>)>,
        xml: &str,
    ) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "bioformats_czi_{name}_{}_{}.czi",
            std::process::id(),
            entries_and_pixels.len()
        ));
        let file_header_size = SEG_HEADER + 80;
        let dir_size = SEG_HEADER + 128 + entries_and_pixels.len() * 256;
        let xml_bytes = xml.as_bytes();
        // Metadata segment: header + 256-byte body header (xml_size at off 0) + xml.
        let meta_size = SEG_HEADER + 256 + xml_bytes.len();
        let dir_pos = file_header_size as u64;
        let meta_pos = (file_header_size + dir_size) as u64;
        let mut subblock_pos = (file_header_size + dir_size + meta_size) as u64;
        let mut entries = Vec::new();

        for (mut entry, pixels) in entries_and_pixels {
            put_i64(&mut entry, 6, subblock_pos as i64);
            subblock_pos += (SEG_HEADER + 256 + pixels.len()) as u64;
            entries.push((entry, pixels));
        }

        let mut data = Vec::new();
        data.extend_from_slice(&segment_header("ZISRAWFILE", file_header_size as u64));
        let mut file_header = vec![0; 80];
        put_u64(&mut file_header, 36, dir_pos);
        put_u64(&mut file_header, 44, meta_pos);
        data.extend_from_slice(&file_header);

        data.extend_from_slice(&segment_header("ZISRAWDIRECTORY", dir_size as u64));
        let mut dir_header = vec![0; 128];
        put_i32(&mut dir_header, 0, entries.len() as i32);
        data.extend_from_slice(&dir_header);
        for (entry, _) in &entries {
            data.extend_from_slice(entry);
        }

        // Metadata segment.
        data.extend_from_slice(&segment_header("ZISRAWMETADATA", meta_size as u64));
        let mut meta_body = vec![0; 256];
        put_i32(&mut meta_body, 0, xml_bytes.len() as i32);
        data.extend_from_slice(&meta_body);
        data.extend_from_slice(xml_bytes);

        for (_entry, pixels) in &entries {
            let used_size = (SEG_HEADER + 256 + pixels.len()) as u64;
            data.extend_from_slice(&segment_header("ZISRAWSUBBLOCK", used_size));
            let mut subblock_body = vec![0; 256];
            put_u64(&mut subblock_body, 8, pixels.len() as u64);
            data.extend_from_slice(&subblock_body);
            data.extend_from_slice(pixels);
        }

        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&data).unwrap();
        path
    }

    #[test]
    fn czi_varint_matches_java_encoding() {
        let mut offset = 0;
        assert_eq!(read_czi_varint(&[0x7f], &mut offset).unwrap(), 0x7f);
        assert_eq!(offset, 1);

        let mut offset = 0;
        assert_eq!(read_czi_varint(&[0x80, 0x01], &mut offset).unwrap(), 0x80);
        assert_eq!(offset, 2);

        let mut offset = 0;
        assert_eq!(
            read_czi_varint(&[0x80, 0x80, 0x01], &mut offset).unwrap(),
            0x4000
        );
        assert_eq!(offset, 3);

        let mut offset = 0;
        assert_eq!(
            read_czi_varint(&[0x80, 0x80, 0x80], &mut offset).unwrap(),
            -0x200000
        );
        assert_eq!(offset, 3);
    }

    #[test]
    fn czi_zstd_1_plain_payload() {
        let payload = crate::common::codec::zstd_encode_all(b"\x11\x22\x33\x44", 0).unwrap();
        let mut wrapped = vec![3, 1, 0];
        wrapped.extend_from_slice(&payload);
        assert_eq!(
            decompress_zstd_1(&wrapped).unwrap(),
            vec![0x11, 0x22, 0x33, 0x44]
        );
    }

    #[test]
    fn czi_zstd_1_high_low_unpacking() {
        let payload = crate::common::codec::zstd_encode_all(b"\x11\x33\x22\x44", 0).unwrap();
        let mut wrapped = vec![3, 1, 1];
        wrapped.extend_from_slice(&payload);
        assert_eq!(
            decompress_zstd_1(&wrapped).unwrap(),
            vec![0x11, 0x22, 0x33, 0x44]
        );
    }

    #[test]
    fn czi_zstd_1_high_low_odd_length_matches_java_unpacking() {
        let payload = crate::common::codec::zstd_encode_all(b"\x11\x22\x33", 0).unwrap();
        let mut wrapped = vec![3, 1, 1];
        wrapped.extend_from_slice(&payload);
        assert_eq!(decompress_zstd_1(&wrapped).unwrap(), vec![0x11, 0x22, 0x22]);
    }

    #[test]
    fn czi_directory_rejects_truncated_declared_entry() {
        let mut entry = directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0);
        entry.truncate(40);

        let err = parse_directory_entries(&entry, 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("directory entry 0 is truncated"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn czi_bgr24_keeps_logical_channels_separate_from_packed_samples() {
        let planes = vec![vec![1, 2, 3, 4, 5, 6], vec![7, 8, 9, 10, 11, 12]];
        let path = write_synthetic_bgr_czi("bgr24_logical_c", 3, &planes);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_c, 6);
        assert_eq!(meta.image_count, 2);
        assert!(meta.is_rgb);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 2, 1, 6, 5, 4]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![9, 8, 7, 12, 11, 10]);
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(),
            vec![12, 11, 10]
        );

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_gray_channel_color_sets_indexed_not_interleaved_like_java() {
        let entries = vec![(directory_entry(0, 0, 0, 2, 1), vec![1, 2])];
        let xml = r#"<Metadata>
          <Information><Image><Dimensions><Channels>
            <Channel><Color>#00ff00</Color></Channel>
          </Channels></Dimensions></Image></Information>
        </Metadata>"#;
        let path = write_synthetic_czi_with_xml("gray_indexed", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert!(!meta.is_rgb);
        assert!(!meta.is_interleaved);
        assert!(meta.is_indexed);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].channels[0].color, Some(0x00ff00ff));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_display_settings_dye_wavelengths_override_dimensions_like_java() {
        let xml = r#"<Metadata>
          <Information><Image><Dimensions><Channels>
            <Channel Name="Raw">
              <EmissionWavelength>500</EmissionWavelength>
              <ExcitationWavelength>400</ExcitationWavelength>
            </Channel>
          </Channels></Dimensions></Image></Information>
          <DisplaySetting><Channels>
            <Channel Name="Display">
              <DyeMaxEmission>520</DyeMaxEmission>
              <DyeMaxExcitation>488</DyeMaxExcitation>
              <OriginalColor>#ff00ff00</OriginalColor>
            </Channel>
          </Channels></DisplaySetting>
        </Metadata>"#;

        let channels = build_czi_channels(xml);
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name.as_deref(), Some("Display"));
        assert_eq!(channels[0].emission_wavelength, Some(520.0));
        assert_eq!(channels[0].excitation_wavelength, Some(488.0));
        assert_eq!(channels[0].color, Some(0x00ff00ff));
    }

    #[test]
    fn czi_channels_ignore_experiment_dimensions_like_java() {
        let xml = r#"<Metadata>
          <Experiment><Dimensions><Channels>
            <Channel Name="Experiment setup">
              <EmissionWavelength>700</EmissionWavelength>
            </Channel>
          </Channels></Dimensions></Experiment>
          <Information><Image><Dimensions><Channels>
            <Channel Name="Image channel">
              <EmissionWavelength>510</EmissionWavelength>
            </Channel>
          </Channels></Dimensions></Image></Information>
        </Metadata>"#;

        let channels = build_czi_channels(xml);
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name.as_deref(), Some("Image channel"));
        assert_eq!(channels[0].emission_wavelength, Some(510.0));
    }

    #[test]
    fn czi_display_settings_all_blocks_overlay_positionally_like_java() {
        let xml = r#"<Metadata>
          <Information><Image><Dimensions><Channels>
            <Channel Name="Raw"><EmissionWavelength>500</EmissionWavelength></Channel>
          </Channels></Dimensions></Image></Information>
          <DisplaySetting><Channels>
            <Channel Name="First"><DyeMaxEmission>520</DyeMaxEmission></Channel>
          </Channels></DisplaySetting>
          <DisplaySetting><Channels>
            <Channel Name="Second"><DyeMaxExcitation>488</DyeMaxExcitation></Channel>
          </Channels></DisplaySetting>
        </Metadata>"#;

        let channels = build_czi_channels(xml);
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name.as_deref(), Some("Second"));
        assert_eq!(channels[0].emission_wavelength, Some(520.0));
        assert_eq!(channels[0].excitation_wavelength, Some(488.0));
    }

    #[test]
    fn czi_numbered_parts_without_directory_route_planes_to_their_source_files() {
        let dir = std::env::temp_dir().join(format!("bf_czi_parts_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let master = dir.join("scan.czi");
        let part = dir.join("scan (1).czi");
        let first = write_synthetic_czi_entries(
            "master_part",
            vec![(directory_entry_zc_dims(0, 0, 0, 0, 2, 1), vec![7, 8])],
        );
        fs::copy(&first, &master).unwrap();
        let second = write_synthetic_czi_entries(
            "second_part",
            vec![(directory_entry_zc_dims(0, 0, 1, 0, 2, 1), vec![9, 10])],
        );
        let mut bytes = fs::read(&second).unwrap();
        let position = read_i64(&bytes, SEG_HEADER + 80 + SEG_HEADER + 128 + 6) as usize;
        let embedded = directory_entry_zc_dims(0, position as i64, 1, 0, 2, 1);
        bytes[position + SEG_HEADER + 16..position + SEG_HEADER + 16 + 132]
            .copy_from_slice(&embedded[..132]);
        put_u64(&mut bytes, SEG_HEADER + 36, 0); // only segment records identify the second file's plane
        fs::write(&part, bytes).unwrap();
        let mut reader = ZeissCziReader::new();
        reader.set_id(&part).unwrap(); // numbered entry point must resolve the master
        assert_eq!(reader.path.as_deref(), Some(master.as_path()));
        assert_eq!(reader.metadata().size_z, 2);
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7, 8]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![9, 10]);
        assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(), vec![10]);
        fs::remove_file(first).unwrap();
        fs::remove_file(second).unwrap();
        reader.close().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn czi_thumbnail_resamples_full_plane_like_java() {
        let bytes: Vec<u8> = (0..64).flat_map(|_| 0..=255u8).collect();
        let path = write_synthetic_czi_entries(
            "thumbnail_resample",
            vec![(directory_entry(0, 0, 0, 256, 64), bytes)],
        );
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        let thumb = reader.open_thumb_bytes(0).unwrap();
        assert_eq!(thumb.len(), 128 * 32);
        // Upstream FormatTools/AWTImageTools oracle: area averaging then
        // grayscale-to-sRGB rendering, rather than a center crop.
        assert_eq!(
            &thumb[..16],
            &[7, 25, 36, 44, 52, 58, 63, 68, 72, 76, 80, 84, 87, 91, 94, 97]
        );
        assert_eq!(
            (reader.metadata().size_x, reader.metadata().size_y),
            (256, 64)
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_bare_relative_path_uses_current_directory() {
        let fixture = write_synthetic_czi_entries(
            "bare_relative",
            vec![(directory_entry(0, 0, 0, 2, 1), vec![1, 2])],
        );
        let filename = format!("bf_czi_relative_{}.czi", std::process::id());
        let relative = Path::new(&filename);
        fs::copy(&fixture, relative).unwrap();
        let mut reader = ZeissCziReader::new();
        let result = reader.set_id(relative);
        fs::remove_file(relative).unwrap();
        result.unwrap();
        fs::remove_file(fixture).unwrap();
    }

    #[test]
    fn czi_attachment_labels_previews_and_timestamp_arrays_are_exposed() {
        let main = write_synthetic_czi_with_xml(
            "attachment_main",
            vec![
                (directory_entry(0, 0, 0, 2, 1), vec![1, 2]),
                (directory_entry(0, 0, 1, 2, 1), vec![3, 4]),
            ],
            "<Metadata><Information><Image><ComponentBitCount>12</ComponentBitCount></Image></Information></Metadata>",
        );
        let label = write_synthetic_czi_entries(
            "attachment_label",
            vec![
                (directory_entry(3, 0, 0, 1, 1), vec![5, 6, 7]),
                (directory_entry(3, 0, 1, 1, 1), vec![15, 16, 17]),
            ],
        );
        let preview = write_synthetic_czi_with_xml(
            "attachment_preview",
            vec![(directory_entry(1, 0, 0, 2, 2), vec![8, 0, 9, 0, 10, 0, 11, 0])],
            "<Metadata><Information><Image><ComponentBitCount>12</ComponentBitCount></Image></Information></Metadata>",
        );
        let mut timestamps = vec![0; 8];
        timestamps.extend_from_slice(&0.25f64.to_le_bytes());
        timestamps.extend_from_slice(&1.5f64.to_le_bytes());
        let mut bytes = fs::read(&main).unwrap();
        let mut directory_entries = Vec::new();
        for (name, data) in [
            ("Label", fs::read(&label).unwrap()),
            ("SlidePreview", fs::read(&preview).unwrap()),
            ("TimeStamps", timestamps),
        ] {
            let position = bytes.len() as u64;
            let mut body = vec![0u8; 256];
            put_i32(&mut body, 0, data.len() as i32);
            body[16..18].copy_from_slice(b"A1");
            put_u64(&mut body, 28, position);
            body[56..59].copy_from_slice(b"CZI");
            body[64..64 + name.len()].copy_from_slice(name.as_bytes());
            directory_entries.extend_from_slice(&body[16..144]);
            bytes.extend_from_slice(&segment_header(
                "ZISRAWATTACH",
                (SEG_HEADER + 256 + data.len()) as u64,
            ));
            bytes.extend_from_slice(&body);
            bytes.extend_from_slice(&data);
        }
        let directory_position = bytes.len() as u64;
        let mut directory = vec![0u8; 256];
        put_i32(&mut directory, 0, 3);
        bytes.extend_from_slice(&segment_header(
            "ZISRAWATTDIR",
            (SEG_HEADER + directory.len() + directory_entries.len()) as u64,
        ));
        bytes.extend_from_slice(&directory);
        bytes.extend_from_slice(&directory_entries);
        // The directory is also advertised by the standard file header.
        put_u64(&mut bytes, SEG_HEADER + 72, directory_position);
        fs::write(&main, bytes).unwrap();
        let mut reader = ZeissCziReader::new();
        reader.set_id(&main).unwrap();
        assert_eq!(reader.series_count(), 3);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 4]);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 3);
        assert_eq!(ome.images[0].planes[0].delta_t, Some(0.25));
        assert_eq!(ome.images[0].planes[1].delta_t, Some(1.5));
        assert_eq!(ome.images[1].name.as_deref(), Some("label image"));
        assert_eq!(ome.images[2].name.as_deref(), Some("macro image"));
        reader.set_series(1).unwrap();
        assert!(reader.metadata().thumbnail);
        assert_eq!(reader.metadata().size_c, 6);
        assert_eq!(reader.metadata().bits_per_pixel, 8);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7, 6, 5]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![7, 6, 5]);
        reader.set_series(2).unwrap();
        assert_eq!(reader.metadata().bits_per_pixel, 12);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            vec![9, 0, 11, 0]
        );
        reader.set_series(0).unwrap();
        assert_eq!(reader.metadata().size_c, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 4]);
        let xml = reader.ome_metadata().unwrap().to_ome_xml(reader.metadata());
        assert_eq!(xml.matches("<Image ").count(), 3);
        assert!(xml.contains("SizeX=\"1\" SizeY=\"1\""));
        fs::remove_file(main).unwrap();
        fs::remove_file(label).unwrap();
        fs::remove_file(preview).unwrap();
    }

    #[test]
    fn czi_timestamp_origin_is_per_scene_without_acquisition_date() {
        let path = write_synthetic_czi_entries(
            "scene_timestamp_origins",
            vec![
                (directory_entry_scene(0, 0, 0, 2, 1), vec![1, 2]),
                (directory_entry_scene(0, 0, 1, 2, 1), vec![3, 4]),
            ],
        );
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        reader.entries[0].timestamp = Some(100.0);
        reader.entries[1].timestamp = Some(200.0);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].planes[0].delta_t, Some(0.0));
        assert_eq!(ome.images[1].planes[0].delta_t, Some(0.0));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_hardware_objectives_overlay_information_and_empty_light_types_are_skipped() {
        let xml = r#"<Metadata><Information><Image><ObjectiveSettings><ObjectiveRef Id="info-objective"/></ObjectiveSettings><Dimensions><Channels><Channel><LightSource Id="empty"/><Intensity>50 %</Intensity></Channel></Channels></Dimensions></Image><Instrument>
        <Objectives><Objective Id="info-objective"><Manufacturer><Manufacturer>Preserved maker</Manufacturer><Model>Information lens</Model></Manufacturer><NominalMagnification>20</NominalMagnification></Objective></Objectives>
        <LightSources><LightSource Id="typed"><LightSourceType><Laser/></LightSourceType></LightSource><LightSource Id="empty" Name="LED skipped"><LightSourceType/></LightSource><LightSource Id="inferred" Name="LED inferred"/><LightSource Id="modeled"><Manufacturer><Model>Unspecified type</Model></Manufacturer></LightSource><LightSource Id="unknown"><LightSourceType><Unknown/></LightSourceType></LightSource><LightSource Id="text"><LightSourceType>Arc</LightSourceType></LightSource></LightSources>
        </Instrument></Information><HardwareSetting><Microscope Name="Hardware microscope"/><ObjectiveChanger><ChangerElements>
        <Objective Model="Hardware lens A" UniqueName="serial-A"><Immersions>Air</Immersions><Magnification>40</Magnification><NumericalAperture>0.8</NumericalAperture><WorkingDistance>300</WorkingDistance></Objective>
        <Objective Model="Hardware lens B" UniqueName="serial-B"><Immersions>Oil</Immersions><Magnification>63</Magnification><NumericalAperture>1.4</NumericalAperture><WorkingDistance>190</WorkingDistance></Objective>
        </ChangerElements><Position>2</Position></ObjectiveChanger></HardwareSetting></Metadata>"#;
        let path = write_synthetic_czi_with_xml(
            "hardware_instrument_overlay",
            vec![(directory_entry(0, 0, 0, 2, 1), vec![1, 2])],
            xml,
        );
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let instrument = &ome.instruments[0];
        assert_eq!(
            instrument.microscope_model.as_deref(),
            Some("Hardware microscope")
        );
        assert_eq!(instrument.objectives.len(), 2);
        assert_eq!(
            instrument.objectives[0].manufacturer.as_deref(),
            Some("Preserved maker")
        );
        assert_eq!(
            instrument.objectives[0].model.as_deref(),
            Some("Hardware lens A")
        );
        assert_eq!(
            instrument.objectives[1].id.as_deref(),
            Some("Objective:0:1")
        );
        assert_eq!(
            instrument.objectives[1].serial_number.as_deref(),
            Some("serial-B")
        );
        assert_eq!(instrument.objectives[1].nominal_magnification, Some(63.0));
        assert_eq!(ome.images[0].objective_ref, Some(1));
        assert_eq!(instrument.light_sources.len(), 3);
        assert_eq!(
            instrument.light_sources[0].id.as_deref(),
            Some("LightSource:0:0")
        );
        assert_eq!(
            instrument.light_sources[1].id.as_deref(),
            Some("LightSource:0:2")
        );
        assert_eq!(
            instrument.light_sources[2].id.as_deref(),
            Some("LightSource:0:5")
        );
        assert_eq!(ome.images[0].channels[0].light_source_settings_id, None);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_subblock_tags_and_optical_settings_project_to_structured_ome() {
        let xml = r#"<Metadata><Information><Image><AcquisitionDateAndTime>2020-01-02T03:04:05Z</AcquisitionDateAndTime>
          <ObjectiveSettings><ObjectiveRef Id="Objective:0:chosen"/><RefractiveIndex>1.515</RefractiveIndex><CorrectionCollar>0.17</CorrectionCollar><Medium>Oil</Medium></ObjectiveSettings>
          <Dimensions><Channels><Channel Name="Green"><PinholeSize>1.2</PinholeSize><IlluminationType>Epifluorescence</IlluminationType><AcquisitionMode>WideField</AcquisitionMode><DetectorSettings><Detector Id="Cam 1"/><Binning>2,2</Binning></DetectorSettings><LightSource Id="laser1"/><Intensity>25 %</Intensity><FilterSetRef Id="FS:1"/></Channel></Channels></Dimensions></Image>
          <Instrument><Objectives><Objective Id="Objective:0:chosen"><Manufacturer><Manufacturer>Maker</Manufacturer><Model>Plan Apo</Model><SerialNumber>OBJ42</SerialNumber></Manufacturer><NominalMagnification>63</NominalMagnification><LensNA>1.4</LensNA><Immersion>Oil</Immersion></Objective></Objectives>
          <Detectors><Detector Id="Cam 1"><Manufacturer><Manufacturer>Camera Maker</Manufacturer><Model>Camera A</Model><SerialNumber>CAM42</SerialNumber><LotNumber>LOT1</LotNumber></Manufacturer><Gain>3</Gain><Zoom>2,2</Zoom><AmplificationGain>4</AmplificationGain><Type>CCD</Type></Detector></Detectors>
          <LightSources><LightSource Id="laser1" Name="Laser488"><LightSourceType><Laser/></LightSourceType><Manufacturer><Model>Laser A</Model><SerialNumber>LAS42</SerialNumber></Manufacturer><Power>10</Power></LightSource></LightSources>
          <FilterSets><FilterSet Id="FS:1"><Manufacturer><Model>Filter cube</Model></Manufacturer><ExcitationFilters><ExcitationFilterRef Id="EX:1"/></ExcitationFilters><EmissionFilters><EmissionFilterRef>EM:1</EmissionFilterRef></EmissionFilters><DichroicRef Id="D:1"/></FilterSet></FilterSets></Instrument></Information></Metadata>"#;
        let path = write_synthetic_czi_with_xml(
            "rich_subblock",
            vec![(directory_entry(0, 0, 0, 2, 1), vec![7, 8])],
            xml,
        );
        let first = parse_czi_file(&mut BufReader::new(File::open(&path).unwrap()))
            .unwrap()
            .1[0]
            .file_position as usize;
        let tags = br#"<METADATA><Tags><StageXPosition>1.5</StageXPosition><StageYPosition>2.5</StageYPosition><FocusPosition>3.5</FocusPosition><AcquisitionTime>2020-01-02T04:04:06.250+01:00</AcquisitionTime><ExposureTime>0.02</ExposureTime></Tags></METADATA>"#;
        let mut bytes = fs::read(&path).unwrap();
        put_i32(&mut bytes, first + SEG_HEADER, tags.len() as i32);
        let old_size = read_u64(&bytes, first + 16);
        put_u64(&mut bytes, first + 16, old_size + tags.len() as u64);
        put_u64(&mut bytes, first + 24, old_size + tags.len() as u64);
        bytes.splice(
            first + SEG_HEADER + 256..first + SEG_HEADER + 256,
            tags.iter().copied(),
        );
        fs::write(&path, bytes).unwrap();
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7, 8]);
        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(image.objective_ref, Some(0));
        assert_eq!(image.objective_settings_refractive_index, Some(1.515));
        assert_eq!(image.objective_settings_correction_collar, Some(0.17));
        assert_eq!(image.objective_settings_medium.as_deref(), Some("Oil"));
        // new Timestamp("2020-01-02T03:04:05Z") prints the UTC instant
        // without a zone designator (and without zero milliseconds).
        assert_eq!(
            image.acquisition_date.as_deref(),
            Some("2020-01-02T03:04:05")
        );
        assert_eq!(
            (
                image.planes[0].position_x,
                image.planes[0].position_y,
                image.planes[0].position_z
            ),
            (Some(1.5), Some(2.5), Some(3.5))
        );
        assert_eq!(image.planes[0].position_x_unit.as_deref(), Some("µm"));
        assert_eq!(image.planes[0].delta_t, Some(1.25));
        assert_eq!(image.planes[0].exposure_time, Some(0.02));
        assert_eq!(image.stage_label.as_ref().unwrap().x, Some(1.5));
        let channel = &image.channels[0];
        assert_eq!(channel.detector_ref.as_deref(), Some("Detector:Cam1"));
        assert_eq!(channel.detector_settings_binning.as_deref(), Some("2x2"));
        assert_eq!(channel.pinhole_size, Some(1.2));
        assert_eq!(
            channel.light_source_settings_id.as_deref(),
            Some("LightSource:0:0")
        );
        assert_eq!(channel.light_source_settings_attenuation, Some(0.75));
        assert_eq!(channel.filter_set_ref.as_deref(), Some("FS:1"));
        let instrument = &ome.instruments[0];
        assert_eq!(instrument.objectives[0].model.as_deref(), Some("Plan Apo"));
        assert_eq!(
            instrument.detectors[0].serial_number.as_deref(),
            Some("CAM42")
        );
        assert_eq!(instrument.detectors[0].zoom, Some(2.0));
        assert_eq!(instrument.detectors[0].amplification_gain, Some(4.0));
        assert_eq!(instrument.light_sources[0].power, Some(10.0));
        assert_eq!(
            instrument.filter_sets[0].excitation_filter_ids,
            vec!["EX:1"]
        );
        assert_eq!(instrument.filter_sets[0].emission_filter_ids, vec!["EM:1"]);
        let document = ome.to_ome_xml(reader.metadata());
        assert!(document.contains("FilterSetRef ID=\"FS:1\""));
        assert!(document.contains("CorrectionCollar=\"0.17\""));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_ome_metadata_parses_scaling_distance_attributes_like_java() {
        let entries = vec![(directory_entry(0, 0, 0, 2, 1), vec![1, 2])];
        let xml = r#"<Metadata>
          <Scaling><Items>
            <Distance Id="X" Unit="m"><Value>0.0000005</Value></Distance>
            <Distance Id="Y" Unit="m"><Value>0.0000006</Value></Distance>
            <Distance Id="Z" Unit="m"><Value>0.00000125</Value></Distance>
          </Items></Scaling>
        </Metadata>"#;
        let path = write_synthetic_czi_with_xml("scaling_distance_attrs", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(image.physical_size_x, Some(0.5));
        assert_eq!(image.physical_size_y, Some(0.6));
        assert_eq!(image.physical_size_z, Some(1.25));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_ome_metadata_pads_sparse_xml_channels_like_java() {
        let entries = vec![
            (directory_entry(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry(0, 0, 1, 2, 1), vec![3, 4]),
            (directory_entry(0, 0, 2, 2, 1), vec![5, 6]),
        ];
        let xml = r#"<Metadata>
          <Information><Image><Dimensions><Channels>
            <Channel Name="DAPI"><EmissionWavelength>461</EmissionWavelength></Channel>
          </Channels></Dimensions></Image></Information>
        </Metadata>"#;
        let path = write_synthetic_czi_with_xml("sparse_channels", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.metadata().size_c, 3);
        let ome = reader.ome_metadata().unwrap();
        let channels = &ome.images[0].channels;
        assert_eq!(channels.len(), 3);
        assert_eq!(channels[0].name.as_deref(), Some("DAPI"));
        assert_eq!(channels[0].emission_wavelength, Some(461.0));
        assert_eq!(channels[1].samples_per_pixel, 1);
        assert_eq!(channels[2].samples_per_pixel, 1);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rgb_ome_metadata_skips_channel_color_like_java() {
        let entries = vec![(directory_entry(3, 0, 0, 1, 1), vec![1, 2, 3])];
        let xml = r#"<Metadata>
          <DisplaySetting><Channels>
            <Channel Name="RGB"><Color>#ffff0000</Color></Channel>
          </Channels></DisplaySetting>
        </Metadata>"#;
        let path = write_synthetic_czi_with_xml("rgb_no_channel_color", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert!(reader.metadata().is_rgb);
        assert_eq!(reader.metadata().size_c, 3);
        assert_eq!(reader.metadata().image_count, 1);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].channels[0].name.as_deref(), Some("RGB"));
        assert_eq!(ome.images[0].channels[0].color, None);
        assert_eq!(ome.images[0].channels.len(), 1);
        assert_eq!(ome.images[0].channels[0].samples_per_pixel, 3);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_bgr48_keeps_logical_channels_separate_from_packed_samples() {
        let planes = vec![
            vec![1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0],
            vec![7, 0, 8, 0, 9, 0, 10, 0, 11, 0, 12, 0],
        ];
        let path = write_synthetic_bgr_czi("bgr48_logical_c", 4, &planes);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_c, 6);
        assert_eq!(meta.image_count, 2);
        assert_eq!(meta.pixel_type, PixelType::Uint16);
        assert!(meta.is_rgb);
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            vec![3, 0, 2, 0, 1, 0, 6, 0, 5, 0, 4, 0]
        );
        assert_eq!(
            reader.open_bytes(1).unwrap(),
            vec![9, 0, 8, 0, 7, 0, 12, 0, 11, 0, 10, 0]
        );
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(),
            vec![12, 0, 11, 0, 10, 0]
        );

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_signed_origin_and_padded_rows_match_crops_without_reading_other_tiles() {
        let entries = vec![
            (
                directory_entry_extra(0, -2, -1, 2, 2, "M", 0),
                vec![1, 2, 99, 3, 4, 99, 99, 99, 99],
            ),
            (
                directory_entry_extra(0, 0, -1, 2, 2, "M", 1),
                vec![5, 6, 7, 8],
            ),
        ];
        let path = write_synthetic_czi_entries("signed_padded", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 5, 6, 3, 4, 7, 8]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            [2, 5, 4, 7]
        );
        // A bad offset in an unrelated tile must not affect a crop.
        reader.entries[1].data_offset = Some(u64::MAX);
        assert_eq!(reader.open_bytes_region(0, 0, 1, 2, 1).unwrap(), [3, 4]);
        assert!(reader.open_bytes_region(0, 2, 1, 2, 1).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rejects_misaligned_duplicate_and_missing_compressed_tiles() {
        for x in [0, 1, 4] {
            let entries = [0, x]
                .into_iter()
                .map(|pos| {
                    (
                        with_compression(directory_entry_dims(0, 0, 0, pos, 0, 2, 1, 0), 1),
                        vec![0xff, 0xd8, 0xff, 0xd9],
                    )
                })
                .collect();
            let path = write_synthetic_czi_entries("ambiguous_grid", entries);
            let mut reader = ZeissCziReader::new();
            reader.set_id(&path).unwrap();
            assert!(matches!(
                reader.compressed_level_info(0, 0).unwrap(),
                CompressedExtractionSupport::NotSupported { .. }
            ));
            assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn czi_signed_compressed_grid_maps_to_exact_payloads() {
        let entries = [-2, 0]
            .into_iter()
            .enumerate()
            .map(|(i, pos)| {
                (
                    with_compression(directory_entry_dims(0, 0, 0, pos, 0, 2, 1, 0), 1),
                    vec![0xff, 0xd8, 0xff, 0xd9, i as u8],
                )
            })
            .collect();
        let path = write_synthetic_czi_entries("signed_grid", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        let tile = reader.read_compressed_tile(0, 0, 1, 0, &[]).unwrap();
        assert_eq!(tile.origin_x, 2);
        let CompressedBytes::FileRange { offset, length, .. } = tile.bytes else {
            panic!("expected file range")
        };
        assert_eq!(fs::read(&path).unwrap()[(offset + length - 1) as usize], 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_palette_ramps_follow_the_selected_channel() {
        let entries = vec![
            (directory_entry(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry(0, 0, 1, 2, 1), vec![3, 4]),
        ];
        let xml = r#"<Metadata><Information><Image><Dimensions><Channels>
            <Channel><Color>#ff0000</Color></Channel>
            <Channel><Color>#00ff00</Color></Channel>
            </Channels></Dimensions></Image></Information></Metadata>"#;
        let path = write_synthetic_czi_with_xml("channel_luts", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        let red = reader.lookup_table(0).unwrap().unwrap();
        let green = reader.lookup_table(1).unwrap().unwrap();
        assert_eq!(red.red.len(), 256);
        assert_eq!((red.red[123], red.green[123], red.blue[123]), (123, 0, 0));
        assert_eq!(
            (green.red[255], green.green[255], green.blue[255]),
            (0, 255, 0)
        );
        assert!(reader.lookup_table(2).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_assembles_mosaic_tiles_into_single_plane() {
        let entries = vec![
            (directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), vec![1, 2]),
            (directory_entry_dims(0, 0, 0, 2, 0, 2, 1, 0), vec![3, 4]),
            (directory_entry_dims(0, 0, 0, 0, 1, 2, 1, 0), vec![5, 6]),
            (directory_entry_dims(0, 0, 0, 2, 1, 2, 1, 0), vec![7, 8]),
        ];
        let path = write_synthetic_czi_entries("mosaic_tiles", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (4, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            vec![2, 3, 6, 7]
        );

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_pads_short_decoded_tile_like_java() {
        let entries = vec![(directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), vec![1])];
        let path = write_synthetic_czi_entries("short_tile", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 0]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_truncates_long_decoded_tile_like_java_copy_window() {
        let entries = vec![(directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), vec![1, 2, 3])];
        let path = write_synthetic_czi_entries("long_tile", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rejects_tile_outside_output_instead_of_skipping_copy() {
        let entry = directory_entry_dims(0, 0, 0, 0, 0, 1, 1, 0);
        let path = write_synthetic_czi_entries("bad_bounds", vec![(entry, vec![7])]);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        reader.entries[0].dims.insert("X".into(), (1, 2));
        assert!(reader
            .open_bytes(0)
            .unwrap_err()
            .to_string()
            .contains("bounds exceed output plane"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_uses_java_xyczt_plane_order() {
        let entries = vec![
            (directory_entry_zc_dims(0, 0, 0, 0, 1, 1), vec![10]),
            (directory_entry_zc_dims(0, 0, 0, 1, 1, 1), vec![11]),
            (directory_entry_zc_dims(0, 0, 1, 0, 1, 1), vec![12]),
            (directory_entry_zc_dims(0, 0, 1, 1, 1, 1), vec![13]),
        ];
        let path = write_synthetic_czi_entries("xyczt_order", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert_eq!((meta.size_z, meta.size_c, meta.size_t), (2, 2, 1));
        assert_eq!(meta.image_count, 4);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![10]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![11]);
        assert_eq!(reader.open_bytes(2).unwrap(), vec![12]);
        assert_eq!(reader.open_bytes(3).unwrap(), vec![13]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_flattened_levels_have_independent_metadata_pixels_and_calibration() {
        let entries = vec![
            (
                directory_entry_dims(0, 0, 0, 0, 0, 4, 2, 0),
                vec![1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 1), vec![9, 10]),
        ];
        let xml = r#"<Metadata><Scaling><Items><Distance Id="X" Unit="m"><Value>0.0000005</Value></Distance><Distance Id="Y" Unit="m"><Value>0.00000075</Value></Distance></Items></Scaling></Metadata>"#;
        let path = write_synthetic_czi_with_xml("flattened_pyramid", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.has_flattened_resolutions());
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.series(), 1);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
        assert_eq!(reader.metadata().resolution_count, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 10]);
        assert!(reader.set_resolution(1).is_err());
        reader.set_resolution(0).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 10]);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 2);
        assert_eq!(
            (ome.images[0].physical_size_x, ome.images[0].physical_size_y),
            (Some(0.5), Some(0.75))
        );
        assert_eq!(
            (ome.images[1].physical_size_x, ome.images[1].physical_size_y),
            (Some(1.0), Some(1.5))
        );
        reader.set_series(0).unwrap();
        assert_eq!(
            reader.ome_metadata().unwrap().images[1].physical_size_x,
            Some(1.0)
        );
        assert!(reader.set_flattened_resolutions(false).is_err());
        reader.close().unwrap();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 2);
        assert_eq!(reader.ome_metadata().unwrap().images.len(), 1);
        reader.set_resolution(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 10]);
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].physical_size_x,
            Some(0.5)
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_selects_pyramid_resolution_level() {
        let entries = vec![
            (
                directory_entry_dims(0, 0, 0, 0, 0, 4, 2, 0),
                vec![1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 1), vec![9, 10]),
        ];
        let path = write_synthetic_czi_entries("pyramid_levels", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.resolution_count(), 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6, 7, 8]);

        reader.set_resolution(1).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (2, 1));
        assert_eq!(reader.resolution(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 10]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_detects_pyramid_from_reduced_stored_xy_without_r_start() {
        let entries = vec![
            (
                directory_entry_stored_xy(0, 0, 0, 0, 4, 2, 4, 2, 0),
                vec![1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (
                directory_entry_stored_xy(0, 0, 0, 0, 4, 2, 2, 1, 0),
                vec![9, 10],
            ),
        ];
        let path = write_synthetic_czi_entries("stored_xy_pyramid", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.resolution_count(), 2);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6, 7, 8]);

        reader.set_resolution(1).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 10]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_reduced_levels_use_base_extent_and_origin_like_java() {
        // Base level: two 3x2 tiles side by side -> 6x2. The reduced tile's own
        // bounding box (stored 2x1 at logical x=2) would give a 2x1 level at
        // origin x=2; Java sizes the level as base/2 = 3x1 and places the
        // tile at (2 - baseMinCol) / 2 = 1 (ZeissCZIReader:395-439, 1094-1103).
        let entries = vec![
            (
                directory_entry_stored_xy(0, 0, 0, 0, 3, 2, 3, 2, 0),
                vec![1, 2, 3, 4, 5, 6],
            ),
            (
                directory_entry_stored_xy(0, 0, 3, 0, 3, 2, 3, 2, 0),
                vec![7, 8, 9, 10, 11, 12],
            ),
            (
                directory_entry_stored_xy(0, 0, 2, 0, 4, 2, 2, 1, 0),
                vec![20, 21],
            ),
        ];
        let path = write_synthetic_czi_entries("reduced_level_extent", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.resolution_count(), 2);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (6, 2));
        reader.set_resolution(1).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (3, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0, 20, 21]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_sample_holder_regions_and_scene_shapes_populate_plate_like_java() {
        // translateExperiment reads the template grid; translateInformation
        // replaces the well ids by the scene shape ids and uses the scene names
        // as field names; initFile:1297-1352 links one WellSample per series.
        let xml = r#"<ImageDocument><Metadata>
<Experiment><ExperimentBlocks><AcquisitionBlock>
<TilesSetup IsActivated="true"></TilesSetup>
<RegionsSetup IsActivated="true"><SampleHolder>
<Template Name="Multichamber 96"><ShapeColumns>12</ShapeColumns><ShapeRows>8</ShapeRows></Template>
<TileRegions><TileRegion Name="B2"><TemplateShapeId>2-2</TemplateShapeId></TileRegion>
<TileRegion Name="B3"><TemplateShapeId>2-3</TemplateShapeId></TileRegion></TileRegions>
</SampleHolder></RegionsSetup>
</AcquisitionBlock></ExperimentBlocks></Experiment>
<Information><Image><Dimensions><S><Scenes>
<Scene Index="0" Name="P1"><Shape Id="2-2" Name="B2"/></Scene>
<Scene Index="1" Name="P2"><Shape Id="2-3" Name="B3"/></Scene>
</Scenes></S></Dimensions></Image></Information>
</Metadata></ImageDocument>"#;
        let entries = vec![
            (directory_entry_scene(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry_scene(0, 0, 1, 2, 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_with_xml("plate_layout", entries, xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.plates.len(), 1);
        let plate = &ome.plates[0];
        assert_eq!((plate.rows, plate.columns), (8, 12));
        assert_eq!(plate.wells.len(), 2);
        let layout: Vec<_> = plate
            .wells
            .iter()
            .map(|w| {
                (
                    w.row,
                    w.column,
                    w.well_samples
                        .iter()
                        .map(|s| s.image_ref)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(layout, vec![(1, 1, vec![Some(0)]), (1, 2, vec![Some(1)])]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_sparse_logical_plane_returns_fill_buffer() {
        let entries = vec![(directory_entry_dims(0, 0, 1, 0, 0, 2, 1, 0), vec![7, 8])];
        let path = write_synthetic_czi_entries("sparse_logical_plane", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.metadata().size_c, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0, 0]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![7, 8]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_jpegxr_fallback_uses_raw_data_when_length_matches() {
        let entry = with_compression(directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), 4);
        let path = write_synthetic_czi_entries("jpegxr_raw_fallback", vec![(entry, vec![5, 6])]);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert!(matches!(
            reader.compressed_level_info(0, 0).unwrap(),
            CompressedExtractionSupport::NotSupported { .. }
        ));
        assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        assert_eq!(reader.open_bytes(0).unwrap(), vec![5, 6]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_jpegxr_fallback_zero_fills_recoverable_block() {
        let entry = with_compression(directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), 4);
        let path = write_synthetic_czi_entries("jpegxr_zero_fallback", vec![(entry, vec![5])]);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert!(matches!(
            reader.compressed_level_info(0, 0).unwrap(),
            CompressedExtractionSupport::NotSupported { .. }
        ));
        assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0, 0]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_exposes_single_jpeg_subblock_as_original_bytes() {
        let jpeg = vec![0xff, 0xd8, 0xff, 0xd9];
        let entry = with_compression(directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0), 1);
        let path = write_synthetic_czi_entries("compressed_jpeg_passthrough", vec![(entry, jpeg)]);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let info = reader.compressed_level_info(0, 0).unwrap();
        assert!(matches!(info, CompressedExtractionSupport::Supported(_)));
        let tile = reader
            .read_compressed_tile(0, 0, 0, 0, &[CompressedTileMode::OriginalBytes])
            .unwrap();
        assert_eq!(tile.mode, CompressedTileMode::OriginalBytes);
        assert_eq!(
            tile.codec,
            LossyCodec::Jpeg {
                color_space: JpegColorSpace::Gray,
                subsampling: None
            }
        );
        match tile.bytes {
            CompressedBytes::FileRange {
                path: tile_path,
                offset: _,
                length,
            } => {
                assert_eq!(tile_path, path);
                assert_eq!(length, 4);
            }
            other => panic!("expected file range, got {other:?}"),
        }

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rejects_uncompressed_subblock_for_compressed_extraction() {
        let entry = directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 0);
        let path = write_synthetic_czi_entries(
            "compressed_uncompressed_reject",
            vec![(entry, vec![1, 2])],
        );
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let info = reader.compressed_level_info(0, 0).unwrap();
        assert!(matches!(
            info,
            CompressedExtractionSupport::NotSupported { .. }
        ));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_camera_12bit_reports_big_endian_like_java() {
        let entry = with_compression(directory_entry_dims(1, 0, 0, 0, 0, 1, 1, 0), 504);
        let path =
            write_synthetic_czi_entries("camera_12bit_endian", vec![(entry, vec![0x01, 0x20])]);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert!(!reader.metadata().is_little_endian);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x00, 0x12]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rgb_pyramid_missing_tiles_are_white_filled() {
        let entries = vec![
            (directory_entry_dims(3, 0, 0, 0, 0, 6, 1, 0), vec![0; 18]),
            (
                directory_entry_dims(3, 0, 0, 0, 0, 2, 1, 1),
                vec![1, 2, 3, 4, 5, 6],
            ),
            (
                directory_entry_dims(3, 0, 0, 4, 0, 2, 1, 1),
                vec![7, 8, 9, 10, 11, 12],
            ),
        ];
        let path = write_synthetic_czi_entries("rgb_pyramid_sparse_white", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.resolution_count(), 2);
        reader.set_resolution(1).unwrap();
        assert!(reader.metadata().is_rgb);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (6, 1));
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            vec![3, 2, 1, 6, 5, 4, 255, 255, 255, 255, 255, 255, 9, 8, 7, 12, 11, 10]
        );

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_rgb_non_pyramid_missing_tiles_are_black_filled() {
        let entries = vec![
            (
                directory_entry_dims(3, 0, 0, 0, 0, 2, 1, 0),
                vec![1, 2, 3, 4, 5, 6],
            ),
            (
                directory_entry_dims(3, 0, 0, 4, 0, 2, 1, 0),
                vec![7, 8, 9, 10, 11, 12],
            ),
        ];
        let path = write_synthetic_czi_entries("rgb_sparse_black", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.resolution_count(), 1);
        assert!(reader.metadata().is_rgb);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (6, 1));
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            vec![3, 2, 1, 6, 5, 4, 0, 0, 0, 0, 0, 0, 9, 8, 7, 12, 11, 10]
        );

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_jpegxr_rgb_skips_bgr_swap() {
        let mut meta = ImageMetadata {
            is_rgb: true,
            ..Default::default()
        };

        assert!(czi_should_swap_bgr_to_rgb(&meta, 3, 0));
        assert!(!czi_should_swap_bgr_to_rgb(&meta, 3, 4));

        meta.is_rgb = false;
        assert!(!czi_should_swap_bgr_to_rgb(&meta, 3, 0));
    }

    #[test]
    fn czi_splits_scenes_into_separate_series() {
        // Two scenes (S=0, S=1), each a single 2x1 plane. ZeissCZIReader treats
        // each "S" position as its own series (positions = maxS - minS + 1).
        let entries = vec![
            (directory_entry_scene(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry_scene(0, 0, 1, 2, 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_entries("scene_series", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 2);

        // Series 0 -> scene S=0.
        assert_eq!(reader.series(), 0);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);

        // Series 1 -> scene S=1.
        reader.set_series(1).unwrap();
        assert_eq!(reader.series(), 1);
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (2, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4]);

        // Switch back to series 0.
        reader.set_series(0).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);

        assert!(reader.set_series(2).is_err());

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_unbalanced_scene_mosaics_keep_one_series_per_scene_like_java() {
        // Scene 0 has three mosaic tiles, scene 1 only two, so
        // imageCount * positions * mosaics (6) exceeds the stored planes (5).
        // Java's fusion collapse (ZeissCZIReader:952-960) only applies the
        // `positions > 1` alternative when `!isGroupFiles()`; with Java's
        // default grouping it instead divides out the mosaics (961-964),
        // leaving one stitched series per scene (Zeiss-5-Flat.czi layout).
        fn tile(scene: i32, mosaic: i32, x: i32) -> Vec<u8> {
            let mut entry = vec![0; 256];
            put_i32(&mut entry, 18, 0);
            put_i32(&mut entry, 28, 6);
            entry[32..52].copy_from_slice(&dimension_entry("X", x, 2));
            entry[52..72].copy_from_slice(&dimension_entry("Y", 0, 1));
            entry[72..92].copy_from_slice(&dimension_entry("C", 0, 1));
            entry[92..112].copy_from_slice(&dimension_entry("M", mosaic, 1));
            entry[112..132].copy_from_slice(&dimension_entry("S", scene, 1));
            entry[132..152].copy_from_slice(&dimension_entry("R", 0, 1));
            entry
        }
        let entries = vec![
            (tile(0, 0, 0), vec![1, 2]),
            (tile(0, 1, 2), vec![3, 4]),
            (tile(0, 2, 4), vec![5, 6]),
            (tile(1, 0, 10), vec![7, 8]),
            (tile(1, 1, 12), vec![9, 10]),
        ];
        let path = write_synthetic_czi_entries("unbalanced_scene_mosaics", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 2);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (6, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6]);
        reader.set_series(1).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7, 8, 9, 10]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_prestitches_mosaic_tiles_into_single_series() {
        // Four mosaic tiles (M=0..3) laid out 2x2 with absolute X/Y placement.
        // ZeissCZIReader collapses the mosaic ("M") dimension into a single
        // prestitched image (seriesCount stays 1, dimensions span all tiles).
        let entries = vec![
            (directory_entry_extra(0, 0, 0, 2, 1, "M", 0), vec![1, 2]),
            (directory_entry_extra(0, 2, 0, 2, 1, "M", 1), vec![3, 4]),
            (directory_entry_extra(0, 0, 1, 2, 1, "M", 2), vec![5, 6]),
            (directory_entry_extra(0, 2, 1, 2, 1, "M", 3), vec![7, 8]),
        ];
        let path = write_synthetic_czi_entries("mosaic_M_prestitch", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        // Mosaics are stitched, not exposed as separate series.
        assert_eq!(reader.series_count(), 1);
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (4, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6, 7, 8]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_prestitches_mosaic_with_nonzero_origin() {
        // Mosaic tiles whose absolute X/Y origin is not 0: the prestitching
        // normalization subtracts the minimum tile col/row so the stitched image
        // starts at (0,0) (ZeissCZIReader.openBytes tile.x -= minTileX).
        let entries = vec![
            (directory_entry_extra(0, 10, 20, 2, 1, "M", 0), vec![1, 2]),
            (directory_entry_extra(0, 12, 20, 2, 1, "M", 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_entries("mosaic_M_origin", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 1);
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (4, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_splits_acquisitions_into_separate_series() {
        // Two acquisitions (B=0, B=1). ZeissCZIReader.calculateDimensions sets
        // acquisitions = maxB + 1 and seriesCount = positions * acquisitions *
        // angles, so each B becomes its own series.
        let entries = vec![
            (directory_entry_extra(0, 0, 0, 2, 1, "B", 0), vec![1, 2]),
            (directory_entry_extra(0, 0, 0, 2, 1, "B", 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_entries("acq_series", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_splits_angles_into_separate_series() {
        // Two angles (V=0, V=1) -> two series (angles = maxV + 1).
        let entries = vec![
            (directory_entry_extra(0, 0, 0, 2, 1, "V", 0), vec![1, 2]),
            (directory_entry_extra(0, 0, 0, 2, 1, "V", 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_entries("angle_series", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_fuses_mosaic_collapses_series_count() {
        // Mosaic image-fusion series rebalancing (ZeissCZIReader:941-960).
        //
        // Two scenes (S=0, S=1) are declared, each carrying a distinct Z plane, so
        // the dimension scan yields positions = 2 and sizeZ = 2. The expected plane
        // budget is imageCount(=sizeZ=2) * seriesCount(=positions=2) = 4, but the
        // file only stores 2 fused planes. ZeissCZIReader detects this
        // (imageCount * seriesCount > planes.size() * scanDim, i.e. 4 > 2) and,
        // because planes.size() == imageCount (2 == 2), collapses everything to a
        // single series (positions = acquisitions = mosaics = angles = seriesCount
        // = 1, ZeissCZIReader:952-960). Without this rebalancing the reader would
        // wrongly expose 2 scene series for a fused acquisition.
        let entries = vec![
            (directory_entry_scene_z(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry_scene_z(0, 1, 1, 2, 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_entries("fused_collapse", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        // Series collapsed to one; the single series matches both subblocks.
        assert_eq!(reader.series_count(), 1);
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (2, 1));
        assert_eq!((meta.size_z, meta.size_c, meta.size_t), (2, 1, 1));
        assert_eq!(meta.image_count, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 4]);

        fs::remove_file(path).unwrap();
    }

    /// Directory entry carrying an explicit Z dimension plus a rotation ("R")
    /// dimension at the given rotation index. Each subblock is one rotation
    /// (R.size == 1, distinct starts, equal X size), which the reader detects as a
    /// rotation axis because the R levels are not downscaled (no pyramid).
    fn directory_entry_rotation(z: i32, r_start: i32, x_size: i32, y_size: i32) -> Vec<u8> {
        let mut entry = vec![0; 256];
        put_i32(&mut entry, 2, 0); // Gray8
        put_i32(&mut entry, 18, 0);
        put_i32(&mut entry, 28, 5);
        entry[32..52].copy_from_slice(&dimension_entry("X", 0, x_size));
        entry[52..72].copy_from_slice(&dimension_entry("Y", 0, y_size));
        entry[72..92].copy_from_slice(&dimension_entry("C", 0, 1));
        entry[92..112].copy_from_slice(&dimension_entry("Z", z, 1));
        entry[112..132].copy_from_slice(&dimension_entry("R", r_start, 1));
        entry
    }

    #[test]
    fn czi_rotation_folds_into_modulo_z() {
        // ZeissCZIReader treats the "R" dimension as a rotation axis (size > 1) and
        // exposes it as a moduloZ annotation, multiplying sizeZ by the rotation
        // count (ZeissCZIReader:846-849) and folding the plane index via
        // z = r * (sizeZ / rotations) + z (ZeissCZIReader:2216-2217).
        //
        // Two real Z planes (Z=0,1) each acquired at two rotations (R=0,1, size 2):
        //   expanded Z order is rotation-major:
        //     z=0 -> rot=0,Z=0 ; z=1 -> rot=0,Z=1 ; z=2 -> rot=1,Z=0 ; z=3 -> rot=1,Z=1
        let entries = vec![
            (directory_entry_rotation(0, 0, 2, 1), vec![10, 11]),
            (directory_entry_rotation(1, 0, 2, 1), vec![12, 13]),
            (directory_entry_rotation(0, 1, 2, 1), vec![20, 21]),
            (directory_entry_rotation(1, 1, 2, 1), vec![22, 23]),
        ];
        let path = write_synthetic_czi_entries("rotation_modulo_z", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        // rotations = maxRotation - minRotation = (0+2) - 0 = 2; sizeZ = 2 * 2 = 4.
        assert_eq!(meta.size_z, 4);
        assert_eq!(meta.image_count, 4);
        // Rotation is exposed as a single resolution, not a pyramid.
        assert_eq!(reader.resolution_count(), 1);
        let mz = meta.modulo_z.as_ref().expect("moduloZ annotation");
        assert_eq!(mz.parent_dimension, "Z");
        assert_eq!(mz.modulo_type, "rotation");
        assert_eq!(mz.step, 2.0); // original sizeZ
        assert_eq!(mz.end, 2.0); // sizeZ * (rotations - 1)

        // Plane order: XYCZT with z fastest after c. sizeC=1 so plane==z.
        assert_eq!(reader.open_bytes(0).unwrap(), vec![10, 11]); // rot0 z0
        assert_eq!(reader.open_bytes(1).unwrap(), vec![12, 13]); // rot0 z1
        assert_eq!(reader.open_bytes(2).unwrap(), vec![20, 21]); // rot1 z0
        assert_eq!(reader.open_bytes(3).unwrap(), vec![22, 23]); // rot1 z1

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_r_size_one_stays_pyramid_not_rotation() {
        // Regression guard: when R.size == 1 (the crate's pyramid repurposing),
        // distinct R starts must remain resolution levels and NOT be folded into Z.
        let entries = vec![
            (
                directory_entry_dims(0, 0, 0, 0, 0, 4, 2, 0),
                vec![1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (directory_entry_dims(0, 0, 0, 0, 0, 2, 1, 1), vec![9, 10]),
        ];
        let path = write_synthetic_czi_entries("r_size_one_pyramid", entries);
        let mut reader = ZeissCziReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_z, 1); // not multiplied by rotation
        assert!(meta.modulo_z.is_none());
        assert_eq!(reader.resolution_count(), 2); // pyramid preserved

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_check_palm_detects_lsmtag_and_palmslider() {
        // ZeissCZIReader.checkPALM (1): a CustomAttributes/LsmTag whose Name starts
        // with "palm" (case-insensitive) marks the file as PALM immediately.
        assert!(check_palm(
            r#"<CustomAttributes><LsmTag Name="PALMExperiment">x</LsmTag></CustomAttributes>"#
        ));
        // A non-"palm" LsmTag Name inside CustomAttributes is not enough.
        assert!(!check_palm(
            r#"<CustomAttributes><LsmTag Name="Gain">3</LsmTag></CustomAttributes>"#
        ));
        // An LsmTag *outside* a CustomAttributes block is ignored: Java scans only
        // the descendants of the first CustomAttributes element.
        assert!(!check_palm(r#"<LsmTag Name="PALMExperiment">x</LsmTag>"#));

        // ZeissCZIReader.checkPALM (2): the full nested path must exist and the
        // PalmSlider text must parse (Boolean.parseBoolean) as "true".
        assert!(check_palm(PALM_EXPERIMENT_TRUE_XML));
        // PalmSlider "false" => not PALM.
        assert!(!check_palm(PALM_EXPERIMENT_FALSE_XML));
        // A PalmSlider element *not* reachable via the Experiment/.../TrackSetup
        // path does not count (Java only consults getFirstNode of the walk).
        assert!(!check_palm(
            "<TrackSetup><PalmSlider>true</PalmSlider></TrackSetup>"
        ));
        // Missing intermediate container (no MultiTrackSetup) => not PALM.
        assert!(!check_palm(
            "<Experiment><ExperimentBlocks><AcquisitionBlock>\
             <TrackSetup><PalmSlider>true</PalmSlider></TrackSetup>\
             </AcquisitionBlock></ExperimentBlocks></Experiment>"
        ));
        // No Experiment element at all => not PALM.
        assert!(!check_palm(r#"<LsmTag Name="Gain">3</LsmTag>"#));
        assert!(!check_palm(""));
    }

    #[test]
    fn czi_parse_modulo_labels_splits_on_whitespace() {
        // ZeissCZIReader:3733-3741 splits the "...|Rotations|" value on spaces.
        let xml = "<Rotations>0 90 180 270</Rotations><Phases>a b</Phases>";
        assert_eq!(
            parse_modulo_labels(xml, "Rotations"),
            vec!["0", "90", "180", "270"]
        );
        assert_eq!(parse_modulo_labels(xml, "Phases"), vec!["a", "b"]);
        // Single (or no) label yields an empty list (no modulo labeling).
        assert!(parse_modulo_labels("<Rotations>0</Rotations>", "Rotations").is_empty());
        assert!(parse_modulo_labels("", "Rotations").is_empty());
    }

    #[test]
    fn czi_xml_helpers_decode_entities_like_dom() {
        let xml = "<Rotations>A&amp;B C&#181;D</Rotations>";
        assert_eq!(
            parse_modulo_labels(xml, "Rotations"),
            vec!["A&B", "C\u{b5}D"]
        );

        let channel = r#"<Channel Name="DAPI &amp; FITC"><Color>#ff00ff</Color><EmissionWavelength>5&#48;0</EmissionWavelength></Channel>"#;
        assert_eq!(channel_name_attr(channel).as_deref(), Some("DAPI & FITC"));
        assert_eq!(
            child_value(channel, "EmissionWavelength").as_deref(),
            Some("500")
        );

        let single_quoted = r#"<Channel Name='A&amp;B'></Channel>"#;
        assert_eq!(channel_name_attr(single_quoted).as_deref(), Some("A&B"));
    }

    #[test]
    fn czi_xml_scanners_match_xml_token_boundaries_and_attrs() {
        assert!(first_element_body("<Experimenter>true</Experimenter>", "Experiment").is_none());

        let xml = r#"<cz:Experiment xmlns:cz="urn:czi"><cz:ComponentBitCount Unit="bit">12</cz:ComponentBitCount></cz:Experiment>"#;
        assert_eq!(parse_component_bit_count(xml), Some(12));

        let labels = r#"<Axis><cz:Rotations Unit="deg">0 90</cz:Rotations></Axis>"#;
        assert_eq!(parse_modulo_labels(labels, "Rotations"), vec!["0", "90"]);

        let channel =
            r#"<cz:Channel Name = "DAPI &amp; FITC"><cz:Color>#ff00ff</cz:Color></cz:Channel>"#;
        assert_eq!(channel_name_attr(channel).as_deref(), Some("DAPI & FITC"));

        let scoped = format!("<cz:Channels>{channel}</cz:Channels>");
        assert_eq!(channel_blocks(&scoped).len(), 1);
    }

    #[test]
    fn czi_palm_splits_two_planes_by_stored_size() {
        // ZeissCZIReader PALM heuristic (1123-1193): <= 2 planes, imageCount <= 2,
        // checkPALM(xml) true, and the two planes have *different* stored sizes ->
        // split into two single-channel series, each sized to its own tile.
        let palm_xml = PALM_EXPERIMENT_TRUE_XML;
        // Both planes at C=0; PALM distinguishes the two series purely by the
        // stored tile size, not by channel (ZeissCZIReader recomputes planeIndex).
        let entries = vec![
            (directory_entry(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry(0, 0, 0, 4, 1), vec![3, 4, 5, 6]),
        ];
        let path = write_synthetic_czi_with_xml("palm_split", entries, palm_xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        // PALM forces sizeC = 1 and exposes two series (one per distinct size).
        assert_eq!(reader.series_count(), 2);
        let meta = reader.metadata();
        assert_eq!(meta.size_c, 1);
        assert_eq!((meta.size_x, meta.size_y), (2, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);

        reader.set_series(1).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y), (4, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4, 5, 6]);

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn czi_palm_same_size_pair_is_not_palm() {
        // Same-size pair => not PALM; revert to a single 2-channel series
        // (ZeissCZIReader:1174-1192).
        let palm_xml = PALM_EXPERIMENT_TRUE_XML;
        let entries = vec![
            (directory_entry(0, 0, 0, 2, 1), vec![1, 2]),
            (directory_entry(0, 0, 1, 2, 1), vec![3, 4]),
        ];
        let path = write_synthetic_czi_with_xml("palm_same_size", entries, palm_xml);
        let mut reader = ZeissCziReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 1);
        let meta = reader.metadata();
        assert_eq!(meta.size_c, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 4]);

        fs::remove_file(path).unwrap();
    }

    fn czi_close(actual: Option<f64>, expected: f64) {
        let actual = actual.unwrap_or(f64::NAN);
        assert!(
            (actual - expected).abs() <= 1e-6 * expected.abs().max(1.0),
            "{actual} != {expected}"
        );
    }

    /// Bio-Formats 9.0.0 oracle on testdata/czi/Plate1-Blue-A-25.czi
    /// (XYCZT, 3 channels): plane (Z=0, C=1) has DeltaT 2.3899998664855957 and
    /// PositionZ -3386.546 (getZCTCoords varies C fastest); the Experimenter
    /// UserName is "Zeiss"; AcquisitionDate is new Timestamp(
    /// "2013-12-10T17:25:08.9017488Z") = "2013-12-10T17:25:08.901". Java's
    /// SignificantBits 16 is an ordering bug; the ComponentBitCount 12 is kept.
    #[test]
    fn czi_plate1_planes_experimenter_date_match_java() {
        let path = Path::new("testdata/czi/Plate1-Blue-A-25.czi");
        if !path.exists() {
            return;
        }
        let mut reader = ZeissCziReader::new();
        reader.set_id(path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        let plane = |z: u32, c: u32| {
            image
                .planes
                .iter()
                .find(|p| p.the_z == z && p.the_c == c && p.the_t == 0)
                .unwrap()
        };
        assert_eq!((image.planes[1].the_z, image.planes[1].the_c), (0, 1));
        czi_close(plane(0, 1).delta_t, 2.3899998664855957);
        czi_close(plane(0, 1).position_z, -3386.5460000000003);
        czi_close(plane(1, 0).delta_t, 2.736999988555908);
        czi_close(plane(1, 0).position_z, -3386.196);
        assert_eq!(ome.experimenters[0].user_name.as_deref(), Some("Zeiss"));
        assert_eq!(ome.experimenters[0].id.as_deref(), Some("Experimenter:0"));
        assert_eq!(image.experimenter_ref.as_deref(), Some("Experimenter:0"));
        assert_eq!(
            image.acquisition_date.as_deref(),
            Some("2013-12-10T17:25:08.901")
        );
        assert_eq!(image.pixels.as_ref().unwrap().bits_per_pixel, 12);
    }

    /// Bio-Formats 9.0.0 oracle on Zeiss-5-Cropped.czi: every pyramid level
    /// of scene 0 reuses positionsX/Y[positionIndex] stored by the full
    /// resolution (-40930.48535, 12051.05295 µm), not the XML scene position;
    /// the label/macro images carry the unscaled physical size; Microscope has
    /// no Model (Information <Microscope Name> is not a model).
    #[test]
    fn czi_pyramid_levels_share_full_resolution_position_like_java() {
        let path = Path::new(
            "external-fixtures/data/czi/openslide.cs.cmu.edu/download/openslide-testdata/Zeiss/Zeiss-5-Cropped.czi",
        );
        if !path.exists() {
            return;
        }
        let mut reader = ZeissCziReader::new();
        reader.set_id(path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        for image in &ome.images[0..6] {
            let plane = &image.planes[0];
            czi_close(plane.position_x, -40930.48535);
            czi_close(plane.position_y, 12051.052950000001);
            assert_eq!(plane.position_x_unit.as_deref(), Some("µm"));
        }
        czi_close(ome.images[6].planes[0].position_x, -27705.972999999998);
        czi_close(ome.images[1].stage_label.as_ref().unwrap().x, -40930.48535);
        for image in &ome.images[10..12] {
            czi_close(image.physical_size_x, 0.17221300702379483);
            czi_close(image.physical_size_y, 0.17221300702379483);
        }
        assert_eq!(ome.instruments[0].microscope_model, None);
        assert_eq!(
            ome.experimenters[0].user_name.as_deref(),
            Some("darkmaster")
        );
    }
}
