//! NRRD (Nearly Raw Raster Data) reader and writer.
//!
//! Specification: http://teem.sourceforge.net/nrrd/format.html
//! Supports inline (`.nrrd`) and detached (`.nhdr` + data file) formats.
//! Encoding: raw, gzip, bzip2 and ASCII.

use crate::common::io::InputFile;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::path::confined_join;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::{crop_full_plane, validate_region};
use crate::common::writer::FormatWriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Raw,
    Gzip,
    Ascii,
    Bzip2,
    /// Any other encoding keyword the file declares. Java throws
    /// UnsupportedCompressionException for these.
    Unsupported,
}

#[derive(Debug)]
struct NrrdHeader {
    pixel_type: PixelType,
    dimension: usize,
    sizes: Vec<u32>,
    kinds: Vec<String>,
    space_directions: Vec<bool>,
    pixel_sizes: Vec<String>,
    pixel_size_units: Vec<String>,
    endian: bool, // true = little-endian
    encoding: Encoding,
    data_file: Option<PathBuf>,
    data_files: Vec<PathBuf>,
    data_offset: u64,
    byte_skip: i64,
    line_skip: usize,
    extra: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct NrrdAxes {
    size_x: u32,
    size_y: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
}

fn resolve_nrrd_data_path(parent: &Path, value: &str, java_detached_file: bool) -> Result<PathBuf> {
    let value = if java_detached_file {
        match value.find(std::path::MAIN_SEPARATOR) {
            Some(i) => &value[i + 1..],
            None => value,
        }
    } else {
        value
    };
    confined_join(parent, value).ok_or_else(|| {
        BioFormatsError::UnsupportedFormat(
            "NRRD detached data path must stay within the header directory".into(),
        )
    })
}

fn nrrd_pixel_type(t: &str) -> Result<PixelType> {
    // Preserve signed samples written by NrrdWriter and negative ASCII values.
    match t.to_ascii_lowercase().as_str() {
        "signed char" | "char" | "int8" | "int8_t" => Ok(PixelType::Int8),
        "uchar" | "unsigned char" | "uint8" | "uint8_t" => Ok(PixelType::Uint8),
        "short" | "short int" | "signed short" | "signed short int" | "int16" | "int16_t" => {
            Ok(PixelType::Int16)
        }
        "ushort" | "unsigned short" | "unsigned short int" | "uint16" | "uint16_t" => {
            Ok(PixelType::Uint16)
        }
        "int" | "signed int" | "int32" | "int32_t" => Ok(PixelType::Int32),
        "uint" | "unsigned int" | "uint32" | "uint32_t" => Ok(PixelType::Uint32),
        "float" => Ok(PixelType::Float32),
        "double" => Ok(PixelType::Float64),
        _ => Err(BioFormatsError::Format(format!(
            "Unsupported data type: {t}"
        ))),
    }
}

// Detached datasets may be opened from either pixels.raw.nhdr or pixels.nhdr.
// Verify the reference to avoid claiming unrelated files with the same stem.
fn detached_header(path: &Path) -> Option<(PathBuf, NrrdHeader)> {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("nhdr") || ext.eq_ignore_ascii_case("nrrd"))
    {
        return None;
    }
    let mut appended = path.as_os_str().to_os_string();
    appended.push(".nhdr");
    for candidate in [PathBuf::from(appended), path.with_extension("nhdr")] {
        if candidate == path || !candidate.is_file() {
            continue;
        }
        if let Ok(header) = parse_nrrd_header(&candidate) {
            if header
                .data_file
                .iter()
                .chain(&header.data_files)
                .any(|p| p == path)
            {
                return Some((candidate, header));
            }
        }
    }
    None
}

fn parse_nrrd_header(path: &Path) -> Result<NrrdHeader> {
    let f = InputFile::open(path)?;
    let mut reader = BufReader::new(f);

    // First line must be "NRRD00XX"
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .map_err(BioFormatsError::Io)?;
    if !first_line.trim_start().starts_with("NRRD") {
        return Err(BioFormatsError::Format("Not a NRRD file".into()));
    }

    let mut pixel_type = PixelType::Uint8;
    let mut dimension = 0usize;
    let mut sizes: Vec<u32> = Vec::new();
    let mut little_endian = true;
    let mut encoding = Encoding::Raw;
    let mut data_file: Option<PathBuf> = None;
    let mut data_files: Vec<PathBuf> = Vec::new();
    let mut data_offset = 0u64;
    let mut byte_skip = 0i64;
    let mut line_skip = 0usize;
    let mut kinds: Vec<String> = Vec::new();
    let mut space_directions: Vec<bool> = Vec::new();
    let mut pixel_sizes: Vec<String> = Vec::new();
    let mut pixel_size_units: Vec<String> = Vec::new();
    let mut extra: HashMap<String, String> = HashMap::new();
    let mut data_file_list = false;
    let parent = path.parent().unwrap_or(Path::new(".")).to_path_buf();

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(BioFormatsError::Io)?;
        if n == 0 {
            break;
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);

        // Blank line = start of inline data
        if trimmed.is_empty() {
            data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
            break;
        }

        if data_file_list {
            data_files.push(resolve_nrrd_data_path(&parent, trimmed, false)?);
            continue;
        }

        // Skip comments
        if trimmed.starts_with('#') {
            continue;
        }

        // Parse "key: value" or "key:=value"
        let sep_pos = trimmed.find(':');
        if let Some(sep) = sep_pos {
            let key = trimmed[..sep].trim().to_ascii_lowercase();
            let val = trimmed[sep + 1..].trim_start_matches(['=', ' ']);
            let val = val.trim();

            match key.as_str() {
                "type" => pixel_type = nrrd_pixel_type(val)?,
                "dimension" => {
                    dimension = val.parse().map_err(|_| {
                        BioFormatsError::Format(format!("NRRD: invalid dimension value {val:?}"))
                    })?;
                }
                "sizes" => {
                    sizes.clear();
                    for token in val.split_ascii_whitespace() {
                        sizes.push(token.parse().map_err(|_| {
                            BioFormatsError::Format(format!("NRRD: invalid size value {token:?}"))
                        })?);
                    }
                }
                "kinds" => {
                    kinds = val
                        .split_ascii_whitespace()
                        .map(|s| s.to_ascii_lowercase())
                        .collect();
                }
                "space directions" | "spacedirections" => {
                    // Spaces after commas belong to the same direction vector.
                    let mut in_vector = false;
                    pixel_sizes = val
                        .split(|ch: char| {
                            if ch == '(' {
                                in_vector = true;
                            }
                            if ch == ')' {
                                in_vector = false;
                            }
                            !in_vector && ch.is_ascii_whitespace()
                        })
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    space_directions = pixel_sizes
                        .iter()
                        .map(|s| !s.eq_ignore_ascii_case("none"))
                        .collect();
                }
                "spacings" => {
                    pixel_sizes = val.split_ascii_whitespace().map(str::to_string).collect();
                }
                "space units" | "spaceunits" => {
                    pixel_size_units = val
                        .split_ascii_whitespace()
                        .map(|s| s.trim_matches('"').to_string())
                        .collect();
                }
                "endian" => {
                    little_endian = val.eq_ignore_ascii_case("little");
                }
                "encoding" => {
                    encoding = match val.to_ascii_lowercase().as_str() {
                        "raw" => Encoding::Raw,
                        "gzip" | "gz" => Encoding::Gzip,
                        "ascii" | "text" | "txt" => Encoding::Ascii,
                        "bzip2" | "bz2" => Encoding::Bzip2,
                        _ => Encoding::Unsupported,
                    };
                }
                "data file" | "datafile" => {
                    if val.eq_ignore_ascii_case("LIST") {
                        data_file_list = true;
                    } else {
                        data_file = Some(resolve_nrrd_data_path(&parent, val, true)?);
                    }
                }
                "byte skip" | "byteskip" => {
                    byte_skip = val.parse().map_err(|_| {
                        BioFormatsError::Format(format!("NRRD: invalid byte skip value {val:?}"))
                    })?;
                }
                "line skip" | "lineskip" => {
                    line_skip = val.parse().map_err(|_| {
                        BioFormatsError::Format(format!("NRRD: invalid line skip value {val:?}"))
                    })?;
                }
                _ => {
                    extra.insert(key, val.to_string());
                }
            }
        }
    }

    Ok(NrrdHeader {
        pixel_type,
        dimension,
        sizes,
        kinds,
        space_directions,
        pixel_sizes,
        pixel_size_units,
        endian: little_endian,
        encoding,
        data_file,
        data_files,
        data_offset,
        byte_skip,
        line_skip,
        extra,
    })
}

/// Explicit domain axes disambiguate small scalar stacks. For unlabeled
/// data retain Bio-Formats' leading 2..=16 component heuristic.
fn leading_components(hdr: &NrrdHeader) -> bool {
    if hdr.sizes.len() < 3 {
        return false;
    }
    match hdr.kinds.first().map(String::as_str) {
        Some("domain" | "space" | "time") => false,
        Some(
            "rgb-color" | "rgba-color" | "vector" | "list" | "color" | "complex" | "scalar"
            | "3-color" | "4-color" | "3-vector" | "2-vector" | "4-vector",
        ) => true,
        _ if hdr.space_directions.len() == hdr.sizes.len() => !hdr.space_directions[0],
        _ => (2..=16).contains(&hdr.sizes[0]),
    }
}

fn derive_axes(hdr: &NrrdHeader) -> Result<NrrdAxes> {
    let first = usize::from(leading_components(hdr));
    let size = |axis| hdr.sizes.get(axis).copied().unwrap_or(1);
    let time_first = hdr.kinds.get(first + 2).is_some_and(|k| k == "time");
    let time_start = first + if time_first { 2 } else { 3 };
    // Keep trailing dimensions addressable in their physical order.
    let size_t = hdr
        .sizes
        .iter()
        .skip(time_start)
        .try_fold(1u32, |n, &v| n.checked_mul(v))
        .ok_or_else(|| BioFormatsError::InvalidData("NRRD: frame count overflow".into()))?;
    Ok(NrrdAxes {
        size_x: size(first),
        size_y: size(first + 1),
        size_z: if time_first { 1 } else { size(first + 2) },
        size_c: if first == 1 { size(0) } else { 1 },
        size_t,
    })
}

fn total_sample_count(sizes: &[u32]) -> Result<usize> {
    sizes.iter().try_fold(1usize, |acc, size| {
        acc.checked_mul(*size as usize)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: total sample count overflow".into()))
    })
}

fn parse_nrrd_pixel_size(value: &str) -> Option<f64> {
    let size = value.trim();
    let spacing = if size.starts_with('(') && size.ends_with(')') {
        size[1..size.len() - 1]
            .split(',')
            .try_fold(0f64, |norm, component| {
                Some(norm.hypot(component.trim().parse::<f64>().ok()?))
            })?
    } else {
        size.parse::<f64>().ok()?.abs()
    };
    (spacing.is_finite() && spacing > 0.0).then_some(spacing)
}

// Detached gzip/bzip2 payloads are decoded by the NRRD encoding layer.
// Inline data still needs the outer wrapper removed before parsing.
fn open_payload(path: &Path, hdr: &NrrdHeader) -> Result<InputFile> {
    if (hdr.data_file.is_some() || !hdr.data_files.is_empty())
        && matches!(hdr.encoding, Encoding::Gzip | Encoding::Bzip2)
    {
        Ok(File::open(path)?.into())
    } else {
        Ok(InputFile::open(path)?)
    }
}

fn data_start_offset(path: &Path, base: u64, hdr: &NrrdHeader) -> Result<u64> {
    let bad_skip = || BioFormatsError::InvalidData("NRRD: invalid byte skip".into());
    if hdr.byte_skip == -1 && hdr.encoding == Encoding::Raw {
        // Each data file ends with an equal share of the raw array.
        let files = hdr.data_files.len().max(1);
        let samples = total_sample_count(&hdr.sizes)?;
        if !samples.is_multiple_of(files) {
            return Err(bad_skip());
        }
        let bytes = (samples / files)
            .checked_mul(hdr.pixel_type.bytes_per_sample())
            .ok_or_else(bad_skip)?;
        return InputFile::open(path)?
            .len()?
            .checked_sub(bytes as u64)
            .filter(|&start| start >= base)
            .ok_or_else(bad_skip);
    }
    let compressed = matches!(hdr.encoding, Encoding::Gzip | Encoding::Bzip2);
    // NRRDReader.readGZIPPlane: safeSkip(fis, offset) skips nothing for a
    // negative "byte skip", so `-1` on gzip data reads from the stream start.
    let skip = if compressed && hdr.byte_skip == -1 {
        0
    } else {
        u64::try_from(hdr.byte_skip).map_err(|_| bad_skip())?
    };
    let mut offset = base;
    if hdr.line_skip > 0 {
        let mut file = BufReader::new(open_payload(path, hdr)?);
        file.seek(SeekFrom::Start(base))?;
        for _ in 0..hdr.line_skip {
            let bytes = file.skip_until(b'\n')?;
            if bytes == 0 {
                return Err(BioFormatsError::InvalidData(
                    "NRRD line skip exceeds data length".into(),
                ));
            }
            offset += bytes as u64;
        }
    }
    // Line skips precede decompression. Byte skips apply to decoded bytes.
    if compressed {
        Ok(offset)
    } else {
        offset.checked_add(skip).ok_or_else(bad_skip)
    }
}

// ---- reader -----------------------------------------------------------------

struct CompressedStream {
    path: PathBuf,
    position: u64,
    decoder: Box<dyn Read + Send + Sync>,
}

fn decoder(file: InputFile, hdr: &NrrdHeader) -> Result<Box<dyn Read + Send + Sync>> {
    let mut reader: Box<dyn Read + Send + Sync> = match hdr.encoding {
        Encoding::Gzip => Box::new(flate2::read::MultiGzDecoder::new(file)),
        Encoding::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(file)),
        _ => unreachable!(),
    };
    // A negative skip (`-1`) skips nothing, as Java's safeSkip.
    let skip = u64::try_from(hdr.byte_skip).unwrap_or(0);
    if skip > 0 && std::io::copy(&mut reader.by_ref().take(skip), &mut std::io::sink())? != skip {
        return Err(BioFormatsError::InvalidData(
            "NRRD byte skip exceeds decoded stream".into(),
        ));
    }
    Ok(reader)
}

pub struct NrrdReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    header: Option<NrrdHeader>,
    stream: Option<CompressedStream>,
}

impl NrrdReader {
    pub fn new() -> Self {
        NrrdReader {
            path: None,
            meta: None,
            header: None,
            stream: None,
        }
    }

    fn read_region(&mut self, plane_index: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let hdr = self
            .header
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let header_path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        validate_region("NRRD", meta.size_x, meta.size_y, x, y, w, h)?;
        // Both XYZT and CXYZT store each plane contiguously, with C fastest.
        let bpp = meta.pixel_type.bytes_per_sample() * meta.size_c as usize;
        let stride = (meta.size_x as usize)
            .checked_mul(bpp)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: row size overflow".into()))?;
        let plane_bytes = stride
            .checked_mul(meta.size_y as usize)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: plane size overflow".into()))?;
        let one_per_plane = hdr.data_files.len() == meta.image_count as usize;
        let (path, plane) = if one_per_plane {
            (&hdr.data_files[plane_index as usize], 0)
        } else {
            (
                hdr.data_file.as_ref().unwrap_or(header_path),
                plane_index as usize,
            )
        };
        let external = one_per_plane || hdr.data_file.is_some();
        let base = if external { 0 } else { hdr.data_offset };
        let plane_start = plane
            .checked_mul(plane_bytes)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: plane offset overflow".into()))?;
        // Text samples have variable lengths. A LIST with arbitrary file
        // boundaries likewise requires joining payloads before selecting rows.
        if hdr.encoding == Encoding::Ascii || (!one_per_plane && !hdr.data_files.is_empty()) {
            let bytes = if !one_per_plane && !hdr.data_files.is_empty() {
                let total = total_sample_count(&hdr.sizes)?
                    .checked_mul(meta.pixel_type.bytes_per_sample())
                    .ok_or_else(|| {
                        BioFormatsError::InvalidData("NRRD: byte count overflow".into())
                    })?;
                let mut all = Vec::new();
                for source in &hdr.data_files {
                    if all.len() == total {
                        break;
                    }
                    all.append(&mut self.read_nrrd_payload(source, 0, hdr, total - all.len())?);
                }
                all
            } else {
                let end = plane_start
                    .checked_add(plane_bytes)
                    .ok_or_else(|| BioFormatsError::InvalidData("NRRD: offset overflow".into()))?;
                self.read_nrrd_payload(path, base, hdr, end)?
            };
            let full = bytes.get(plane_start..).ok_or_else(|| {
                BioFormatsError::InvalidData("NRRD: data is shorter than expected".into())
            })?;
            return crop_full_plane("NRRD", full, meta, meta.size_c as usize, x, y, w, h);
        }
        let start = data_start_offset(path, base, hdr)?;
        let offset = plane_start
            .checked_add(y as usize * stride + x as usize * bpp)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: region offset overflow".into()))?
            as u64;
        let width = w as usize * bpp;
        let len = width * h as usize;
        let row_bytes = if width == stride { len } else { width };
        let expected = if one_per_plane {
            plane_bytes
        } else {
            plane_bytes * meta.image_count as usize
        };
        let mut out = Vec::new();
        match hdr.encoding {
            Encoding::Raw => {
                let mut file = open_payload(path, hdr)?;
                if file.len()?.saturating_sub(start) < expected as u64 {
                    return Err(BioFormatsError::InvalidData(
                        "NRRD: data is shorter than expected".into(),
                    ));
                }
                out.try_reserve_exact(len)
                    .map_err(|_| BioFormatsError::InvalidData("NRRD: region too large".into()))?;
                out.resize(len, 0);
                for (i, row) in out.chunks_exact_mut(row_bytes).enumerate() {
                    let pos = start
                        .checked_add(offset)
                        .and_then(|v| v.checked_add((i * stride) as u64))
                        .ok_or_else(|| {
                            BioFormatsError::InvalidData("NRRD: raw offset overflow".into())
                        })?;
                    file.seek(SeekFrom::Start(pos))?;
                    file.read_exact(row)?;
                }
            }
            Encoding::Gzip | Encoding::Bzip2 => {
                // Track the actual decompressed byte offset so partial rows,
                // skipped planes and backwards reads all start at the right byte.
                let mut stream = match self.stream.take() {
                    Some(stream) if stream.path == *path && stream.position <= offset => stream,
                    _ => {
                        let mut file = open_payload(path, hdr)?;
                        file.seek(SeekFrom::Start(start))?;
                        CompressedStream {
                            path: path.clone(),
                            position: 0,
                            decoder: decoder(file, hdr)?,
                        }
                    }
                };
                // Grow only as data arrives, even for an implausibly large header.
                for i in 0..len / row_bytes {
                    let pos = offset.checked_add((i * stride) as u64).ok_or_else(|| {
                        BioFormatsError::InvalidData("NRRD: compressed offset overflow".into())
                    })?;
                    let skip = pos - stream.position;
                    if skip > 0
                        && std::io::copy(
                            &mut stream.decoder.by_ref().take(skip),
                            &mut std::io::sink(),
                        )? != skip
                    {
                        return Err(BioFormatsError::InvalidData(
                            "NRRD: compressed payload is shorter than expected".into(),
                        ));
                    }
                    let n = stream
                        .decoder
                        .by_ref()
                        .take(row_bytes as u64)
                        .read_to_end(&mut out)?;
                    if n != row_bytes {
                        return Err(BioFormatsError::InvalidData(
                            "NRRD: compressed payload is shorter than expected".into(),
                        ));
                    }
                    stream.position = pos + n as u64;
                }
                // Let the decoder validate the final member checksum.
                if stream.position == expected as u64 {
                    let _ = stream.decoder.read(&mut [0u8; 1])?;
                } else {
                    self.stream = Some(stream);
                }
            }
            _ => {
                return Err(BioFormatsError::UnsupportedFormat(
                    "NRRD: unsupported encoding".into(),
                ))
            }
        }
        Ok(out)
    }

    fn read_nrrd_payload(
        &self,
        data_path: &Path,
        base_offset: u64,
        hdr: &NrrdHeader,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let mut f = open_payload(data_path, hdr)?;
        let data_start = data_start_offset(data_path, base_offset, hdr)?;

        let data = match hdr.encoding {
            Encoding::Raw | Encoding::Gzip | Encoding::Bzip2 => {
                f.seek(SeekFrom::Start(data_start))?;
                let mut reader: Box<dyn Read> = if hdr.encoding == Encoding::Raw {
                    Box::new(f)
                } else {
                    decoder(f, hdr)?
                };
                let mut bytes = Vec::new();
                reader
                    .by_ref()
                    .take(max_bytes as u64)
                    .read_to_end(&mut bytes)?;
                bytes
            }
            Encoding::Ascii => {
                // Parse whitespace-separated numbers
                f.seek(SeekFrom::Start(data_start))
                    .map_err(BioFormatsError::Io)?;
                let mut text = String::new();
                f.read_to_string(&mut text).map_err(BioFormatsError::Io)?;
                let bps = self
                    .meta
                    .as_ref()
                    .ok_or(BioFormatsError::NotInitialized)?
                    .pixel_type
                    .bytes_per_sample();
                let pixel_type = self
                    .meta
                    .as_ref()
                    .ok_or(BioFormatsError::NotInitialized)?
                    .pixel_type;
                let samples = max_bytes / bps.max(1);
                let mut buf = Vec::new();
                for token in text.split_ascii_whitespace().take(samples) {
                    macro_rules! parse {
                        ($ty:ty) => {{
                            let v = token.parse::<$ty>().map_err(|_| {
                                BioFormatsError::InvalidData("NRRD: malformed ASCII sample".into())
                            })?;
                            buf.extend_from_slice(&if hdr.endian {
                                v.to_le_bytes()
                            } else {
                                v.to_be_bytes()
                            });
                        }};
                    }
                    match pixel_type {
                        PixelType::Uint8 | PixelType::Bit => parse!(u8),
                        PixelType::Uint16 => parse!(u16),
                        PixelType::Uint32 => parse!(u32),
                        PixelType::Int8 => parse!(i8),
                        PixelType::Int16 => parse!(i16),
                        PixelType::Int32 => parse!(i32),
                        PixelType::Float32 => parse!(f32),
                        PixelType::Float64 => parse!(f64),
                    }
                }
                if buf.len() != max_bytes && hdr.data_files.len() <= 1 {
                    return Err(BioFormatsError::InvalidData(
                        "NRRD: ASCII data is shorter than expected".into(),
                    ));
                }
                buf
            }
            Encoding::Unsupported => {
                return Err(BioFormatsError::UnsupportedFormat(
                    "NRRD: unsupported encoding".into(),
                ));
            }
        };
        Ok(data)
    }
}

#[cfg(test)]
mod sidecar_path_tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn tmp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_nrrd_{name}_{nanos}.nrrd"))
    }

    #[test]
    fn ascii_payload_rejects_truncated_samples() {
        let path = tmp_path("truncated_ascii");
        std::fs::write(
            &path,
            b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 3 1\nencoding: ascii\n\n1 2",
        )
        .unwrap();

        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        let err = reader
            .open_bytes(0)
            .expect_err("truncated ASCII payload should be rejected");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("shorter"))
        );
    }

    #[test]
    fn ascii_payload_rejects_malformed_samples() {
        let path = tmp_path("malformed_ascii");
        std::fs::write(
            &path,
            b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 3 1\nencoding: ascii\n\n1 nope 3",
        )
        .unwrap();

        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        let err = reader
            .open_bytes(0)
            .expect_err("malformed ASCII payload should be rejected");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("malformed"))
        );
    }

    #[test]
    fn unsupported_type_rejects_like_java() {
        let path = tmp_path("unsupported_type");
        std::fs::write(
            &path,
            b"NRRD0004\ntype: block\ndimension: 2\nsizes: 1 1\nencoding: raw\n\n\0",
        )
        .unwrap();

        let mut reader = NrrdReader::new();
        let err = reader
            .set_id(&path)
            .expect_err("unsupported NRRD type should be rejected");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::Format(message) if message.contains("Unsupported data type"))
        );
    }

    #[test]
    fn interleaved_region_reads_cross_planes_and_rewind() {
        let data: Vec<u8> = (0..36).collect();
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(&data).unwrap();
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz.write_all(&data).unwrap();
        for (encoding, payload) in [
            ("raw", data.clone()),
            ("gz", gzip.finish().unwrap()),
            ("bz2", bz.finish().unwrap()),
        ] {
            let path = tmp_path(encoding);
            let mut bytes = format!("NRRD0004\ntype: uint8\ndimension: 4\nsizes: 3 2 2 3\nencoding: {encoding}\nspace directions: none (0, -2, 0) (3, 0, 0) (0,0,4)\nspace units: \"mm\" \"mm\" \"mm\"\n\n").into_bytes();
            bytes.extend(payload);
            std::fs::write(&path, bytes).unwrap();
            let mut reader = NrrdReader::new();
            reader.set_id(&path).unwrap();
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].physical_size_x, Some(2.0));
            assert_eq!(ome.images[0].physical_size_y, Some(3.0));
            assert_eq!(ome.images[0].physical_size_z_unit.as_deref(), Some("mm"));
            assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [3, 4, 5]);
            assert_eq!(
                reader.open_bytes_region(2, 0, 0, 1, 2).unwrap(),
                [24, 25, 26, 30, 31, 32]
            );
            assert_eq!(reader.open_bytes(1).unwrap(), data[12..24]);
            assert_eq!(reader.open_bytes(2).unwrap(), data[24..]);
            assert!(reader.open_bytes_region(0, 1, 0, 2, 1).is_err());
            reader.close().unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn inline_prefix_and_end_relative_raw_offsets() {
        for (encoding, skip) in [("raw", 2), ("raw", -1), ("gzip", 2)] {
            let path = tmp_path("prefix");
            let mut bytes=format!("NRRD0004\ntype: uint8\ndimension: 2\nsizes: 2 2\nencoding: {encoding}\nline skip: 1\nbyte skip: {skip}\n\nignored\n").into_bytes();
            let payload = [200, 201, 1, 2, 3, 4];
            if encoding == "gzip" {
                let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
                gzip.write_all(&payload).unwrap();
                bytes.extend(gzip.finish().unwrap());
            } else {
                bytes.extend(payload);
            }
            std::fs::write(&path, bytes).unwrap();
            let mut reader = NrrdReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes_region(0, 0, 1, 2, 1).unwrap(), [3, 4]);
            assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4]);
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn detached_ascii_samples_preserve_sign_and_declared_order() {
        let raw = tmp_path("signed").with_extension("raw");
        let path = raw.with_extension("nhdr");
        std::fs::write(&raw, "-2 4660").unwrap();
        std::fs::write(&path, format!("NRRD0004\ntype: int16\ndimension: 2\nsizes: 2 1\nencoding: ascii\nendian: big\ndata file: {}\n",raw.file_name().unwrap().to_string_lossy())).unwrap();
        let mut reader = NrrdReader::new();
        assert!(reader.is_this_type_by_name(&raw));
        reader.set_id(&raw).unwrap();
        assert_eq!(reader.metadata().pixel_type, PixelType::Int16);
        assert_eq!(reader.open_bytes(0).unwrap(), [255, 254, 18, 52]);
        std::fs::remove_file(&raw).unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unknown_space_units_fall_back_to_micrometres_like_java() {
        // glencoe/version4/dt-helix.nhdr: `space units: "microns" ...` is not a
        // UnitsLength symbol, so Java stores the spacing in micrometres.
        let path = tmp_path("space_units_microns");
        let mut bytes = b"NRRD0004\ntype: uint8\ndimension: 3\nsizes: 2 1 1\nencoding: raw\nspace dimension: 3\nspace directions: (0.5,0,0) (0,0.5,0) (0,0,2.0)\nspace units: \"microns\" \"mm\" \"microns\"\n\n".to_vec();
        bytes.extend_from_slice(&[1, 2]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, Some(0.5));
        assert_eq!(img.physical_size_x_unit, None);
        assert_eq!(img.physical_size_y_unit.as_deref(), Some("mm"));
        assert_eq!(img.physical_size_z_unit, None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn gzip_byte_skip_minus_one_reads_from_stream_start_like_java() {
        // Real DWI headers (e.g. NA-MIC 01011-dwi.nhdr) pair `encoding: gzip`
        // with `byteskip: -1`; Java's safeSkip ignores the negative skip.
        let path = tmp_path("gzip_byteskip_minus_one");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&[1, 2, 3, 4, 5, 6]).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut bytes =
            b"NRRD0005\ntype: uint8\ndimension: 2\nsizes: 3 2\nencoding: gzip\nbyteskip: -1\n\n"
                .to_vec();
        bytes.extend_from_slice(&compressed);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [5, 6]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn detached_gzip_payload_is_decoded_once() {
        let dir = tempfile::tempdir().unwrap();
        let header = dir.path().join("scan.nhdr");
        std::fs::write(
            &header,
            b"NRRD0005\ntype: uint8\ndimension: 2\nsizes: 3 2\nencoding: gzip\ndata file: scan.raw.gz\n\n",
        )
        .unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&[1, 2, 3, 4, 5, 6]).unwrap();
        std::fs::write(dir.path().join("scan.raw.gz"), encoder.finish().unwrap()).unwrap();

        let mut reader = crate::ImageReader::open(&header).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [5, 6]);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn gzip_region_nonzero_y_uses_relative_rows() {
        let path = tmp_path("gzip_region_nonzero_y");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&[1, 2, 3, 4, 5, 6]).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut bytes =
            b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 3 2\nencoding: gzip\n\n".to_vec();
        bytes.extend_from_slice(&compressed);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 0, 2, 1).unwrap(), vec![2, 3]);
        assert_eq!(reader.open_bytes_region(0, 0, 1, 2, 1).unwrap(), [4, 5]);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6]);
        std::fs::remove_file(&path).ok();
    }
}

impl Default for NrrdReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for NrrdReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "nrrd" | "nhdr"))
            .unwrap_or(false)
            || detached_header(path).is_some()
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(b"NRRD")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let (path, hdr) = if let Some(pair) = detached_header(path) {
            pair
        } else {
            (path.to_path_buf(), parse_nrrd_header(path)?)
        };

        let axes = derive_axes(&hdr)?;
        let image_count = axes
            .size_z
            .checked_mul(axes.size_t)
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: image count overflow".into()))?;
        if hdr.sizes.is_empty()
            || hdr.sizes.contains(&0)
            || (hdr.dimension != 0 && hdr.dimension != hdr.sizes.len())
        {
            return Err(BioFormatsError::Format(
                "NRRD: invalid dimensions or sizes".into(),
            ));
        }
        total_sample_count(&hdr.sizes)?
            .checked_mul(hdr.pixel_type.bytes_per_sample())
            .ok_or_else(|| BioFormatsError::InvalidData("NRRD: byte count overflow".into()))?;

        let mut series_metadata: HashMap<String, MetadataValue> = hdr
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), MetadataValue::String(v.clone())))
            .collect();
        series_metadata.insert(
            "nrrd_dimension".into(),
            MetadataValue::Int(hdr.dimension as i64),
        );
        if !hdr.kinds.is_empty() {
            series_metadata.insert(
                "nrrd_kinds".into(),
                MetadataValue::String(hdr.kinds.join(" ")),
            );
        }
        if !hdr.space_directions.is_empty() {
            series_metadata.insert(
                "nrrd_space_directions".into(),
                MetadataValue::String(
                    hdr.space_directions
                        .iter()
                        .map(|has_direction| if *has_direction { "space" } else { "none" })
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
            );
        }
        if !hdr.pixel_sizes.is_empty() {
            series_metadata.insert(
                "nrrd_pixel_sizes".into(),
                MetadataValue::String(hdr.pixel_sizes.join(" ")),
            );
        }
        if !hdr.pixel_size_units.is_empty() {
            series_metadata.insert(
                "nrrd_pixel_size_units".into(),
                MetadataValue::String(hdr.pixel_size_units.join(" ")),
            );
        }
        let first =
            usize::from(leading_components(&hdr) && hdr.pixel_sizes.len() == hdr.sizes.len());
        for (i, key) in ["physical_size_x", "physical_size_y", "physical_size_z"]
            .iter()
            .enumerate()
        {
            if hdr
                .kinds
                .get(usize::from(leading_components(&hdr)) + i)
                .is_some_and(|k| k == "time")
            {
                continue;
            }
            if let Some(v) = hdr
                .pixel_sizes
                .get(first + i)
                .and_then(|s| parse_nrrd_pixel_size(s))
            {
                series_metadata.insert((*key).into(), MetadataValue::Float(v));
            }
        }
        if hdr.byte_skip != 0 {
            series_metadata.insert("nrrd_byte_skip".into(), MetadataValue::Int(hdr.byte_skip));
        }
        if hdr.line_skip != 0 {
            series_metadata.insert(
                "nrrd_line_skip".into(),
                MetadataValue::Int(hdr.line_skip as i64),
            );
        }

        let bps = (hdr.pixel_type.bytes_per_sample() * 8) as u8;
        self.meta = Some(ImageMetadata {
            size_x: axes.size_x,
            size_y: axes.size_y,
            size_z: axes.size_z,
            size_c: axes.size_c,
            size_t: axes.size_t,
            pixel_type: hdr.pixel_type,
            bits_per_pixel: (bps).into(),
            image_count,
            // NRRDReader.java fixes dimensionOrder = "XYCZT" (initFile line 277).
            dimension_order: DimensionOrder::XYCZT,
            // NRRDReader.java: m.rgb = getSizeC() > 1 (initFile line 368). Any
            // multi-component leading axis is an interleaved RGB-like channel.
            is_rgb: axes.size_c > 1,
            is_interleaved: true,
            is_indexed: false,
            // Honor the NRRD `endian:` header field exactly as Java does
            // (m.littleEndian = v.equals("little")). We return the raw bytes in
            // their on-disk order without swapping, so this flag is the byte
            // order callers actually receive. Default is little-endian when the
            // header omits `endian:` (single-byte types never declare it).
            is_little_endian: hdr.endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.header = Some(hdr);
        self.path = Some(path);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.header = None;
        self.stream = None;
        Ok(())
    }
    fn series_count(&self) -> usize {
        1
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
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
        self.read_region(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.read_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::OmeMetadata;
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        // Java's MetadataTools.populatePixels sets the OME Image name to the
        // dataset file name (e.g. "dt-helix.nrrd").
        if let Some(name) = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            if let Some(img) = ome.images.get_mut(0) {
                img.name = Some(name.to_string());
            }
        }
        if let Some(img) = ome.images.get_mut(0) {
            let get_f = |key: &str| match meta.series_metadata.get(key) {
                Some(MetadataValue::Float(v)) => Some(*v),
                Some(MetadataValue::Int(v)) => Some(*v as f64),
                _ => None,
            };
            img.physical_size_x = get_f("physical_size_x");
            img.physical_size_y = get_f("physical_size_y");
            img.physical_size_z = get_f("physical_size_z");
            // FormatTools.getPhysicalSize(value, unit): a unit UnitsLength.fromString
            // rejects (e.g. "microns") falls back to micrometres.
            let units = &self.header.as_ref()?.pixel_size_units;
            let unit = |i: usize| {
                units
                    .get(i)
                    .filter(|u| {
                        crate::common::ome_metadata::microns_per_unit(u).is_some()
                            || matches!(u.as_str(), "pixel" | "reference frame")
                    })
                    .cloned()
            };
            img.physical_size_x_unit = unit(0);
            img.physical_size_y_unit = unit(1);
            img.physical_size_z_unit = unit(2);
        }
        Some(ome)
    }
}

// ---- writer -----------------------------------------------------------------

pub struct NrrdWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl NrrdWriter {
    pub fn new() -> Self {
        NrrdWriter {
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for NrrdWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn nrrd_type_str(pt: PixelType) -> &'static str {
    match pt {
        PixelType::Int8 => "int8",
        PixelType::Uint8 | PixelType::Bit => "uint8",
        PixelType::Int16 => "int16",
        PixelType::Uint16 => "uint16",
        PixelType::Int32 => "int32",
        PixelType::Uint32 => "uint32",
        PixelType::Float32 => "float",
        PixelType::Float64 => "double",
    }
}

impl FormatWriter for NrrdWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "nrrd" | "nhdr"))
            .unwrap_or(false)
    }
    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if meta.size_c.max(1) > 1 && !meta.is_rgb {
            return Err(BioFormatsError::UnsupportedFormat(
                "NRRD writer cannot safely preserve non-RGB C planes with the current plane API"
                    .into(),
            ));
        }
        if meta.is_rgb && !matches!(meta.size_c, 3 | 4) {
            return Err(BioFormatsError::UnsupportedFormat(
                "NRRD writer supports RGB planes only when size_c is 3 or 4".into(),
            ));
        }
        self.meta = Some(meta.clone());
        Ok(())
    }
    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        self.path = Some(path.to_path_buf());
        self.planes.clear();
        Ok(())
    }
    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "NRRD",
            meta,
            self.planes.len(),
            plane_index,
            data.len(),
        )?;
        let mut plane = crate::common::writer::to_interleaved_samples(meta, data)?;
        if !meta.is_little_endian && meta.pixel_type.bytes_per_sample() > 1 {
            for word in plane.chunks_exact_mut(meta.pixel_type.bytes_per_sample()) {
                word.reverse();
            }
        }
        self.planes.push(plane);
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let _path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("NRRD", meta, self.planes.len())?;
        let meta = self.meta.take().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.take().ok_or(BioFormatsError::NotInitialized)?;
        let f = File::create(&path).map_err(BioFormatsError::Io)?;
        let mut w = std::io::BufWriter::new(f);

        let size_z = meta.size_z.max(1);
        let size_t = meta.size_t.max(1);
        let bps = meta.pixel_type.bytes_per_sample();

        writeln!(w, "NRRD0004").map_err(BioFormatsError::Io)?;
        writeln!(w, "type: {}", nrrd_type_str(meta.pixel_type)).map_err(BioFormatsError::Io)?;
        let mut sizes = Vec::new();
        let mut kinds = Vec::new();
        if meta.is_rgb {
            sizes.push(meta.size_c);
            kinds.push(if meta.size_c == 3 {
                "RGB-color"
            } else {
                "RGBA-color"
            });
        }
        sizes.extend([meta.size_x, meta.size_y]);
        kinds.extend(["domain", "domain"]);
        if size_z > 1 || size_t > 1 {
            sizes.push(size_z);
            kinds.push("domain");
        }
        if size_t > 1 {
            sizes.push(size_t);
            kinds.push("time");
        }
        writeln!(w, "dimension: {}", sizes.len())?;
        writeln!(
            w,
            "sizes: {}",
            sizes
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )?;
        writeln!(w, "kinds: {}", kinds.join(" "))?;
        if bps > 1 {
            writeln!(w, "endian: little").map_err(BioFormatsError::Io)?;
        }
        writeln!(w, "encoding: raw").map_err(BioFormatsError::Io)?;
        writeln!(w).map_err(BioFormatsError::Io)?; // blank line → inline data

        let t_fast = matches!(
            meta.dimension_order,
            DimensionOrder::XYTCZ | DimensionOrder::XYTZC | DimensionOrder::XYCTZ
        );
        for t in 0..size_t {
            for z in 0..size_z {
                let index = if t_fast {
                    z * size_t + t
                } else {
                    t * size_z + z
                };
                w.write_all(&self.planes[index as usize])?;
            }
        }
        w.flush().map_err(BioFormatsError::Io)?;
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_nrrd_{nanos}_{name}"))
    }

    #[test]
    fn detached_data_file_strips_leading_directory_like_java() {
        let dir = temp_path("java_data_file_dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let path = dir.join("image.nhdr");
        std::fs::write(
            &path,
            b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 2 1\nencoding: raw\ndata file: sub/pixels.raw\n",
        )
        .unwrap();
        std::fs::write(dir.join("sub").join("pixels.raw"), [1, 2]).unwrap();
        std::fs::write(dir.join("pixels.raw"), [9, 8]).unwrap();

        let mut reader = NrrdReader::new();
        reader.set_id(&path).unwrap();
        let plane = reader.open_bytes(0).unwrap();

        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(plane, vec![9, 8]);
    }

    #[test]
    fn detached_list_rejects_parent_escape() {
        let dir = temp_path("escape_list");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.nhdr");
        std::fs::write(
            &path,
            b"NRRD0004\ntype: uint8\ndimension: 3\nsizes: 1 1 2\nencoding: raw\ndata file: LIST\nplane0.raw\n../plane1.raw\n",
        )
        .unwrap();

        let err = parse_nrrd_header(&path).unwrap_err();

        assert!(
            matches!(err, BioFormatsError::UnsupportedFormat(ref message) if message.contains("must stay within"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn header_rejects_malformed_dimension_sizes_and_skips() {
        let cases: &[(&str, &[u8], &str)] = &[
            (
                "bad_dimension",
                b"NRRD0004\ntype: uint8\ndimension: nope\nsizes: 1 1\nencoding: raw\n\n",
                "invalid dimension",
            ),
            (
                "bad_size",
                b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 1 nope\nencoding: raw\n\n",
                "invalid size",
            ),
            (
                "bad_byte_skip",
                b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 1 1\nencoding: raw\nbyte skip: nope\n\n",
                "invalid byte skip",
            ),
            (
                "bad_line_skip",
                b"NRRD0004\ntype: uint8\ndimension: 2\nsizes: 1 1\nencoding: raw\nline skip: nope\n\n",
                "invalid line skip",
            ),
        ];

        for (name, bytes, expected) in cases {
            let path = temp_path(name);
            std::fs::write(&path, bytes).unwrap();
            let err = parse_nrrd_header(&path).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{name}: unexpected error: {err}"
            );
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn small_scalar_time_fast_stack_and_planar_rgb_round_trip() {
        let path = temp_path("axes");
        let mut writer = NrrdWriter::new();
        let mut reader = NrrdReader::new();
        let mut meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_c: 1,
            size_z: 2,
            size_t: 2,
            image_count: 4,
            pixel_type: PixelType::Uint8,
            dimension_order: DimensionOrder::XYTCZ,
            ..Default::default()
        };
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        for i in 0..4 {
            writer.save_bytes(i, &[i as u8; 2]).unwrap();
        }
        writer.close().unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_z, 2);
        assert_eq!(reader.metadata().size_t, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), [2, 2]);
        assert_eq!(reader.open_bytes(2).unwrap(), [1, 1]);
        reader.close().unwrap();
        meta.is_rgb = true;
        meta.is_interleaved = false;
        meta.size_c = 3;
        meta.size_z = 1;
        meta.size_t = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint16;
        meta.is_little_endian = false;
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer
            .save_bytes(0, &[0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6])
            .unwrap();
        writer.close().unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            [1, 0, 3, 0, 5, 0, 2, 0, 4, 0, 6, 0]
        );
        let _ = std::fs::remove_file(path);
    }
}
