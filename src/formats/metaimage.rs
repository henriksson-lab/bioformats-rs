//! MetaImage MHA/MHD reader and writer (ITK/VTK format).
//!
//! `.mha` = inline (header + data in same file)
//! `.mhd` = detached header; data in a separate `.raw` (or `.zraw`) file

use crate::common::io::InputFile;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::path::confined_join;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;
use crate::common::writer::FormatWriter;

fn meta_pixel_type(s: &str) -> Result<PixelType> {
    let ty = match s.to_ascii_uppercase().as_str() {
        "MET_CHAR" => PixelType::Int8,
        "MET_UCHAR" => PixelType::Uint8,
        "MET_SHORT" => PixelType::Int16,
        "MET_USHORT" => PixelType::Uint16,
        "MET_INT" => PixelType::Int32,
        "MET_UINT" => PixelType::Uint32,
        "MET_FLOAT" => PixelType::Float32,
        "MET_DOUBLE" => PixelType::Float64,
        _ => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "MetaImage: unsupported ElementType {s}"
            )));
        }
    };
    Ok(ty)
}

fn meta_type_str(pt: PixelType) -> &'static str {
    match pt {
        PixelType::Int8 => "MET_CHAR",
        PixelType::Uint8 | PixelType::Bit => "MET_UCHAR",
        PixelType::Int16 => "MET_SHORT",
        PixelType::Uint16 => "MET_USHORT",
        PixelType::Int32 => "MET_INT",
        PixelType::Uint32 => "MET_UINT",
        PixelType::Float32 => "MET_FLOAT",
        PixelType::Float64 => "MET_DOUBLE",
    }
}

fn parse_meta_scalar<T>(value: &str, field: &str) -> Result<T>
where
    T: std::str::FromStr,
{
    value.parse().map_err(|_| {
        BioFormatsError::Format(format!(
            "MetaImage: invalid numeric value for {field}: {value}"
        ))
    })
}

fn parse_meta_sizes(value: &str) -> Result<Vec<u32>> {
    value
        .split_ascii_whitespace()
        .map(|s| parse_meta_scalar(s, "DimSize"))
        .collect()
}

/// How the pixel data is stored across files (MetaIO `ElementDataFile`).
#[derive(Clone)]
enum DataLayout {
    /// `LOCAL`: data follows the header in the same file.
    Local,
    /// A single detached file (one path, all planes packed sequentially).
    Single(String),
    /// `LIST`: one file per slice.
    PerSlice(Vec<String>),
    Numbered(NumberedSlices),
}

struct MhdHeader {
    ndims: usize,
    sizes: Vec<u32>,
    channels: u32,
    pixel_type: PixelType,
    little_endian: bool,
    compressed: bool,
    layout: Option<DataLayout>,
    data_offset: u64,
    /// MetaIO `HeaderSize`: bytes to skip in the detached data file before the
    /// pixels. `None` if unspecified, `Some(-1)` for auto (skip = fileLen -
    /// dataLen), `Some(n>=0)` for an explicit byte count.
    header_size: Option<i64>,
    extra: HashMap<String, String>,
}

fn parse_mhd(path: &Path) -> Result<MhdHeader> {
    let f = InputFile::open(path)?;
    let mut reader = BufReader::new(f);

    let mut ndims = 3usize;
    let mut sizes: Vec<u32> = Vec::new();
    let mut channels = 1u32;
    let mut pixel_type = PixelType::Uint8;
    let mut little_endian = true;
    let mut compressed = false;
    let mut layout: Option<DataLayout> = None;
    let mut data_offset = 0u64;
    let mut header_size: Option<i64> = None;
    let mut extra: HashMap<String, String> = HashMap::new();

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(BioFormatsError::Io)?;
        if n == 0 {
            break;
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }

        if let Some(eq) = trimmed.find('=') {
            let key = trimmed[..eq].trim().to_ascii_uppercase();
            let val = trimmed[eq + 1..].trim();

            match key.as_str() {
                "NDIMS" | "NIMS" | "OBJECTTYPE" => {
                    if key == "NDIMS" {
                        ndims = parse_meta_scalar(val, "NDims")?;
                    }
                }
                "DIMSIZE" | "DIM_SIZE" => {
                    sizes = parse_meta_sizes(val)?;
                }
                "ELEMENTTYPE" => pixel_type = meta_pixel_type(val)?,
                "ELEMENTNUMBEROFCHANNELS" => {
                    channels = parse_meta_scalar(val, "ElementNumberOfChannels")?;
                }
                "ELEMENTBYTEORDERMSB" | "BINARYDATABYTEORDERMSB" => {
                    little_endian = !(val.eq_ignore_ascii_case("true") || val == "1");
                }
                "BINARYDATA" if val.eq_ignore_ascii_case("false") || val == "0" => {
                    return Err(BioFormatsError::UnsupportedFormat(
                        "MetaImage: ASCII BinaryData=False is not supported".into(),
                    ));
                }
                "COMPRESSEDDATA" => compressed = val.eq_ignore_ascii_case("true") || val == "1",
                "HEADERSIZE" => {
                    header_size = Some(parse_meta_scalar::<i64>(val, "HeaderSize")?);
                }
                "ELEMENTDATAFILE" => {
                    // MetaIO ElementDataFile may be:
                    //   LOCAL            data follows the header in this file
                    //   <path>           a single detached data file
                    //   LIST [n]         one filename per following line
                    //   <printf-pattern> <start> <stop> <step>  generated names
                    let upper = val.to_ascii_uppercase();
                    if upper == "LOCAL" {
                        data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
                        layout = Some(DataLayout::Local);
                        // LOCAL terminates the header. Even a newline or '='
                        // immediately following this line is a sample byte.
                        break;
                    } else if upper == "LIST" || upper.starts_with("LIST ") {
                        // Remaining non-empty lines each name one slice file.
                        let mut files = Vec::new();
                        loop {
                            let mut l = String::new();
                            let m = reader.read_line(&mut l).map_err(BioFormatsError::Io)?;
                            if m == 0 {
                                break;
                            }
                            let t = l.trim();
                            if !t.is_empty() {
                                files.push(t.to_string());
                            }
                        }
                        layout = Some(DataLayout::PerSlice(files));
                    } else if val.contains('%') && !(val.starts_with("./") && val.ends_with(".raw"))
                    {
                        // printf pattern, optionally followed by start stop step.
                        let parts: Vec<&str> = val.split_ascii_whitespace().collect();
                        let pattern = parts[0];
                        let (start, stop, step) = match parts.len() {
                            n if n >= 4 => (
                                parse_meta_scalar::<i64>(parts[1], "DataFile start")?,
                                parse_meta_scalar::<i64>(parts[2], "DataFile stop")?,
                                parse_meta_scalar::<i64>(parts[3], "DataFile step")?,
                            ),
                            _ => (1, 1, 1),
                        };
                        layout = Some(DataLayout::Numbered(NumberedSlices::new(
                            pattern, start, stop, step,
                        )?));
                    } else {
                        layout = Some(DataLayout::Single(val.to_string()));
                    }
                }
                _ => {
                    extra.insert(key, val.to_string());
                }
            }
        }
    }

    if ndims == 0 || ndims > 3 {
        return Err(BioFormatsError::Format(format!(
            "MetaImage: unsupported NDims value {ndims}"
        )));
    }
    if sizes.len() != ndims {
        return Err(BioFormatsError::Format(format!(
            "MetaImage: DimSize has {} value(s), expected {ndims}",
            sizes.len()
        )));
    }
    if sizes.contains(&0) {
        return Err(BioFormatsError::Format(
            "MetaImage: DimSize values must be positive".into(),
        ));
    }
    if channels == 0 {
        return Err(BioFormatsError::Format(
            "MetaImage: ElementNumberOfChannels must be positive".into(),
        ));
    }

    Ok(MhdHeader {
        ndims,
        sizes,
        channels,
        pixel_type,
        little_endian,
        compressed,
        layout,
        data_offset,
        header_size,
        extra,
    })
}

/// Parse the conversion once and resolve only the requested slice.
#[derive(Clone)]
struct NumberedSlices {
    prefix: String,
    suffix: String,
    width: usize,
    zero_pad: bool,
    start: i64,
    stop: i64,
    step: i64,
}

impl NumberedSlices {
    fn new(pattern: &str, start: i64, stop: i64, step: i64) -> Result<Self> {
        if step == 0 {
            return Err(BioFormatsError::Format(
                "MetaImage: ElementDataFile printf step must be non-zero".into(),
            ));
        }
        // Locate the single %d-style conversion.
        let pct = pattern.find('%').ok_or_else(|| {
            BioFormatsError::Format(
                "MetaImage: ElementDataFile pattern has no '%' conversion".into(),
            )
        })?;
        let d = pattern[pct..].find('d').ok_or_else(|| {
            BioFormatsError::UnsupportedFormat(format!(
                "MetaImage: unsupported ElementDataFile conversion in {pattern:?} (only %d)"
            ))
        })?;
        let spec = &pattern[pct + 1..pct + d]; // e.g. "03" or ""
        let zero_pad = spec.starts_with('0');
        let invalid =
            || BioFormatsError::Format(format!("MetaImage: invalid slice pattern {pattern}"));
        let width = if spec.is_empty() {
            0
        } else {
            spec.parse::<usize>().map_err(|_| invalid())?
        };
        let suffix = &pattern[pct + d + 1..];
        if width > 4096 || !spec.bytes().all(|b| b.is_ascii_digit()) || suffix.contains('%') {
            return Err(invalid());
        }
        Ok(Self {
            prefix: pattern[..pct].into(),
            suffix: suffix.into(),
            width,
            zero_pad,
            start,
            stop,
            step,
        })
    }
    fn path(&self, plane: u32) -> Result<String> {
        let i = i128::from(self.start) + i128::from(self.step) * i128::from(plane);
        if (self.step > 0 && i > i128::from(self.stop))
            || (self.step < 0 && i < i128::from(self.stop))
        {
            return Err(BioFormatsError::InvalidData(format!(
                "MetaImage: no numbered file for plane {plane}"
            )));
        }
        let width = self.width;
        let num = if self.zero_pad {
            format!("{i:0width$}")
        } else {
            format!("{i:width$}")
        };
        Ok(format!("{}{}{}", self.prefix, num, self.suffix))
    }
}

struct ForwardStream {
    path: PathBuf,
    decoder: flate2::read::ZlibDecoder<std::io::Take<InputFile>>,
}

// ---- reader -----------------------------------------------------------------

// A sequential zlib stream cannot seek backwards. Keep one decoded plane
// for nearby crops, or only the requested rectangle if the plane is large.
const META_CACHE_BYTES: usize = 8 * 1024 * 1024;
struct DecodedRegion {
    plane: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    bytes: Vec<u8>,
}
impl DecodedRegion {
    fn crop(&self, plane: u32, x: u32, y: u32, w: u32, h: u32) -> Option<Vec<u8>> {
        if self.plane != plane
            || x < self.x
            || y < self.y
            || x + w > self.x + self.w
            || y + h > self.y + self.h
        {
            return None;
        }
        let stride = self.bytes.len() / self.h as usize;
        let bpp = stride / self.w as usize;
        let first = (y - self.y) as usize * stride + (x - self.x) as usize * bpp;
        let row_bytes = w as usize * bpp;
        let mut out = Vec::with_capacity(row_bytes * h as usize);
        for row in 0..h as usize {
            let from = first + stride * row;
            out.extend_from_slice(&self.bytes[from..from + row_bytes]);
        }
        Some(out)
    }
}

pub struct MetaImageReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    header: Option<MhdHeader>,
    decoded: Option<DecodedRegion>,
    stream: Option<ForwardStream>,
    raw: Option<(PathBuf, InputFile, u64)>,
}

impl MetaImageReader {
    pub fn new() -> Self {
        MetaImageReader {
            path: None,
            meta: None,
            header: None,
            decoded: None,
            stream: None,
            raw: None,
        }
    }

    fn read_data(&mut self, plane_index: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let hdr = self
            .header
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let mhd_path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        validate_region("MetaImage", meta.size_x, meta.size_y, x, y, w, h)?;
        if let Some(bytes) = self
            .decoded
            .as_ref()
            .and_then(|region| region.crop(plane_index, x, y, w, h))
        {
            return Ok(bytes);
        }
        let bps = meta.pixel_type.bytes_per_sample();
        let plane_bytes = (meta.size_x as usize)
            .checked_mul(meta.size_y as usize)
            .and_then(|v| v.checked_mul(meta.size_c as usize))
            .and_then(|v| v.checked_mul(bps))
            .ok_or_else(|| BioFormatsError::InvalidData("MetaImage: plane size overflow".into()))?;
        let parent = mhd_path.parent().unwrap_or(Path::new("."));
        let resolve = |s: &str| -> Result<PathBuf> {
            confined_join(parent, s).ok_or_else(|| {
                BioFormatsError::Format(format!(
                    "MetaImage: ElementDataFile escapes image directory: {s}"
                ))
            })
        };

        // Resolve the data file for this plane, how many planes that file holds,
        // and the index of the requested plane within that file. For a single
        // packed file all planes share one file; for per-slice layouts each
        // file holds exactly one plane.
        let (data_path, base_offset, planes_in_file, plane_in_file) = match &hdr.layout {
            Some(DataLayout::Local) => (
                mhd_path.clone(),
                hdr.data_offset,
                meta.image_count,
                plane_index,
            ),
            Some(DataLayout::Single(s)) => (resolve(s)?, 0, meta.image_count, plane_index),
            None => {
                // Default: sibling .raw file, all planes packed.
                (
                    mhd_path.with_extension("raw"),
                    0,
                    meta.image_count,
                    plane_index,
                )
            }
            Some(DataLayout::Numbered(series)) => (resolve(&series.path(plane_index)?)?, 0, 1, 0),
            Some(DataLayout::PerSlice(files)) => {
                let f = files.get(plane_index as usize).ok_or_else(|| {
                    BioFormatsError::InvalidData(format!(
                        "MetaImage: ElementDataFile list has no entry for plane {plane_index}"
                    ))
                })?;
                (resolve(f)?, 0, 1u32, 0u32)
            }
        };

        let invalid =
            || BioFormatsError::InvalidData("MetaImage: invalid payload position or size".into());
        let data_len = u64::from(planes_in_file)
            .checked_mul(plane_bytes as u64)
            .ok_or_else(invalid)?;
        let open_payload = || -> Result<(InputFile, u64, u64)> {
            let f = InputFile::open(&data_path)?;
            let file_len = f.len()?;
            let stored_size = if hdr.compressed {
                hdr.extra
                    .get("COMPRESSEDDATASIZE")
                    .map(|v| parse_meta_scalar::<u64>(v, "CompressedDataSize"))
                    .transpose()?
            } else {
                Some(data_len)
            };
            // HeaderSize is an absolute offset. In particular, auto-detection
            // already includes the LOCAL header in the computed skip.
            let start = match hdr.header_size {
                None | Some(0) => base_offset,
                Some(-1) => match stored_size {
                    Some(size) => file_len.checked_sub(size).ok_or_else(invalid)?,
                    None if base_offset != 0 => base_offset,
                    None => {
                        return Err(BioFormatsError::UnsupportedFormat(
                                "MetaImage: detached compressed data with HeaderSize=-1 needs CompressedDataSize".into()
                            ));
                    }
                },
                Some(n) => u64::try_from(n).map_err(|_| invalid())?,
            };
            if start < base_offset
                || start > file_len
                || stored_size.is_some_and(|len| len > file_len - start)
            {
                return Err(invalid());
            }
            Ok((f, start, stored_size.unwrap_or(file_len - start)))
        };
        let request = (x, y, w, h);
        let (x, y, w, h) = if hdr.compressed && plane_bytes <= META_CACHE_BYTES {
            (0, 0, meta.size_x, meta.size_y)
        } else {
            request
        };
        let pixel_bytes = bps * meta.size_c as usize;
        let stride = meta.size_x as usize * pixel_bytes;
        let row_bytes = w as usize * pixel_bytes;
        let first = u64::from(plane_in_file) * plane_bytes as u64
            + (y as usize * stride + x as usize * pixel_bytes) as u64;
        let mut buf;
        if hdr.compressed {
            // Taking ownership ensures a failed read cannot leave a stale cursor.
            let mut stream = match self
                .stream
                .take()
                .filter(|s| s.path == data_path && s.decoder.total_out() <= first)
            {
                Some(stream) => stream,
                None => {
                    let (mut f, start, length) = open_payload()?;
                    f.seek(SeekFrom::Start(start))?;
                    ForwardStream {
                        path: data_path,
                        decoder: flate2::read::ZlibDecoder::new(f.take(length)),
                    }
                }
            };
            buf = vec![0; row_bytes * h as usize];
            let chunk = if w == meta.size_x {
                buf.len()
            } else {
                row_bytes
            };
            let dec = &mut stream.decoder;
            let mut skip = first - dec.total_out();
            for dst in buf.chunks_exact_mut(chunk) {
                if skip > 0
                    && std::io::copy(&mut Read::by_ref(dec).take(skip), &mut std::io::sink())?
                        != skip
                {
                    return Err(invalid());
                }
                dec.read_exact(dst)?;
                skip = (stride - row_bytes) as u64;
            }
            self.stream = Some(stream);
        } else {
            if !self
                .raw
                .as_ref()
                .is_some_and(|(path, _, _)| path == &data_path)
            {
                let (f, start, _) = open_payload()?;
                self.raw = Some((data_path, f, start));
            }
            let (_, f, start) = self.raw.as_mut().ok_or_else(invalid)?;
            buf = vec![0; row_bytes * h as usize];
            crate::common::io::read_raw_rows(
                f,
                *start + first,
                stride as u64,
                row_bytes,
                &mut buf,
            )?;
        }
        // Byte-swap if big-endian
        if !hdr.little_endian && bps > 1 {
            for chunk in buf.chunks_exact_mut(bps) {
                chunk.reverse();
            }
        }
        if hdr.compressed && buf.len() <= META_CACHE_BYTES {
            let region = DecodedRegion {
                plane: plane_index,
                x,
                y,
                w,
                h,
                bytes: buf,
            };
            let (rx, ry, rw, rh) = request;
            let out = region
                .crop(plane_index, rx, ry, rw, rh)
                .ok_or_else(invalid)?;
            self.decoded = Some(region);
            return Ok(out);
        }
        Ok(buf)
    }
}

impl Default for MetaImageReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for MetaImageReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "mha" | "mhd"))
            .unwrap_or(false)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // MetaImage header always starts with "ObjectType"
        let s = std::str::from_utf8(&header[..header.len().min(32)]).unwrap_or("");
        s.trim_start().starts_with("ObjectType") || s.trim_start().starts_with("NDims")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let hdr = parse_mhd(path)?;

        let (size_x, size_y, size_z) = match hdr.sizes.as_slice() {
            [x] => (*x, 1, 1),
            [x, y] => (*x, *y, 1),
            [x, y, z, ..] => (*x, *y, *z),
            [] => (1, 1, 1),
        };
        let bps = (hdr.pixel_type.bytes_per_sample() * 8) as u8;
        let mut series_metadata: HashMap<String, MetadataValue> = hdr
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), MetadataValue::String(v.clone())))
            .collect();
        series_metadata.insert("ndims".into(), MetadataValue::Int(hdr.ndims as i64));

        self.meta = Some(ImageMetadata {
            size_x,
            size_y,
            size_z,
            size_c: hdr.channels,
            size_t: 1,
            pixel_type: hdr.pixel_type,
            bits_per_pixel: (bps).into(),
            image_count: size_z,
            dimension_order: DimensionOrder::XYZTC,
            is_rgb: hdr.channels > 1,
            is_interleaved: hdr.channels > 1,
            is_indexed: false,
            // read_data normalizes all multi-byte samples.
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.header = Some(hdr);
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.header = None;
        self.decoded = None;
        self.stream = None;
        self.raw = None;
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
        self.read_data(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.read_data(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }
}

// ---- writer (MHA = inline) --------------------------------------------------

pub struct MetaImageWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl MetaImageWriter {
    pub fn new() -> Self {
        MetaImageWriter {
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for MetaImageWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn bytes_as_little_endian(meta: &ImageMetadata, data: &[u8]) -> Vec<u8> {
    let bps = meta.pixel_type.bytes_per_sample();
    if meta.is_little_endian || bps <= 1 {
        return data.to_vec();
    }
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(bps) {
        chunk.reverse();
    }
    out
}

impl FormatWriter for MetaImageWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "mha" | "mhd"))
            .unwrap_or(false)
    }
    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if meta.size_c.max(1) > 1 || meta.size_t.max(1) > 1 {
            return Err(BioFormatsError::UnsupportedFormat(
                "MetaImage writer does not preserve C/T axes; write Z stacks only".into(),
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
            "MetaImage",
            meta,
            self.planes.len(),
            plane_index,
            data.len(),
        )?;
        self.planes.push(bytes_as_little_endian(meta, data));
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let _path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("MetaImage", meta, self.planes.len())?;
        let meta = self.meta.take().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.take().ok_or(BioFormatsError::NotInitialized)?;

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("mha");
        let is_mhd = ext.eq_ignore_ascii_case("mhd");

        let nz = self.planes.len();
        // Open both targets before truncating either one. A blocked companion
        // must not erase the existing header.
        let open = |p: &Path| {
            File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(p)
        };
        let mut detached = None;
        let f = open(&path)?;
        if is_mhd {
            let raw = path.with_extension("raw");
            let name = raw
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.contains(['\r', '\n']))
                .ok_or_else(|| {
                    BioFormatsError::Format("Invalid MetaImage companion filename".into())
                })?;
            // Distinguish literal names from LIST and numbered-slice syntax.
            let prefix = if name.contains('%')
                || name.to_ascii_uppercase().starts_with("LIST ")
                || name.starts_with(' ')
            {
                "./"
            } else {
                ""
            };
            detached = Some((format!("{prefix}{name}"), open(&raw)?));
        }
        f.set_len(0)?;
        let mut w = BufWriter::new(f);

        writeln!(w, "ObjectType = Image").map_err(BioFormatsError::Io)?;
        writeln!(w, "NDims = {}", if nz > 1 { 3 } else { 2 }).map_err(BioFormatsError::Io)?;
        if nz > 1 {
            writeln!(w, "DimSize = {} {} {}", meta.size_x, meta.size_y, nz)
                .map_err(BioFormatsError::Io)?;
        } else {
            writeln!(w, "DimSize = {} {}", meta.size_x, meta.size_y)
                .map_err(BioFormatsError::Io)?;
        }
        writeln!(w, "ElementType = {}", meta_type_str(meta.pixel_type))
            .map_err(BioFormatsError::Io)?;
        writeln!(w, "BinaryData = True").map_err(BioFormatsError::Io)?;
        writeln!(w, "BinaryDataByteOrderMSB = False").map_err(BioFormatsError::Io)?;
        writeln!(w, "CompressedData = False").map_err(BioFormatsError::Io)?;

        if let Some((name, rf)) = detached {
            writeln!(w, "ElementDataFile = {name}")?;
            w.flush()?;
            rf.set_len(0)?;
            let mut rw = BufWriter::new(rf);
            for plane in &self.planes {
                rw.write_all(plane).map_err(BioFormatsError::Io)?;
            }
            rw.flush().map_err(BioFormatsError::Io)?;
        } else {
            writeln!(w, "ElementDataFile = LOCAL").map_err(BioFormatsError::Io)?;
            for plane in &self.planes {
                w.write_all(plane).map_err(BioFormatsError::Io)?;
            }
            w.flush().map_err(BioFormatsError::Io)?;
        }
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
    fn metaimage_literal_companions_and_open_failure() {
        let dir = std::env::temp_dir().join(format!("bf_literals_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_z: 2,
            image_count: 2,
            ..Default::default()
        };
        let write = |p: &Path| -> Result<()> {
            let mut writer = MetaImageWriter::new();
            writer.set_metadata(&meta)?;
            writer.set_id(p)?;
            writer.save_bytes(0, b"AB")?;
            writer.save_bytes(1, b"CD")?;
            writer.close()
        };
        std::fs::write(dir.join("scan1.raw"), b"WRONG").unwrap();
        for name in ["scan%d.mhd", "dose50%.mhd", "LIST scan.mhd"] {
            let path = dir.join(name);
            write(&path).unwrap();
            let mut reader = MetaImageReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), b"AB");
            assert_eq!(reader.open_bytes(1).unwrap(), b"CD");
        }
        let path = dir.join("blocked.mhd");
        std::fs::write(&path, b"existing").unwrap();
        std::fs::create_dir_all(path.with_extension("raw")).unwrap();
        assert!(write(&path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"existing");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metaimage_compressed_size_bounds_decoder() {
        let path = std::env::temp_dir().join(format!("bf_limit_{}.mha", std::process::id()));
        let mut file=b"NDims=2\nDimSize=2 1\nCompressedData=True\nCompressedDataSize=1\nElementDataFile=LOCAL\n".to_vec();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(b"AB").unwrap();
        file.extend(z.finish().unwrap());
        std::fs::write(&path, file).unwrap();
        let mut reader = MetaImageReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.open_bytes(0).is_err());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn metaimage_lazy_inclusive_numbered_slices() {
        for (limit, step) in [(i64::MAX, 1), (i64::MIN, -1)] {
            let series = NumberedSlices::new("x%d.raw", limit - step, limit, step).unwrap();
            assert_eq!(series.path(1).unwrap(), format!("x{limit}.raw"));
            assert!(series.path(2).is_err());
        }
        let series = NumberedSlices::new("x%03d.raw", 0, i64::MAX, 1).unwrap();
        assert_eq!(series.path(3).unwrap(), "x003.raw");
    }
    #[test]
    fn metaimage_sequential_and_backward_zlib_planes() {
        let path = std::env::temp_dir().join(format!("bf_stream_{}.mha", std::process::id()));
        let mut reader = MetaImageReader::new();
        let mut file =
            b"NDims=3\nDimSize=2 1 4\nCompressedData=True\nElementDataFile=LOCAL\n".to_vec();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(b"ABCDEFGH").unwrap();
        file.extend(z.finish().unwrap());
        std::fs::write(&path, file).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), b"AB");
        // A forward read must continue on the existing descriptor.
        #[cfg(unix)]
        std::fs::rename(&path, path.with_extension("moved")).unwrap();
        assert_eq!(reader.open_bytes(1).unwrap(), b"CD");
        assert_eq!(reader.open_bytes(3).unwrap(), b"GH");
        #[cfg(unix)]
        std::fs::rename(path.with_extension("moved"), &path).unwrap();
        assert_eq!(reader.open_bytes(1).unwrap(), b"CD");
        assert_eq!(reader.stream.as_ref().unwrap().decoder.total_out(), 4);
        reader.close().unwrap();
        assert!(reader.stream.is_none());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn metaimage_detached_auto_header_interleaved_crop() {
        let path = std::env::temp_dir().join(format!("bf_meta_{}.mhd", std::process::id()));
        let raw = path.with_extension("raw");
        let mut reader = MetaImageReader::new();
        let data = (0..24u8).collect::<Vec<_>>();
        std::fs::write(&raw, [b"extra".as_slice(), &data].concat()).unwrap();
        for skip in [-1, 5] {
            std::fs::write(&path,format!(
                "NDims=3\nDimSize=2 2 2\nElementNumberOfChannels=3\nHeaderSize={skip}\nElementDataFile={}\n",
                raw.file_name().unwrap().to_string_lossy())).unwrap();
            reader.set_id(&path).unwrap();
            assert_eq!(
                reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
                [15, 16, 17, 21, 22, 23]
            );
        }
        std::fs::remove_file(raw).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn metaimage_zlib_reuses_bounded_normalized_plane_and_clears_on_reopen() {
        let path = std::env::temp_dir().join(format!("bf_cached_{}.mha", std::process::id()));
        let mut reader = MetaImageReader::new();
        let mut file = b"NDims=2\nDimSize=3 2\nCompressedData=True\nElementByteOrderMSB=True\nElementType=MET_USHORT\nElementDataFile=LOCAL\n".to_vec();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&[0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6]).unwrap();
        file.extend(z.finish().unwrap());
        std::fs::write(&path, file).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 0, 0, 1, 1).unwrap(), [1, 0]);
        assert_eq!(reader.decoded.as_ref().unwrap().bytes.len(), 12);
        std::fs::write(
            &path,
            b"NDims=2\nDimSize=3 2\nElementDataFile=LOCAL\nABCDEF",
        )
        .unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            [2, 0, 3, 0, 5, 0, 6, 0]
        );
        reader.set_id(&path).unwrap();
        assert!(reader.decoded.is_none());
        assert_eq!(reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(), b"BCEF");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn metaimage_local_binary_boundaries_and_region_endian() {
        let path = std::env::temp_dir().join(format!("bf_local_{}.mha", std::process::id()));
        let mut reader = MetaImageReader::new();
        for compressed in [false, true] {
            let pixels = [0xff, 0x0a, 0x3d, 13, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6];
            let encoded = if compressed {
                let mut z =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                z.write_all(&pixels).unwrap();
                z.finish().unwrap()
            } else {
                pixels.to_vec()
            };
            let mut file = format!("NDims = 3\nDimSize = 2 2 2\nElementType = MET_USHORT\nElementByteOrderMSB = True\nCompressedData = {compressed}\nCompressedDataSize = {}\nHeaderSize = -1\nElementDataFile = LOCAL\r\n",encoded.len()).into_bytes();
            file.extend(encoded);
            std::fs::write(&path, file).unwrap();
            reader.set_id(&path).unwrap();
            assert!(reader.metadata().is_little_endian);
            assert_eq!(reader.open_bytes(0).unwrap(), [10, 255, 13, 61, 1, 0, 2, 0]);
            assert_eq!(
                reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
                [4, 0, 6, 0]
            );
        }
        std::fs::write(
            &path,
            b"NDims=2\nDimSize=8 1\nElementDataFile=LOCAL\nNDims=9\n",
        )
        .unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), b"NDims=9\n");
        std::fs::remove_file(path).unwrap();
    }
}
