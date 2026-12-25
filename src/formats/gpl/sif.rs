//! Andor SIF format reader.
//!
//! SIF is a text-header + binary-data format used by Andor cameras.
//! The header is ASCII text; the pixel data follows after a specific marker.
//! Header format contains image dimensions on lines beginning with "32 ".

use crate::common::io::InputFile as File;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions, MetadataValue,
};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;

const MAGIC_STRING: &str = "Andor Technology";
const FOOTER_SIZE: u64 = 8;

#[derive(Debug, Clone)]
struct SifHeader {
    width: u32,
    height: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    image_count: u32,
    data_offset: u64,
    timestamps: Vec<f64>,
}

fn parse_u32_token(token: Option<&&str>, label: &str) -> Result<u32> {
    token
        .ok_or_else(|| BioFormatsError::Format(format!("Andor SIF: missing {label}")))?
        .parse::<u32>()
        .map_err(|_| BioFormatsError::Format(format!("Andor SIF: invalid {label}")))
}

fn parse_i64_token(token: Option<&&str>, label: &str) -> Result<i64> {
    token
        .ok_or_else(|| BioFormatsError::Format(format!("Andor SIF: missing {label}")))?
        .parse::<i64>()
        .map_err(|_| BioFormatsError::Format(format!("Andor SIF: invalid {label}")))
}

fn payload_bytes(width: u32, height: u32, image_count: u32) -> Result<u64> {
    (u64::from(width) * u64::from(height))
        .checked_mul(u64::from(image_count))
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| BioFormatsError::Format("Andor SIF: pixel payload size overflow".into()))
}

fn checked_footer_offset(
    file_len: u64,
    header_end: u64,
    width: u32,
    height: u32,
    image_count: u32,
) -> Result<u64> {
    let pixel_bytes = payload_bytes(width, height, image_count)?;
    file_len
        .checked_sub(FOOTER_SIZE)
        .and_then(|len_without_footer| len_without_footer.checked_sub(pixel_bytes))
        .filter(|&start| start >= header_end)
        .ok_or_else(|| {
            BioFormatsError::Format("Andor SIF: file is shorter than declared pixel payload".into())
        })
}

fn checked_inline_payload(
    file_len: u64,
    data_offset: u64,
    width: u32,
    height: u32,
    image_count: u32,
    declared_byte_count: Option<u64>,
) -> Result<()> {
    let pixel_bytes = payload_bytes(width, height, image_count)?;
    if let Some(byte_count) = declared_byte_count {
        if byte_count < pixel_bytes {
            return Err(BioFormatsError::Format(format!(
                "Andor SIF: declared data block has {byte_count} bytes, expected {pixel_bytes}"
            )));
        }
    }
    if data_offset
        .checked_add(pixel_bytes)
        .is_none_or(|end| end > file_len)
    {
        return Err(BioFormatsError::Format(
            "Andor SIF: file is shorter than declared pixel payload".into(),
        ));
    }
    Ok(())
}

// The low bytes of a float may be ASCII "0\n" or "1\n". When the
// unshifted payload ends at a SOLIS trailer, those bytes are pixels.
// Only probe the end of the image when the prefix itself is ambiguous.
fn solis_trailer(reader: &mut BufReader<&mut File>, end: u64, remaining: u64) -> Result<bool> {
    let mut tail = [0u8; 9];
    let len = remaining.min(tail.len() as u64) as usize;
    reader.seek(SeekFrom::Start(end))?;
    reader.read_exact(&mut tail[..len])?;
    let tail = &tail[..len];
    Ok(tail == b"0\n0\n"
        || tail == b"0\r\n0\r\n"
        || tail.starts_with(b"0\n1\n655")
        || tail.starts_with(b"0\r\n1\r\n655"))
}

// SOLIS stores the acquisition rectangle, frame count, subimage count
// and sample counts after the versioned "Pixel number65538" marker.
// The file can append a second acquisition after the primary pixels.
fn solis_header(
    reader: &mut BufReader<&mut File>,
    parts: &[&str],
    file_len: u64,
    version: Option<u32>,
    collect_times: bool,
) -> Result<SifHeader> {
    let frames = parse_u32_token(parts.get(6), "frame count")?;
    let regions = parse_u32_token(parts.get(7), "subimage count")?;
    let samples = parse_i64_token(parts.get(8), "total samples")?;
    let frame_samples = parse_i64_token(parts.get(9), "frame samples")?;
    let invalid =
        || BioFormatsError::InvalidData("Andor SIF: inconsistent acquisition dimensions".into());
    if frames == 0
        || regions == 0
        || frame_samples <= 0
        || frame_samples.checked_mul(frames.into()) != Some(samples)
        || samples as u64 > file_len.saturating_sub(reader.stream_position()?) / 4
    {
        return Err(invalid());
    }
    let mut line = String::new();
    let mut width = 0;
    let mut height = 0u32;
    for _ in 0..regions {
        line.clear();
        reader.read_line(&mut line)?;
        let coords: Vec<_> = line.split_ascii_whitespace().collect();
        let dim = |a, b, bin| -> Result<u32> {
            let distance = parse_i64_token(coords.get(a), "origin")?
                .abs_diff(parse_i64_token(coords.get(b), "end")?)
                .checked_add(1)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(invalid)?;
            let bin = parse_u32_token(coords.get(bin), "binning")?;
            if bin == 0 || distance % bin != 0 {
                return Err(invalid());
            }
            Ok(distance / bin)
        };
        let row = dim(1, 3, 6)?;
        if width != 0 && row != width {
            return Err(BioFormatsError::UnsupportedFormat(
                "Andor SIF: unequal subimage widths".into(),
            ));
        }
        width = row;
        height = height.checked_add(dim(2, 4, 5)?).ok_or_else(invalid)?;
    }
    if u64::from(width) * u64::from(height) != frame_samples as u64 {
        return Err(invalid());
    }
    let mut timestamps = Vec::new();
    for _ in 0..frames {
        line.clear();
        reader.read_line(&mut line)?;
        let micros = line
            .trim()
            .parse::<i64>()
            .map_err(|_| BioFormatsError::Format("Andor SIF: invalid timestamp".into()))?;
        if collect_times {
            timestamps.push(micros as f64 / 1_000_000.);
        }
    }
    // A flag may precede the binary samples. Probe across buffer boundaries
    // and only consume a flag if the full image still fits after it.
    let start = reader.stream_position()?;
    let pixel_bytes = payload_bytes(width, height, frames)?;
    let last_start = file_len.checked_sub(pixel_bytes).ok_or_else(invalid)?;
    if last_start.saturating_sub(start) >= 2 {
        let mut prefix = [0; 3];
        reader.read_exact(&mut prefix)?;
        let n = match prefix {
            [b'0' | b'1', b'\n', _] => 2,
            [b'0' | b'1', b'\r', b'\n'] => 3,
            _ => 0,
        };
        let flag = prefix[0];
        let recognized = flag == b'0' || (flag == b'1' && version == Some(65567));
        if n != 0
            && recognized
            && n <= last_start - start
            && !solis_trailer(reader, start + pixel_bytes, last_start - start)?
        {
            reader.seek(SeekFrom::Start(start + n))?;
            if flag == b'1' {
                for _ in 0..frames {
                    line.clear();
                    reader.read_line(&mut line)?;
                    line.trim().parse::<i64>().map_err(|_| invalid())?;
                }
            }
        } else {
            reader.seek(SeekFrom::Start(start))?;
        }
    }
    let data_offset = reader.stream_position()?;
    checked_inline_payload(file_len, data_offset, width, height, frames, None)?;
    Ok(SifHeader {
        width,
        height,
        size_z: 1,
        size_c: 1,
        size_t: frames,
        image_count: frames,
        data_offset,
        timestamps,
    })
}

// A detector byte count can precede the actual layout. Scan text lines
// without keeping the contents of long comments, and stop at binary data.
// A short "Pixel number6" label alone is not an acquisition record.
fn has_layout_ahead(reader: &mut impl BufRead, mut solis: bool) -> Result<bool> {
    const PREFIX: &[u8] = b"Pixel number";
    let mut matched = 0;
    // SOLIS headers can contain control bytes and entire NUL-filled
    // records (e.g. "65538 2048" in testdata/sif/image.sif). Only scan
    // beyond binary bytes once a versioned SOLIS record has been seen.
    let mut version_prefix = 0;
    let mut space = false;
    let mut skip = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(false);
        }
        for &b in buf {
            if !solis {
                match (version_prefix, b) {
                    (0, b'6') | (1 | 2, b'5') | (3 | 4, b'0'..=b'9') => version_prefix += 1,
                    (5, b' ' | b'\t') => solis = true,
                    (0, b' ' | b'\t') => {}
                    _ => version_prefix = 6,
                }
            }
            if b == b'\n' {
                version_prefix = 0;
                matched = 0;
                space = false;
                skip = false;
            } else if !solis && b.is_ascii_control() && !b.is_ascii_whitespace() {
                return Ok(false);
            } else if !skip {
                if matched == 0 && b.is_ascii_whitespace() {
                    continue;
                }
                if matched < PREFIX.len() {
                    if b == PREFIX[matched] {
                        matched += 1;
                    } else {
                        skip = true;
                    }
                } else if b.is_ascii_whitespace() {
                    space = true;
                } else if space {
                    return Ok(true);
                } else if !b.is_ascii_digit() {
                    skip = true;
                }
            }
        }
        let len = buf.len();
        reader.consume(len);
    }
}

/// Parse the SIF text header using Java Bio-Formats' Pixel number layout when
/// present, with the legacy "32 " acquisition-line parser retained as fallback.
fn parse_sif_header(
    f: &mut File,
    collect_times: bool,
    lines: &mut Vec<String>,
) -> Result<SifHeader> {
    let file_len = f.len()?;
    let mut reader = BufReader::new(f);

    let mut line = String::new();

    reader.read_line(&mut line).map_err(BioFormatsError::Io)?;
    if !line.starts_with(MAGIC_STRING) {
        return Err(BioFormatsError::Format("Not an Andor SIF file".into()));
    }

    // Java String.trim() strips every character <= U+0020, including NUL.
    if collect_times {
        lines.push(line.trim_matches(|c: char| c <= ' ').to_owned());
    }
    let mut width = 0u32;
    let mut height = 0u32;
    let mut num_frames = 1u32;
    let mut version = None;
    let mut solis = false;
    let mut fallback_error = None;
    let mut explicit_layout_ahead = false;
    let mut record = Vec::new();

    // Scan header lines looking for the image-dimension line.
    // In SIF v4+, a critical line starts with a large integer (like 65538 or similar)
    // and later lines starting with "32 " contain acquisition region info.
    // Pattern: "32 accum_cycles x_start x_end y_start y_end 1 exposure ..."
    // The actual image size is: width = (x_end - x_start + 1) / xbinning
    // We search for the "Ydet " / "Xdet " lines OR the "32 " data lines.
    loop {
        // User comments and camera configuration can include arbitrary
        // bytes. Only the numeric layout and timestamps need ASCII parsing.
        record.clear();
        if reader.read_until(b'\n', &mut record)? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&record);
        let trimmed = text.trim();
        // SIFReader stores line.trim(); Java trims all controls including
        // NUL. With Java's default unfiltered metadata a NUL-filled record
        // is still stored as an empty "Line #NN", keeping later numbers.
        let java_trimmed = text.trim_matches(|c: char| c <= ' ');
        if collect_times && !trimmed.starts_with("Pixel number") {
            lines.push(java_trimmed.to_owned());
        }
        // A detector hint can occur after the SOLIS version record and
        // before a binary comment. Use the same delimiters for lookahead
        // and for the version that enables the second timestamp list.
        if matches!(
            trimmed.as_bytes(),
            [b'6', b'5', b'5', b'0'..=b'9', b'0'..=b'9', b' ' | b'\t', ..]
        ) {
            solis = true;
            if trimmed.starts_with("65567") {
                version = Some(65567);
            }
        }

        // Java Bio-Formats SIFReader reads:
        //   Pixel number <C> <X> <Y> <Z> <T>
        // and then a six-coordinate line used to compute the stored plane size.
        if trimmed.starts_with("Pixel number") {
            let parts: Vec<&str> = trimmed.split_ascii_whitespace().collect();
            // SIFReader.java only treats a "Pixel number" line as the dimension
            // line when `tokens.length > 2`. Older Andor SOLIS files contain a
            // decoy "Pixel number6" line (2 tokens) earlier in the header, plus
            // versioned layout record later. Skip the decoy and keep scanning.
            if parts.len() <= 2 {
                continue;
            }
            if parts[1]
                .strip_prefix("number")
                .is_some_and(|v| v.parse::<u32>().is_ok())
            {
                return solis_header(&mut reader, &parts, file_len, version, collect_times);
            }
            let size_c = parse_u32_token(parts.get(2), "SizeC")?;
            // The two legacy detector dimensions can be placeholders.
            // Like readLegacyLayout, use only the stored coordinates for XY.
            let size_z = parse_u32_token(parts.get(5), "SizeZ")?;
            let size_t = parse_u32_token(parts.get(6), "SizeT")?;
            let image_count = size_c
                .checked_mul(size_z)
                .and_then(|v| v.checked_mul(size_t))
                .ok_or_else(|| BioFormatsError::Format("Andor SIF: plane count overflow".into()))?;

            line.clear();
            if reader.read_line(&mut line).map_err(BioFormatsError::Io)? == 0 {
                return Err(BioFormatsError::Format(
                    "Andor SIF: missing coordinate line after Pixel number".into(),
                ));
            }
            let coords: Vec<&str> = line.split_ascii_whitespace().collect();
            let x1 = parse_i64_token(coords.get(1), "x1")?;
            let y1 = parse_i64_token(coords.get(2), "y1")?;
            let x2 = parse_i64_token(coords.get(3), "x2")?;
            let y2 = parse_i64_token(coords.get(4), "y2")?;
            let x3 = parse_i64_token(coords.get(5), "x3")?;
            let y3 = parse_i64_token(coords.get(6), "y3")?;
            let computed_width = i128::from(x1.abs_diff(x2)) + i128::from(x3);
            let computed_height = i128::from(y1.abs_diff(y2)) + i128::from(y3);
            let width = u32::try_from(computed_width)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| {
                    BioFormatsError::Format("Andor SIF: invalid computed width".into())
                })?;
            let height = u32::try_from(computed_height)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| {
                    BioFormatsError::Format("Andor SIF: invalid computed height".into())
                })?;
            if size_c == 0 || size_z == 0 || size_t == 0 {
                return Err(BioFormatsError::Format(
                    "Andor SIF: Pixel number contains non-positive dimensions".into(),
                ));
            }
            let data_offset = checked_footer_offset(
                file_len,
                reader.stream_position()?,
                width,
                height,
                image_count,
            )?;

            return Ok(SifHeader {
                timestamps: Vec::new(),
                width,
                height,
                size_z,
                size_c,
                size_t,
                image_count,
                data_offset,
            });
        }

        // Look for "Ydet " (height) and "Xdet " (width) labels from older SIF versions
        if trimmed.starts_with("Ydet ") {
            let parts: Vec<&str> = trimmed.split_ascii_whitespace().collect();
            if let Some(v) = parts.get(1).and_then(|s| s.parse::<u32>().ok()) {
                height = v;
            }
        } else if trimmed.starts_with("Xdet ") {
            let parts: Vec<&str> = trimmed.split_ascii_whitespace().collect();
            if let Some(v) = parts.get(1).and_then(|s| s.parse::<u32>().ok()) {
                width = v;
            }
        }

        // The line starting with "32 " contains: 32 <mode> <ncycles> <1> <x1> <x2> <y1> <y2> <xbin> <ybin> <w> <h> <nframes>
        // where w and h are the actual pixel dimensions of the acquired image.
        if trimmed.starts_with("32 ") {
            let parts: Vec<&str> = trimmed.split_ascii_whitespace().collect();
            // Various SIF versions have slightly different layouts, try multiple
            if parts.len() >= 12 {
                if let (Some(w), Some(h)) = (
                    parts.get(10).and_then(|s| s.parse::<u32>().ok()),
                    parts.get(11).and_then(|s| s.parse::<u32>().ok()),
                ) {
                    if w > 0 && h > 0 {
                        width = w;
                        height = h;
                    }
                }
                if let Some(n) = parts.get(12).and_then(|s| s.parse::<u32>().ok()) {
                    if n > 0 {
                        num_frames = n;
                    }
                }
            }
        }

        // The binary data section starts after a line that is just a single integer
        // (the byte count of the data), or after we've seen the header end marker.
        // A common marker: a line that parses as a large integer on its own.
        if !explicit_layout_ahead && trimmed.as_bytes().iter().all(u8::is_ascii_digit) {
            if let Ok(byte_count) = trimmed.parse::<u64>() {
                if byte_count > 0 && width > 0 && height > 0 {
                    let data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
                    let image_count = num_frames.max(1);
                    // Detector dimensions can precede unrelated integer
                    // metadata. Do not let an impossible byte count prevent
                    // a later Pixel number record from selecting the image.
                    if let Err(error) = checked_inline_payload(
                        file_len,
                        data_offset,
                        width,
                        height,
                        image_count,
                        Some(byte_count),
                    ) {
                        fallback_error = Some(error);
                        continue;
                    }
                    if byte_count > file_len - data_offset {
                        fallback_error = Some(BioFormatsError::InvalidData(
                            "Andor SIF: declared data block exceeds file".into(),
                        ));
                        continue;
                    }
                    if file_len - data_offset > byte_count && has_layout_ahead(&mut reader, solis)?
                    {
                        reader.seek(SeekFrom::Start(data_offset))?;
                        explicit_layout_ahead = true;
                        continue;
                    }
                    return Ok(SifHeader {
                        timestamps: Vec::new(),
                        width,
                        height,
                        size_z: image_count,
                        size_c: 1,
                        size_t: 1,
                        image_count,
                        data_offset,
                    });
                }
            }
        }
    }

    Err(fallback_error.unwrap_or_else(|| {
        BioFormatsError::Format(
            "Andor SIF: could not determine image dimensions from header".into(),
        )
    }))
}

pub struct SifReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
    file: Option<File>,
    timestamps: Vec<f64>,
    options: MetadataOptions,
}

impl SifReader {
    pub fn new() -> Self {
        SifReader {
            path: None,
            meta: None,
            data_offset: 0,
            file: None,
            timestamps: Vec::new(),
            options: MetadataOptions::default(),
        }
    }
}

impl Default for SifReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for SifReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("sif"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(MAGIC_STRING.as_bytes())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut file = File::open(path)?;
        let mut lines = Vec::new();
        let header = parse_sif_header(
            &mut file,
            self.options.level != MetadataLevel::Minimal,
            &mut lines,
        )?;

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        // Preserve the Java addGlobalMetaList("Line", ...) numbering convention.
        let count = lines.len();
        let digits = count.to_string().len();
        for (i, line) in lines.into_iter().enumerate() {
            let key = if count == 1 {
                "Line".into()
            } else {
                format!("Line #{:0digits$}", i + 1)
            };
            meta_map.insert(key, MetadataValue::String(line));
        }
        meta_map.insert("format".into(), MetadataValue::String("Andor SIF".into()));
        meta_map.insert(
            "sif.pixel_offset".into(),
            MetadataValue::Int(header.data_offset as i64),
        );

        // SIF stores float32 pixel data
        self.meta = Some(ImageMetadata {
            size_x: header.width,
            size_y: header.height,
            size_z: header.size_z,
            size_c: header.size_c,
            size_t: header.size_t,
            pixel_type: PixelType::Float32,
            bits_per_pixel: 32,
            image_count: header.image_count,
            dimension_order: DimensionOrder::XYCZT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.timestamps = header.timestamps;
        self.data_offset = header.data_offset;
        self.file = Some(file);
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 0;
        self.timestamps = Vec::new();
        self.file = None;
        Ok(())
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if s == 0 && self.meta.is_some() {
            Ok(())
        } else {
            Err(BioFormatsError::SeriesOutOfRange(s))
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
        crate::common::io::read_scalar_region(
            self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?,
            "Andor SIF",
            self.data_offset,
            self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?,
            plane_index,
            (x, y, w, h),
        )
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.options = options;
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeMetadata, OmePlane};
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        // Java's MetadataTools.populatePixels names the image after the file.
        if let Some(name) = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            ome.images[0].name = Some(name.to_string());
        }
        if self.options.level != MetadataLevel::Minimal {
            let img = &mut ome.images[0];
            img.planes = (0..meta.image_count)
                .map(|i| {
                    let c = i % meta.size_c;
                    let z = (i / meta.size_c) % meta.size_z;
                    let t = i / (meta.size_c * meta.size_z);
                    OmePlane {
                        the_z: z,
                        the_c: c,
                        the_t: t,
                        delta_t: self.timestamps.get(i as usize).copied(),
                        ..Default::default()
                    }
                })
                .collect();
        }
        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bioformats_andor_{}_{}", std::process::id(), name))
    }

    #[test]
    fn java_pixel_number_header_uses_footer_relative_pixel_offset() {
        let path = tmp("pixel_number.sif");
        let mut data = Vec::new();
        data.extend_from_slice(b"Andor Technology Multi-Channel File\n");
        data.extend_from_slice(b"Some original metadata\n");
        data.extend_from_slice(b"Pixel number 2 4 9 1 1\n");
        data.extend_from_slice(b"0 1 1 2 4 1 1\n");
        data.extend_from_slice(b"padding before pixels ignored by footer math\n");

        let mut plane0 = Vec::new();
        let mut plane1 = Vec::new();
        for value in 1u32..=8 {
            plane0.extend_from_slice(&(value as f32).to_le_bytes());
        }
        for value in 101u32..=108 {
            plane1.extend_from_slice(&(value as f32).to_le_bytes());
        }
        data.extend_from_slice(&plane0);
        data.extend_from_slice(&plane1);
        data.extend_from_slice(&[0u8; FOOTER_SIZE as usize]);
        std::fs::write(&path, data).unwrap();

        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 4);
        assert_eq!(meta.size_c, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_t, 1);
        assert_eq!(meta.image_count, 2);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert_eq!(reader.open_bytes(0).unwrap(), plane0);
        assert_eq!(reader.open_bytes(1).unwrap(), plane1);
        assert_eq!(
            reader.open_bytes_region(1, 1, 1, 1, 2).unwrap(),
            [&plane1[12..16], &plane1[20..24]].concat()
        );
    }

    #[test]
    fn solis_binning_timestamps_and_primary_acquisition() {
        let path = tmp("solis.sif");
        let mut bytes=b"Andor Technology Multi-Channel File\nPixel number65538 7 4 10 1 2 1 8 4\n65538 7 4 10 1 2 2 0\n0\n125000\n".to_vec();
        let data: Vec<_> = (1..=8).flat_map(|v| (v as f32).to_le_bytes()).collect();
        bytes.extend(&data);
        bytes.extend_from_slice(b"0\n1\n65559 background acquisition\n");
        bytes.extend([0; 40]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        let m = reader.metadata();
        assert_eq!((m.size_x, m.size_y, m.size_t, m.size_c), (2, 2, 2, 1));
        assert_eq!(reader.open_bytes(1).unwrap(), data[16..]);
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].planes[1].delta_t,
            Some(0.125)
        );
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        assert!(reader.ome_metadata().unwrap().images[0].planes.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solis_signed_origins_and_original_header_lines() {
        let path = tmp("signed.sif");
        let mut data=b"Andor Technology\n\0\0\0\n\0Camera model\0\nPixel number65538 1 1 1 1 1 1 4 4\n65538 -2 -1 1 0 1 2 0\n0\n".to_vec();
        data.extend((0..4).flat_map(|i| (i as f32).to_le_bytes()));
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 1, 1, 1, 1).unwrap(),
            3f32.to_le_bytes()
        );
        // Java SIFReader (default, unfiltered metadata): Line #1 = "Andor
        // Technology", Line #2 = "" (NUL record), Line #3 = "Camera model".
        assert_eq!(reader.metadata().series_metadata["Line #2"].to_string(), "");
        assert_eq!(
            reader.metadata().series_metadata["Line #3"].to_string(),
            "Camera model"
        );
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        assert!(!reader.metadata().series_metadata.contains_key("Line #2"));
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn fixture_nul_record_keeps_java_line_numbering() {
        // Java SIFReader with default (unfiltered) metadata on this fixture
        // stores the NUL-filled record as an empty "Line #08" and ends at
        // "Line #27" = "Counts12".
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sif/image.sif");
        if !path.exists() {
            return;
        }
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        let meta = &reader.metadata().series_metadata;
        assert_eq!(meta["Line #07"].to_string(), "65538 2048");
        assert_eq!(meta["Line #08"].to_string(), "");
        assert_eq!(meta["Line #10"].to_string(), "65540 0 0 500 0 0 1200 1200");
        assert_eq!(meta["Line #27"].to_string(), "Counts12");
        assert!(!meta.contains_key("Line #28"));
    }

    #[test]
    fn solis_optional_flag_handles_crlf_and_buffer_boundaries() {
        let path = tmp("solis_flags.sif");
        let fields = "Pixel number65538 1 1 1 1 1 1 1 1"
            .split_ascii_whitespace()
            .collect::<Vec<_>>();
        let mut data = b"65538 1 1 1 1 1 1 0\r\n125000\r\n".to_vec();
        let boundary = data.len() + 1;
        data.extend_from_slice(b"1\r\n10000\r\n");
        let pixels = data.len();
        data.extend_from_slice(&[0, 0, 128, 63]);
        std::fs::write(&path, &data).unwrap();
        let mut file = File::open(&path).unwrap();
        let mut reader = BufReader::with_capacity(boundary, &mut file);
        let header =
            solis_header(&mut reader, &fields, data.len() as u64, Some(65567), true).unwrap();
        assert_eq!(header.data_offset, pixels as u64);
        assert_eq!(header.timestamps, [0.125]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solis_preserves_pixels_after_binary_metadata_and_short_version_line() {
        let path = tmp("solis_binary_description.sif");
        let bytes=b"Andor Technology\n65567 1\nCamera \xff\x80\nPixel number65538 1 1 1 1 1 1 1 1\n65538 1 1 1 1 1 1 0\n250000\n1\n10000\n\0\0\x80\x3f";
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SifReader::new();
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        assert!(reader.timestamps.is_empty());
        assert_eq!(reader.open_bytes(0).unwrap(), 1f32.to_le_bytes());
        reader.set_metadata_options(MetadataOptions::default());
        reader.set_id(&path).unwrap();
        assert_eq!(reader.timestamps, [0.25]);
        assert_eq!(reader.open_bytes(0).unwrap(), 1f32.to_le_bytes());
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solis_preserves_flag_like_pixel_bytes_and_rejects_short_layout() {
        let path = tmp("solis_flag_like_pixel.sif");
        let mut data =
            b"Andor Technology\nPixel number65538 1 1 1 1 1 1 1 1\n65538 1 1 1 1 1 1 0\n0\n"
                .to_vec();
        data.extend_from_slice(b"0\n\x80\x3f");
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), b"0\n\x80\x3f");
        reader.close().unwrap();
        std::fs::write(
            &path,
            b"Andor Technology\nPixel number65538 1 1 1 1 1 1\n65538 1 1 1 1 1 1 0\n123456789012",
        )
        .unwrap();
        assert!(reader.set_id(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solis_footer_distinguishes_flag_like_samples_from_real_flags() {
        let path = tmp("solis_trailer.sif");
        let header=b"Andor Technology\n65567 1\nPixel number65538 1 1 1 1 1 1 1 1\n65538 1 1 1 1 1 1 0\n0\n";
        for (prefix, pixel, tail) in [
            (&b""[..], b"0\n\x80\x3f", &b"0\n0\n"[..]),
            (b"", b"1\n\x80\x3f", b"0\n1\n65559 0 0 1\n"),
            (b"0\n", b"\x00\x00\x80\x3f", b"0\n0\n"),
        ] {
            std::fs::write(&path, [header.as_slice(), prefix, pixel, tail].concat()).unwrap();
            let mut reader = SifReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), pixel.as_slice());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn detector_hint_with_plausible_count_defers_to_layout_record() {
        let path = tmp("detector_count.sif");
        let mut data=b"Andor Technology\nXdet 1\nYdet 1\n4\nPixel number65538 1 1 2 1 1 1 2 2\n65538 1 1 2 1 1 1 0\n0\n".to_vec();
        data.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn detector_hint_before_solis_binary_header_does_not_hide_acquisition() {
        let path = tmp("detector_solis_metadata.sif");
        let mut data = b"Andor Technology\nXdet 1\nYdet 1\n4\n65538 2048\n".to_vec();
        data.extend([0; 2048]);
        data.extend_from_slice(b"\n65538 \x01 \x03 \x00 0\nPixel number65538 1 1 2 1 1 1 2 2\n65538 1 1 2 1 1 1 0\n0\n");
        data.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();

        // Ordinary inline raster data still stops lookahead promptly,
        // even if an appended comment resembles a layout.
        let mut raw = &b"\0\0\x80?\nPixel number 1 2 1 1 1\n"[..];
        assert!(!has_layout_ahead(&mut raw, false).unwrap());
    }

    #[test]
    fn solis_version_before_detector_hint_keeps_binary_comments_in_header() {
        let path = tmp("solis_before_detector.sif");
        let mut data = b"Andor Technology\n65538 1\nXdet 1\nYdet 1\n4\n\0\0\0\0\nPixel number65538 1 1 2 1 1 1 2 2\n65538 1 1 2 1 1 1 0\n0\n".to_vec();
        data.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn solis_tab_delimited_version_skips_second_timestamp_list() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = b"Andor Technology\n65567\t1\nXdet 1\nYdet 1\n4\n\0\0\0\0\nPixel number65538 1 1 1 1 1 1 1 1\n65538 1 1 1 1 1 1 0\n250000\n1\n10000\n".to_vec();
        bytes.extend(1f32.to_le_bytes());
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(file.path()).unwrap();
        assert_eq!(reader.timestamps, [0.25]);
        assert_eq!(reader.open_bytes(0).unwrap(), 1f32.to_le_bytes());
    }

    #[test]
    fn detector_hint_with_intervening_comments_defers_to_layout() {
        let path = tmp("detector_comment.sif");
        let mut data = b"Andor Technology\nXdet 1\nYdet 1\n4\nCamera settings\n  Pixel number 1 2 1 1 1\n0 0 0 1 0 1 1\n".to_vec();
        data.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        data.extend([0; 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn detector_hint_before_long_comment_does_not_hide_acquisition() {
        let path = tmp("long_detector_comment.sif");
        let mut data = b"Andor Technology\nXdet 1\nYdet 1\n4\n".to_vec();
        data.extend(std::iter::repeat_n(b'C', 16384));
        data.extend_from_slice(b"\nPixel number6\n4\nPixel number 1 2 1 1 1\n0 0 0 1 0 1 1\n");
        data.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        data.extend([0; 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        reader.close().unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn sif_rejects_header_overlap_and_oversize_payloads() {
        let path = tmp("overlap.sif");
        std::fs::write(
            &path,
            b"Andor Technology
Pixel number 1 2 2 1 1
0 1 1 2 2 1 1
12345678",
        )
        .unwrap();
        assert!(SifReader::new().set_id(&path).is_err());
        assert!(payload_bytes(u32::MAX, u32::MAX, 1).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sif_detection_matches_java_magic_at_start() {
        let reader = SifReader::new();
        assert!(reader.is_this_type_by_bytes(b"Andor Technology"));
        assert!(!reader.is_this_type_by_bytes(b"prefix Andor Technology"));
    }

    #[test]
    fn detector_metadata_does_not_override_explicit_legacy_layout() {
        let path = tmp("detector_hints.sif");
        let mut data =
            b"Andor Technology\nXdet 512\nYdet 512\n16\nPixel number 1 -1 -1 1 1\n0 0 0 1 0 1 1\n"
                .to_vec();
        data.extend(1f32.to_le_bytes());
        data.extend(2f32.to_le_bytes());
        data.extend([0; 8]);
        std::fs::write(&path, data).unwrap();
        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            2f32.to_le_bytes()
        );
        reader.close().unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn java_pixel_number_header_uses_coordinate_dimensions_when_declared_xy_zero() {
        let path = tmp("pixel_number_zero_declared_xy.sif");
        let mut data = Vec::new();
        data.extend_from_slice(b"Andor Technology Multi-Channel File\n");
        data.extend_from_slice(b"Pixel number 1 0 0 1 1\n");
        data.extend_from_slice(b"0 1 1 2 4 1 1\n");

        let mut plane = Vec::new();
        for value in 1u32..=8 {
            plane.extend_from_slice(&(value as f32).to_le_bytes());
        }
        data.extend_from_slice(&plane);
        data.extend_from_slice(&[0u8; FOOTER_SIZE as usize]);
        std::fs::write(&path, data).unwrap();

        let mut reader = SifReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 4);
        assert_eq!(meta.size_c, 1);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_t, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), plane);
    }
}
