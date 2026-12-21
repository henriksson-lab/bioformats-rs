//! EPS/PostScript format reader.
//!
//! This reader supports the Java Bio-Formats raster subset: EPS files with
//! inline `image`/`colorimage` pixel payloads. Vector-only PostScript still
//! requires a full interpreter and remains unsupported.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;

// Sub-byte samples and separate colorimage sources are byte-aligned
// independently on each scanline. Decode only the requested packed span.
struct PackedLayout {
    depth: usize,
    sources: usize,
    source_bytes: usize,
}

impl PackedLayout {
    fn region(
        &self,
        input: &mut (impl Read + Seek),
        offset: u64,
        channels: usize,
        (x, y, w, h): (u32, u32, u32, u32),
    ) -> Result<Vec<u8>> {
        let samples = channels / self.sources;
        let per_byte = 8 / self.depth;
        let first = x as usize * samples;
        let skip = first % per_byte;
        let count = w as usize * samples;
        let mut row = vec![0u8; (skip + count).div_ceil(per_byte)];
        let output_len = count
            .checked_mul(self.sources)
            .and_then(|n| n.checked_mul(h as usize))
            .ok_or_else(|| {
                BioFormatsError::InvalidData("EPS expanded raster size overflow".into())
            })?;
        let mut out = Vec::new();
        out.try_reserve_exact(output_len)
            .map_err(|_| BioFormatsError::InvalidData("EPS expanded raster too large".into()))?;
        out.resize(output_len, 0);
        let start = offset
            + (y as u64 * self.sources as u64) * self.source_bytes as u64
            + (first / per_byte) as u64;
        input.seek(SeekFrom::Start(start))?;
        // A separate-source RGB raster can otherwise issue three tiny
        // file reads per row. Buffer only contiguous source rows so
        // sparse column crops still read exactly their packed spans.
        let capacity = if row.len() == self.source_bytes && row.len() < 8192 {
            (h as usize * self.sources * row.len()).min(64 * 1024)
        } else {
            0
        };
        let mut input = BufReader::with_capacity(capacity, input);
        let max = (1u16 << self.depth) - 1;
        for (i, dst) in out.chunks_exact_mut(count * self.sources).enumerate() {
            for source in 0..self.sources {
                if (i > 0 || source > 0) && row.len() != self.source_bytes {
                    input.seek(SeekFrom::Start(
                        start + (i * self.sources + source) as u64 * self.source_bytes as u64,
                    ))?;
                }
                input.read_exact(&mut row)?;
                if self.depth == 8 {
                    for (pixel, &value) in dst.chunks_exact_mut(self.sources).zip(&row) {
                        pixel[source] = value;
                    }
                    continue;
                }
                for (j, pixel) in dst.chunks_exact_mut(self.sources).enumerate() {
                    let sample = skip + j;
                    let shift = 8 - self.depth * (1 + sample % per_byte);
                    let value = u16::from(row[sample / per_byte] >> shift) & max;
                    pixel[source] = (value * 255 / max) as u8;
                }
            }
        }
        Ok(out)
    }
}

// Keep the backing TIFF alive until its reader closes, including on
// platforms which do not allow deleting open files.
struct TiffPreview {
    reader: Box<crate::tiff::TiffReader>,
    samples: u32,
    native_fourth_sample: bool,
    #[cfg(test)]
    region_reads: usize,
    _path: tempfile::TempPath,
}
impl TiffPreview {
    fn region(&mut self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        #[cfg(test)]
        {
            self.region_reads += 1;
        }
        let pixels = self.reader.open_bytes_region(0, x, y, w, h)?;
        let meta = self.reader.metadata();
        if let Some(lut) = meta
            .lookup_table
            .as_ref()
            .filter(|_| matches!(self.samples, 1 | 2))
        {
            // TIFF may supply an extra alpha sample alongside each index.
            // Expand directly from the cropped planar or chunky buffer.
            let bytes = meta.pixel_type.bytes_per_sample();
            let samples = self.samples as usize;
            let count = pixels.len() / (bytes * samples);
            let mut expanded = Vec::with_capacity(count * (samples + 2));
            for pixel in 0..count {
                let sample = |channel: usize| {
                    let pos = if meta.is_interleaved {
                        pixel * samples + channel
                    } else {
                        channel * count + pixel
                    } * bytes;
                    if bytes == 1 {
                        u16::from(pixels[pos])
                    } else {
                        let pair = [pixels[pos], pixels[pos + 1]];
                        if meta.is_little_endian {
                            u16::from_le_bytes(pair)
                        } else {
                            u16::from_be_bytes(pair)
                        }
                    }
                };
                let i = sample(0) as usize;
                expanded.push((lut.red.get(i).copied().unwrap_or(0) >> 8) as u8);
                expanded.push((lut.green.get(i).copied().unwrap_or(0) >> 8) as u8);
                expanded.push((lut.blue.get(i).copied().unwrap_or(0) >> 8) as u8);
                if samples == 2 {
                    let max = (1u32 << meta.bits_per_pixel.clamp(1, 16)) - 1;
                    expanded.push(((u32::from(sample(1)) * 255 + max / 2) / max) as u8);
                }
            }
            return Ok(expanded);
        }
        if meta.is_rgb && !meta.is_interleaved {
            let crop = ImageMetadata {
                size_x: w,
                size_y: h,
                size_c: self.samples,
                is_rgb: true,
                is_interleaved: false,
                pixel_type: meta.pixel_type,
                ..Default::default()
            };
            return crate::common::writer::to_interleaved_samples(&crop, &pixels);
        }
        Ok(pixels)
    }
}

pub struct EpsReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixels: Vec<u8>,
    raw: Option<(fs::File, u64)>,
    packed: Option<PackedLayout>,
    preview: Option<TiffPreview>,
}

impl EpsReader {
    pub fn new() -> Self {
        EpsReader {
            path: None,
            meta: None,
            pixels: Vec::new(),
            raw: None,
            packed: None,
            preview: None,
        }
    }

    /// Attempt to read the embedded TIFF preview of a DOS EPS file. Returns
    /// `Ok(None)` if no valid TIFF preview is present.
    fn try_tiff_preview(
        &self,
        source: &mut fs::File,
        header: &[u8; 30],
    ) -> Result<Option<(ImageMetadata, TiffPreview)>> {
        let offset = u64::from(u32::from_le_bytes(header[20..24].try_into().unwrap()));
        let len = u64::from(u32::from_le_bytes(header[24..28].try_into().unwrap()));
        if offset < 30 || len < 4 || offset + len > source.metadata()?.len() {
            return Ok(None);
        }
        source.seek(SeekFrom::Start(offset))?;
        let mut signature = [0; 4];
        source.read_exact(&mut signature)?;
        if !matches!(&signature, b"II*\0" | b"MM\0*") {
            return Ok(None);
        }

        // DOS EPS files can contain large, unrelated PostScript and metafile
        // sections. Stream only the TIFF preview to the path-based reader.
        let mut file = tempfile::Builder::new().suffix(".tif").tempfile()?;
        file.write_all(&signature)?;
        let copied = std::io::copy(&mut source.take(len - 4), &mut file)?;
        if copied != len - 4 {
            return Err(BioFormatsError::InvalidData(
                "EPS: truncated TIFF preview".into(),
            ));
        }
        let (file, tmp) = file.into_parts();
        let mut reader = match crate::tiff::TiffReader::from_first_ifd(file, tmp.as_ref()) {
            Ok(reader) => reader,
            Err(error) => {
                // A damaged optional preview must not hide a usable inline image.
                let ps_offset = u64::from(u32::from_le_bytes(header[4..8].try_into().unwrap()));
                let ps_len = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
                if ps_offset >= 30 && ps_len >= 4 && ps_offset + ps_len <= source.metadata()?.len()
                {
                    return Ok(None);
                }
                return Err(error);
            }
        };
        use crate::tiff::ifd::{tag, IfdValue, Photometric};
        // EPSReader.readPlane returns the original inks and extra samples.
        // The TIFF inversion also flips alpha on WhiteIsZero images with
        // extra samples. Keep raw values there and for CMYK, while ordinary
        // single-channel grayscale retains its display polarity.
        let cmyk = reader
            .ifd(0)
            .is_some_and(|ifd| ifd.photometric() == Photometric::Cmyk);
        let white_with_extras = reader.metadata().size_c > 1
            && reader
                .ifd(0)
                .is_some_and(|ifd| ifd.photometric() == Photometric::MinIsWhite);
        if cmyk || white_with_extras {
            reader.ifd_mut(0).unwrap().entries.insert(
                tag::PHOTOMETRIC_INTERPRETATION,
                IfdValue::Short(vec![Photometric::MinIsBlack as u16]),
            );
        }
        let mut meta = reader.metadata().clone();
        let samples = meta.size_c;
        if meta.is_rgb {
            meta.is_interleaved = true;
        }
        if matches!(meta.size_c, 1 | 2) && meta.lookup_table.take().is_some() {
            if !matches!(meta.pixel_type.bytes_per_sample(), 1 | 2) {
                return Err(BioFormatsError::UnsupportedFormat(
                    "EPS unsupported TIFF palette index depth".into(),
                ));
            }
            meta.pixel_type = PixelType::Uint8;
            meta.bits_per_pixel = 8;
            meta.size_c += 2;
            meta.is_rgb = true;
            meta.is_interleaved = true;
            meta.is_indexed = false;
        }
        // The thumbnail area filter expects unassociated alpha. A fourth
        // sample can instead be black ink, an unspecified component, or
        // already premultiplied alpha. Preserve those samples as stored.
        // The first extra sample is the fourth component only for RGB
        // or a palette index expanded to RGB. Gray can have three extras.
        let native_fourth_sample = meta.size_c == 4
            && !reader.ifd(0).is_some_and(|ifd| {
                matches!(
                    (ifd.photometric(), samples),
                    (Photometric::Rgb, 4) | (Photometric::Palette, 2)
                ) && ifd.get_u16(tag::EXTRA_SAMPLES) == Some(2)
            });
        Ok(Some((
            meta,
            TiffPreview {
                reader: Box::new(reader),
                samples,
                native_fourth_sample,
                #[cfg(test)]
                region_reads: 0,
                _path: tmp,
            },
        )))
    }
}

impl Default for EpsReader {
    fn default() -> Self {
        Self::new()
    }
}

// Accept CR, LF and CRLF. Do not skip whitespace after the line break,
// as even a single space can be the first byte of a binary image.
fn read_ps_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(!line.is_empty());
        }
        let n = buf
            .iter()
            .position(|b| matches!(*b, b'\r' | b'\n'))
            .unwrap_or(buf.len());
        line.extend_from_slice(&buf[..n]);
        if let Some(&end) = buf.get(n) {
            reader.consume(n + 1);
            if end == b'\r' && reader.fill_buf()?.first() == Some(&b'\n') {
                reader.consume(1);
            }
            return Ok(true);
        }
        reader.consume(n);
    }
}

// Hide literal strings and trailing comments from the raster scanner.
// Braces and percent signs inside PostScript strings are ordinary text.
fn ps_code<'a>(line: &'a str, string_depth: &mut usize) -> std::borrow::Cow<'a, str> {
    if *string_depth == 0 && !line.contains('(') {
        return std::borrow::Cow::Borrowed(line.split('%').next().unwrap_or("").trim_end());
    }
    let mut code = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '(' => {
                *string_depth += 1;
                code.push(' ');
            }
            '\\' if *string_depth > 0 => {
                chars.next();
            }
            ')' if *string_depth > 0 => *string_depth -= 1,
            _ if *string_depth > 0 => {}
            '%' => break,
            _ => code.push(c),
        }
    }
    code.truncate(code.trim_end().len());
    std::borrow::Cow::Owned(code)
}

// A slash terminates the preceding name but belongs to the next literal.
// Keep it attached to that name so "M/S load" and "M /S load" agree.
fn ps_fields(line: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    line.match_indices('/')
        .map(|(i, _)| i)
        .chain(std::iter::once(line.len()))
        .flat_map(move |end| {
            let part = &line[start..end];
            start = end;
            part.split_inclusive(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '{' | '}'))
        })
}

// A named %ImageData operator may wrap both the row reader and the
// colorimage invocation. Preserve their encoding and component layout.
#[derive(Clone, Copy, Default)]
struct RasterProcedure {
    binary: Option<bool>,
    color: Option<ColorImage>,
}

#[derive(Clone, Copy)]
enum ColorImage {
    // A wrapper such as /I {colorimage} gets its operands from the caller.
    Caller,
    // /I {3 colorimage} leaves only the separate-sources flag to the caller.
    CallerFlag(u32),
    Fixed(u32, bool),
}

fn parse_eps_int(value: &str) -> Option<i32> {
    value.parse::<i32>().ok()
}

fn parse_positive_eps_u32(value: &str, label: &str) -> Result<u32> {
    let parsed = value
        .parse::<i64>()
        .map_err(|_| BioFormatsError::UnsupportedFormat(format!("EPS invalid {label}")))?;
    u32::try_from(parsed)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| BioFormatsError::UnsupportedFormat(format!("EPS invalid {label}")))
}

// Decode hex once. Keep small rasters in memory and spill larger ones
// to a seekable anonymous file so crops need no full-plane allocation.
const EPS_MEMORY_LIMIT: usize = 8 * 1024 * 1024;
fn parse_hex_payload(
    reader: &mut impl BufRead,
    expected: usize,
    output: &mut impl Write,
) -> Result<()> {
    let mut out = Vec::with_capacity(expected.min(65536));
    let mut decoded = 0;
    let mut high: Option<u8> = None;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        for &byte in bytes {
            let Some(nibble) = (byte as char).to_digit(16).map(|v| v as u8) else {
                if byte.is_ascii_whitespace() {
                    continue;
                }
                return Err(BioFormatsError::InvalidData(format!(
                    "EPS raster payload contains non-hex byte 0x{byte:02x}"
                )));
            };
            if let Some(h) = high.take() {
                out.push((h << 4) | nibble);
                if out.len() == expected - decoded || out.len() == 65536 {
                    output.write_all(&out)?;
                    decoded += out.len();
                    if decoded == expected {
                        return Ok(());
                    }
                    out.clear();
                }
            } else {
                high = Some(nibble);
            }
        }
        let consumed = bytes.len();
        reader.consume(consumed);
    }
    Err(BioFormatsError::InvalidData(format!(
        "EPS raster payload ended after {} bytes, expected {}",
        decoded + out.len(),
        expected
    )))
}

impl FormatReader for EpsReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("eps") | Some("epsi") | Some("ps"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.len() < 4 {
            return false;
        }
        // DOS EPS binary header with embedded TIFF preview: C5 D0 D3 C6.
        if header[0..4] == [0xC5, 0xD0, 0xD3, 0xC6] {
            return true;
        }
        // Must start with "%!" and contain "PS" in first 32 bytes.
        let starts = header.starts_with(b"%!");
        let window = &header[..header.len().min(32)];
        let has_ps = window.windows(2).any(|w| w == b"PS");
        starts && has_ps
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut source = fs::File::open(path)?;
        let mut header = [0u8; 30];
        let size = source.metadata()?.len();
        let n = size.min(header.len() as u64) as usize;
        source.read_exact(&mut header[..n])?;
        let (start, len) = if n == 30 && header.starts_with(&[0xC5, 0xD0, 0xD3, 0xC6]) {
            if let Some((mut meta, preview)) = self.try_tiff_preview(&mut source, &header)? {
                // Report the EPS basename, independent of the temporary file.
                if let Some(name) = path.file_name() {
                    meta.series_metadata.insert(
                        "image_name".into(),
                        MetadataValue::String(name.to_string_lossy().into_owned()),
                    );
                }
                self.meta = Some(meta);
                self.preview = Some(preview);
                self.path = Some(path.to_path_buf());
                return Ok(());
            }
            let start = u64::from(u32::from_le_bytes(header[4..8].try_into().unwrap()));
            let len = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
            if start + len > size {
                return Err(BioFormatsError::UnsupportedFormat(
                    "EPS: missing PostScript section".into(),
                ));
            }
            (start, len)
        } else {
            (0, size)
        };
        source.seek(SeekFrom::Start(start))?;
        let mut input = BufReader::new(source.take(len));
        let mut record = Vec::new();
        let mut signature = false;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut channels = 1u32;
        let mut binary = false;
        let mut depth = 8;
        let mut separate_sources = false;
        let mut previous_token = String::new();
        let mut last_token = String::new();
        let mut found_image = false;
        let mut image_operator = "image".to_string();
        let mut metadata = HashMap::new();
        metadata.insert(
            "format".into(),
            MetadataValue::String("Encapsulated PostScript".into()),
        );

        let mut operands = Vec::<u32>::new();
        let mut pending_matrix = None;
        let mut pending_source_name = None;
        let mut named_source = None;
        let mut procedures = HashMap::<String, RasterProcedure>::new();
        let mut loaded_alias = None;
        let mut literal_name = String::new();
        let mut procedure_name = String::new();
        let mut procedure_depth = 0usize;
        let mut string_depth = 0usize;
        while read_ps_line(&mut input, &mut record)? {
            let line = String::from_utf8_lossy(&record);
            let trimmed = line.trim();
            if !signature {
                if trimmed.is_empty() {
                    continue;
                }
                if !trimmed.starts_with("%!PS") {
                    break;
                }
                signature = true;
            }
            let code;
            let trimmed = if string_depth == 0 && trimmed.starts_with('%') {
                trimmed
            } else {
                code = ps_code(trimmed, &mut string_depth);
                code.as_ref()
            };
            // The image matrix and source procedure can occupy separate
            // lines. Page bounds are in points and need not equal raster size.
            if !trimmed.starts_with('%') {
                // PostScript delimiters terminate tokens even without spaces.
                // Dimensions and depth can be split over several lines.
                // Keep only consecutive numeric operands before a matrix
                // or an inline image operation, never numbers inside a matrix.
                let mut found = false;
                for field in ps_fields(trimmed) {
                    // An operator at the end of a procedure definition
                    // line is not the start of inline pixel data.
                    let in_procedure = procedure_depth > 0;
                    if field.ends_with('{') {
                        procedure_depth += 1;
                    } else if field.ends_with('}') {
                        procedure_depth = procedure_depth.saturating_sub(1);
                    }
                    let token = field.trim_end_matches(['[', ']', '{', '}']).trim();
                    // Resolve /S load identically inside a named image
                    // procedure and at top level. Keep the preceding token
                    // across whitespace, comments and line boundaries.
                    if !token.is_empty() {
                        // Other procedures in the prologue may read data with
                        // a different encoding than the selected source.
                        let operator = if token == "load" {
                            last_token.strip_prefix('/').unwrap_or(token)
                        } else {
                            token
                        };
                        let mut source = procedures.get(operator).copied().unwrap_or_default();
                        match operator {
                            "readstring" => source.binary = Some(true),
                            "readhexstring" => source.binary = Some(false),
                            "colorimage" => source.color = Some(ColorImage::Caller),
                            _ => {}
                        }
                        // /I /colorimage load def is the direct alias form of
                        // /I {colorimage} bind def. Require the final def so
                        // a row source /S load never creates an alias.
                        if let Some((name, procedure)) = loaded_alias.take() {
                            if token == "def" {
                                procedures.insert(name, procedure);
                            }
                        }
                        if !in_procedure
                            && token == "load"
                            && last_token.starts_with('/')
                            && (source.binary.is_some() || source.color.is_some())
                        {
                            if let Some(name) = previous_token.strip_prefix('/') {
                                loaded_alias = Some((name.to_owned(), source));
                            }
                        }
                        source.color = match source.color {
                            Some(ColorImage::Caller)
                                if matches!(previous_token.as_str(), "true" | "false") =>
                            {
                                Some(ColorImage::Fixed(
                                    last_token.parse().unwrap_or(3),
                                    previous_token == "true",
                                ))
                            }
                            Some(ColorImage::Caller) if in_procedure => Some(
                                last_token
                                    .parse()
                                    .map_or(ColorImage::Caller, ColorImage::CallerFlag),
                            ),
                            Some(ColorImage::CallerFlag(count))
                                if matches!(last_token.as_str(), "true" | "false") =>
                            {
                                Some(ColorImage::Fixed(count, last_token == "true"))
                            }
                            color => color,
                        };
                        if let Some(encoding) = source.binary {
                            binary = encoding;
                        }
                        if in_procedure
                            && !procedure_name.is_empty()
                            && (source.binary.is_some() || source.color.is_some())
                        {
                            let proc = procedures.entry(procedure_name.clone()).or_default();
                            proc.binary = source.binary.or(proc.binary);
                            proc.color = source.color.or(proc.color);
                        }
                        if !in_procedure
                            && (token == "colorimage" || token == image_operator)
                            && trimmed.ends_with(token)
                        {
                            if let Some(color) = source.color {
                                (channels, separate_sources) = match color {
                                    ColorImage::Fixed(count, separate) => (count, separate),
                                    ColorImage::CallerFlag(count) => (count, false),
                                    ColorImage::Caller => (3, false),
                                };
                            }
                            found = true;
                        }
                        std::mem::swap(&mut previous_token, &mut last_token);
                        last_token.clear();
                        last_token.push_str(token);
                    }
                    if in_procedure {
                        continue;
                    }
                    // Track the encoding of a named source such as
                    // /S {currentfile ... readhexstring pop} bind def.
                    // Its name and opening brace can occupy separate lines.
                    if !token.is_empty() {
                        literal_name.clear();
                        if let Some(name) = token.strip_prefix('/') {
                            literal_name.push_str(name);
                        }
                    }
                    if field.ends_with('{') {
                        std::mem::swap(&mut literal_name, &mut procedure_name);
                        literal_name.clear();
                        if !procedure_name.is_empty() {
                            procedures.remove(&procedure_name);
                        }
                    } else if field.ends_with(['[', ']', '}']) {
                        literal_name.clear();
                    }
                    // A PostScript identity matrix can be constructed with
                    // "matrix" instead of an explicit six-element array.
                    // Keep pending numbers across source procedures until
                    // the following operator identifies their use. For
                    // example, 0 1 4 { pop } for is a loop in a prologue.
                    let image_operand = token == image_operator
                        || matches!(token, "matrix" | "colorimage" | "true" | "false");
                    if !token.is_empty() {
                        // A literal procedure name followed by load places the
                        // source procedure on the stack, just like { ... }.
                        let source_name = pending_source_name.take();
                        let matrix = pending_matrix.take();
                        if let Ok(value) = token.parse::<u32>() {
                            if operands.len() == 3 {
                                operands.remove(0);
                            }
                            operands.push(value);
                        } else if !image_operand {
                            // A named matrix can follow the three numeric
                            // operands. Only accept it before a source
                            // procedure. Both can span lines and comments.
                            match token {
                                // These preserve a source already on the stack.
                                "dup" | "bind" | "readonly" | "executeonly" => {}
                                "load" => named_source = source_name,
                                _ => {
                                    if token.starts_with('/') && token.len() > 1 {
                                        // Separate colorimage sources can each
                                        // use /name load. Keep the matrix
                                        // dimensions across all three loads.
                                        pending_source_name = matrix.or(named_source);
                                    }
                                    named_source = None;
                                }
                            }
                            if let [x, y, bits] = operands.as_slice() {
                                if !token.starts_with('/') {
                                    pending_matrix = Some((*x, *y, *bits));
                                }
                            }
                            operands.clear();
                        }
                    }
                    if field.ends_with('{') {
                        pending_source_name = None;
                        if let Some(size) = pending_matrix.take() {
                            named_source = Some(size);
                        }
                    } else if field.ends_with(['[', ']', '}']) {
                        pending_source_name = None;
                        pending_matrix = None;
                        named_source = None;
                    }
                    if field.ends_with('[') || image_operand {
                        if let [x, y, bits] = operands.as_slice() {
                            if *x == 0 || *y == 0 {
                                return Err(BioFormatsError::UnsupportedFormat(
                                    "EPS image operator has non-positive dimensions".into(),
                                ));
                            }
                            width = *x;
                            height = *y;
                            depth = *bits;
                        }
                        operands.clear();
                    } else if field.ends_with([']', '}']) {
                        operands.clear();
                    }
                }
                if found && procedure_depth == 0 && string_depth == 0 {
                    if let Some(size) = named_source {
                        (width, height, depth) = size;
                    }
                    found_image = true;
                    break;
                }
            }
            if trimmed == "%%EOF" {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("%%BoundingBox:") {
                let bb: Vec<&str> = rest.split_whitespace().collect();
                if bb.len() >= 4 {
                    let x0 = parse_eps_int(bb[0]).ok_or_else(|| {
                        BioFormatsError::UnsupportedFormat(
                            "EPS BoundingBox is not integer-valued".into(),
                        )
                    })?;
                    let y0 = parse_eps_int(bb[1]).ok_or_else(|| {
                        BioFormatsError::UnsupportedFormat(
                            "EPS BoundingBox is not integer-valued".into(),
                        )
                    })?;
                    let x1 = parse_eps_int(bb[2]).ok_or_else(|| {
                        BioFormatsError::UnsupportedFormat(
                            "EPS BoundingBox is not integer-valued".into(),
                        )
                    })?;
                    let y1 = parse_eps_int(bb[3]).ok_or_else(|| {
                        BioFormatsError::UnsupportedFormat(
                            "EPS BoundingBox is not integer-valued".into(),
                        )
                    })?;
                    if x1 <= x0 || y1 <= y0 {
                        return Err(BioFormatsError::UnsupportedFormat(
                            "EPS BoundingBox has non-positive dimensions".into(),
                        ));
                    }
                    // A page description can follow %ImageData. Its units
                    // are points and must not overwrite known raster sizes.
                    if width == 0 || height == 0 {
                        width = x1.abs_diff(x0);
                        height = y1.abs_diff(y0);
                    }
                    metadata.insert(
                        "X-coordinate of origin".into(),
                        MetadataValue::Int(x0 as i64),
                    );
                    metadata.insert(
                        "Y-coordinate of origin".into(),
                        MetadataValue::Int(y0 as i64),
                    );
                }
            } else if let Some(rest) = trimmed.strip_prefix("%ImageData:") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() >= 4 {
                    width = parse_positive_eps_u32(parts[0], "ImageData width")?;
                    height = parse_positive_eps_u32(parts[1], "ImageData height")?;
                    depth = parse_positive_eps_u32(parts[2], "ImageData depth")?;
                    channels = parse_positive_eps_u32(parts[3], "ImageData channel count")?;
                    for token in parts.iter().skip(4) {
                        let candidate = token.trim().trim_matches('"');
                        if !candidate.is_empty()
                            && (token.starts_with('"') || candidate.parse::<i32>().is_err())
                        {
                            image_operator = candidate.to_string();
                        }
                    }
                }
            } else if trimmed.starts_with("%%BeginBinary") {
                binary = true;
            } else if trimmed.starts_with("%%") {
                if let Some((key, value)) = trimmed.split_once(':') {
                    metadata.insert(
                        key.trim_start_matches('%').to_string(),
                        MetadataValue::String(value.trim().to_string()),
                    );
                }
            }
        }
        if !signature {
            return Err(BioFormatsError::UnsupportedFormat(
                "EPS: not a PostScript file and no embedded TIFF preview found".into(),
            ));
        }
        if !found_image {
            return Err(BioFormatsError::UnsupportedFormat(
                "EPS vector data without inline image pixels is not supported".into(),
            ));
        };
        if width == 0 || height == 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "EPS raster dimensions were not found".into(),
            ));
        }
        if channels != 1 && channels != 3 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "EPS reader supports 1 or 3 channels, got {}",
                channels
            )));
        }

        if !matches!(depth, 1 | 2 | 4 | 8) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "EPS unsupported sample depth {depth}"
            )));
        }
        let sources = if separate_sources {
            channels as usize
        } else {
            1
        };
        let samples_per_source = (width as usize)
            .checked_mul(channels as usize / sources)
            .ok_or_else(|| BioFormatsError::InvalidData("EPS row size overflow".into()))?;
        let source_bytes = samples_per_source.div_ceil(8 / depth as usize);
        let expected = source_bytes
            .checked_mul(sources)
            .and_then(|n| n.checked_mul(height as usize))
            .ok_or_else(|| BioFormatsError::InvalidData("EPS raster size overflow".into()))?;
        let pixels = if binary {
            let remaining = input.get_ref().limit() + input.buffer().len() as u64;
            if remaining < expected as u64 {
                return Err(BioFormatsError::InvalidData(format!(
                    "EPS binary payload ended after {remaining} bytes, expected {expected}"
                )));
            }
            self.raw = Some((input.into_inner().into_inner(), start + len - remaining));
            Vec::new()
        } else if expected > EPS_MEMORY_LIMIT {
            let mut file = tempfile::tempfile()?;
            parse_hex_payload(&mut input, expected, &mut file)?;
            self.raw = Some((file, 0));
            Vec::new()
        } else {
            let mut pixels = Vec::with_capacity(expected);
            parse_hex_payload(&mut input, expected, &mut pixels)?;
            pixels
        };
        if depth != 8 || sources != 1 {
            self.packed = Some(PackedLayout {
                depth: depth as usize,
                sources,
                source_bytes,
            });
        }
        self.meta = Some(ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: 1,
            size_c: channels,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 1,
            dimension_order: DimensionOrder::XYCZT,
            is_rgb: channels == 3,
            is_interleaved: true,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            series_metadata: metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.pixels = pixels;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.pixels = Vec::new();
        self.raw = None;
        self.packed = None;
        self.preview = None;
        Ok(())
    }

    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.series_count() {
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
        self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if self.raw.is_some() || self.packed.is_some() || self.preview.is_some() {
            let meta = self.metadata();
            return self.open_bytes_region(0, 0, 0, meta.size_x, meta.size_y);
        }
        Ok(self.pixels.clone())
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
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let samples = if meta.is_rgb { meta.size_c as usize } else { 1 };
        if let Some(preview) = &mut self.preview {
            crate::common::region::validate_region("EPS", meta.size_x, meta.size_y, x, y, w, h)?;
            return preview.region(x, y, w, h);
        }
        if let Some(packing) = &self.packed {
            crate::common::region::validate_region("EPS", meta.size_x, meta.size_y, x, y, w, h)?;
            return match &mut self.raw {
                Some((file, offset)) => packing.region(file, *offset, samples, (x, y, w, h)),
                None => packing.region(
                    &mut std::io::Cursor::new(&self.pixels),
                    0,
                    samples,
                    (x, y, w, h),
                ),
            };
        }
        if let Some((file, offset)) = &mut self.raw {
            crate::common::region::validate_region("EPS", meta.size_x, meta.size_y, x, y, w, h)?;
            let stride = u64::from(meta.size_x) * samples as u64;
            let start = *offset + u64::from(y) * stride + u64::from(x) * samples as u64;
            let row = w as usize * samples;
            let mut out = vec![0; row * h as usize];
            crate::common::io::read_raw_rows(file, start, stride, row, &mut out)?;
            return Ok(out);
        }
        crate::common::region::crop_full_plane("EPS", &self.pixels, meta, samples, x, y, w, h)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let mut ome =
            crate::common::ome_metadata::OmeMetadata::from_image_metadata(self.meta.as_ref()?);
        // MetadataTools.populatePixels uses the input basename. Keep any
        // explicit image name supplied by the file.
        if let Some(image) = ome.images.first_mut() {
            if image.name.is_none() {
                image.name = self
                    .path
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|name| name.to_string_lossy().into_owned());
            }
        }
        Some(ome)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        // TIFF unpacks integers without rescaling them. The gray transfer
        // curve for a full byte or word can exceed the stored sample range.
        if let Some(preview) = &self.preview {
            let bits = preview.reader.metadata().bits_per_pixel;
            let packed = !bits.is_multiple_of(8);
            let native = preview.native_fourth_sample
                || self
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.bits_per_pixel < 16 && m.bits_per_pixel != 8);
            // TIFF reads whole strips for separate planes and photometric
            // conversions too. Keep sparse reads for tiles and direct columns.
            use crate::tiff::ifd::{tag, Compression, Photometric};
            if let Some(ifd) = preview.reader.ifd(0).filter(|ifd| {
                !ifd.is_tiled()
                    && (packed
                        || ifd.compression() != Compression::None
                        || (ifd.planar_configuration() == 2 && preview.samples > 1)
                        || ifd.get_u16(tag::FILL_ORDER) == Some(2)
                        || matches!(
                            ifd.photometric(),
                            Photometric::MinIsWhite | Photometric::YCbCr
                        ))
            }) {
                let rows = ifd
                    .get_u32(tag::ROWS_PER_STRIP)
                    .unwrap_or(preview.reader.metadata().size_y);
                return crate::common::thumbnail::strip_thumbnail(self, plane_index, native, rows);
            }
            if native {
                return crate::common::thumbnail::native_region_thumbnail(self, plane_index);
            }
        }
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }
}

// ---------------------------------------------------------------------------
// EPS Writer
// ---------------------------------------------------------------------------

use crate::common::writer::FormatWriter;
use std::io::Write;

struct EpsLayout {
    size_x: u32,
    size_y: u32,
    size_c: u32,
    is_interleaved: bool,
}

pub struct EpsWriter {
    path: Option<PathBuf>,
    meta: Option<EpsLayout>,
    pending: Option<tempfile::NamedTempFile>,
}

impl EpsWriter {
    pub fn new() -> Self {
        EpsWriter {
            path: None,
            meta: None,
            pending: None,
        }
    }
}

impl Default for EpsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatWriter for EpsWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("eps") | Some("epsi") | Some("ps"))
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if self.path.is_some() {
            return Err(BioFormatsError::Format(
                "EPS: close the current output before changing metadata".into(),
            ));
        }
        if meta.size_x == 0 || meta.size_y == 0 {
            return Err(BioFormatsError::Format(
                "EPS: image dimensions must be positive".into(),
            ));
        }
        let logical_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        let required_planes = meta
            .size_z
            .max(1)
            .checked_mul(logical_c)
            .and_then(|v| v.checked_mul(meta.size_t.max(1)))
            .ok_or_else(|| BioFormatsError::Format("EPS writer plane count overflow".into()))?;
        if required_planes > 1 || meta.image_count > 1 {
            return Err(BioFormatsError::UnsupportedFormat(
                "EPS writer supports only one plane".into(),
            ));
        }
        if meta.pixel_type != PixelType::Uint8 {
            return Err(BioFormatsError::UnsupportedFormat(
                "EPS writer supports only 8-bit pixel data".into(),
            ));
        }
        if meta.size_c != 1 && !(meta.is_rgb && meta.size_c == 3) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "EPS writer supports grayscale (1) or RGB (3), got spp={}",
                meta.size_c
            )));
        }
        // Once the destination is bound, the writer requires a complete
        // plane. Reject impossible input slices while metadata can change.
        crate::common::writer::expected_plane_len(meta)?;
        self.meta = Some(EpsLayout {
            size_x: meta.size_x,
            size_y: meta.size_y,
            size_c: meta.size_c,
            is_interleaved: meta.is_interleaved,
        });
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta.as_ref().ok_or_else(|| {
            BioFormatsError::Format("set_metadata must be called before set_id".into())
        })?;
        if self.path.is_some() {
            return Err(BioFormatsError::Format("EPS: output already open".into()));
        }
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let file = self
            .pending
            .take()
            .ok_or_else(|| BioFormatsError::Format("no planes written".into()))?;
        if let Err(e) = file.persist(path) {
            self.pending = Some(e.file);
            return Err(e.error.into());
        }
        self.path = None;
        self.meta = None;
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if self.pending.is_some() {
            return Err(BioFormatsError::Format(
                "EPS writer supports only one plane".into(),
            ));
        }
        let expected = (meta.size_x as usize)
            .checked_mul(meta.size_y as usize)
            .and_then(|px| px.checked_mul(meta.size_c as usize))
            .ok_or_else(|| BioFormatsError::Format("EPS image plane is too large".into()))?;
        if data.len() != expected {
            return Err(BioFormatsError::Format(format!(
                "EPS writer: plane 0 has {} bytes, expected {}",
                data.len(),
                expected
            )));
        }

        // Encode into a sibling temporary file. No extra full-size plane
        // is needed and the destination only changes on successful close.
        let width = meta.size_x;
        let height = meta.size_y;
        let spp = meta.size_c as usize;
        let row_bytes = width as usize * spp;
        let bits = 8u32;
        let file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
        let mut f = std::io::BufWriter::new(&file);
        writeln!(f, "%!PS-Adobe-3.0 EPSF-3.0").map_err(BioFormatsError::Io)?;
        writeln!(f, "%%BoundingBox: 0 0 {} {}", width, height).map_err(BioFormatsError::Io)?;
        writeln!(f, "%%EndComments")?;
        // The image matrix maps the raster into a unit square.
        writeln!(f, "{width} {height} scale")?;

        // A PostScript string holds at most 65535 bytes. For wider rows
        // ask for whole pixels and shorten the final read on each row,
        // keeping readhexstring out of the following PostScript trailer.
        // Reuse a single PostScript string across all scans and chunks.
        writeln!(f, "/picstr {} string def", row_bytes.min(65535))?;
        if row_bytes > 65535 {
            writeln!(f, "/pixelsLeft 0 def")?;
        }
        // EPSReader (Java) locates the raster from one line that starts
        // with the width, height and depth and ends with the operator, and
        // reads hex data from the following line. Keep the operands,
        // procedure and operator on that line.
        write!(
            f,
            "{width} {height} {bits} [{width} 0 0 -{height} 0 {height}] "
        )?;
        if row_bytes <= 65535 {
            write!(f, "{{currentfile picstr readhexstring pop}} ")?;
        } else {
            let block = 65535 / spp;
            write!(
                f,
                "{{ pixelsLeft 0 eq {{ /pixelsLeft {width} def }} if \
                 /n pixelsLeft {block} gt {{ {block} }} {{ pixelsLeft }} ifelse def \
                 currentfile picstr 0 n {spp} mul getinterval readhexstring pop \
                 /pixelsLeft pixelsLeft n sub def }} "
            )?;
        }
        writeln!(
            f,
            "{}",
            if spp == 1 {
                "image"
            } else {
                "false 3 colorimage"
            }
        )?;

        // PostScript readhexstring counts decoded bytes. Wrap the ASCII
        // representation separately so the interpreter never needs long lines.
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut line = [0u8; 128];
        let pixels = data.len() / spp;
        for (i, chunk) in data.chunks(64).enumerate() {
            for (j, pair) in line
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .take(chunk.len())
                .enumerate()
            {
                let byte = if spp == 3 && !meta.is_interleaved {
                    let k = i * 64 + j;
                    data[(k % 3) * pixels + k / 3]
                } else {
                    chunk[j]
                };
                pair[0] = HEX[(byte >> 4) as usize];
                pair[1] = HEX[(byte & 15) as usize];
            }
            f.write_all(&line[..2 * chunk.len()])?;
            f.write_all(b"\n")?;
        }
        writeln!(f, "showpage")?;
        writeln!(f, "%%EOF")?;
        f.flush()?;

        drop(f);
        self.pending = Some(file);
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_eps_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bioformats_rs_eps_{}_{}.eps",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn inline_colorimage_dimensions_override_page_bounds_and_errors_clear_state() {
        let path = temp_eps_path("color_crop");
        std::fs::write(&path,b"%!PS\n%%BoundingBox: 0 0 72 72\n2 1 8 [2 0 0 -1 0 1] {} false 3 colorimage\n010203040506\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [4, 5, 6]);
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].name.as_deref(),
            path.file_name().unwrap().to_str()
        );
        std::fs::write(
            &path,
            b"%!PS\n4294967295 4294967295 8 false 3 colorimage\n00",
        )
        .unwrap();
        assert!(reader.set_id(&path).is_err());
        assert_eq!(reader.series_count(), 0);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn colorimage_accepts_split_operands_and_delimiter_adjacent_tokens() {
        let path = temp_eps_path("split_operands");
        fs::write(&path,b"%!PS\n%%BoundingBox: 0 0 300 300\n2 1 8[2 0 0 -1 0 1]\n{currentfile 2 string\nreadstring pop}dup dup true\n3\ncolorimage\n\x01\x02\x03\x04\x05\x06").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 3, 5, 2, 4, 6]);
        fs::remove_file(path).ok();
    }

    #[test]
    fn named_matrix_image_uses_raster_dimensions() {
        let path = temp_eps_path("named_matrix");
        fs::write(&path, b"%!PS\n%%BoundingBox: 0 0 72 72\n/M [2 0 0 -1 0 1] def\n2 1 8 M {currentfile 2 string readhexstring pop} image\n017f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn named_matrix_preserves_raster_size_for_bound_and_loaded_sources() {
        let path = temp_eps_path("named_matrix_sources");
        for source in [
            "{currentfile 2 string readhexstring pop} bind",
            "/S load",
            "/S\nload",
        ] {
            let eps = format!("%!PS\n%%BoundingBox: 0 0 72 72\n/M [2 0 0 -1 0 1] def\n/S {{currentfile 2 string readhexstring pop}} def\n2 1 scale\n2 1 8 M {source} image\n007f\nshowpage\n");
            fs::write(&path, eps).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
            assert_eq!(reader.open_bytes(0).unwrap(), [0, 127]);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn adjacent_literal_names_delimit_matrix_and_row_source() {
        let path = temp_eps_path("adjacent_names");
        fs::write(&path, b"%!PS\n%%BoundingBox: 0 0 72 72\n/M[2 0 0 -1 0 1]def/S{currentfile 2 string readhexstring pop}bind def/U{currentfile 2 string readstring pop}def\n2 1 8 M/S load image\n007f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn named_matrix_survives_three_loaded_row_sources() {
        let path = temp_eps_path("three_sources");
        fs::write(&path, b"%!PS\n%%BoundingBox: 0 0 72 72\n/M [2 0 0 -1 0 1] def\n/S {currentfile 2 string readhexstring pop} bind def\n2 1 8 M /S load /S load /S load true 3 colorimage\n010203040506\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 3, 5, 2, 4, 6]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn imagedata_operator_selects_its_own_encoding() {
        let path = temp_eps_path("imagedata_encoding");
        fs::write(&path, b"%!PS\n%ImageData: 2 1 8 1 0 1 1 \"I\"\n/I {2 1 8 matrix {currentfile 2 string readhexstring pop} image} bind def\n/U {currentfile 2 string readstring pop} def\nI\n007f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn wrapped_row_source_uses_its_own_encoding() {
        let path = temp_eps_path("wrapped_row_source");
        for (operation, source) in [
            ("2 1 8 M {S} image", "{S}"),
            ("I", "{S}"),
            ("I", "/S load"),
            ("I", "/S\n% source\nload"),
            ("I", "{ /S load exec }"),
        ] {
            let eps = format!("%!PS\n%ImageData: 2 1 8 1 0 1 1 \"{op}\"\n/M [2 0 0 -1 0 1] def\n/S {{currentfile 2 string readhexstring pop}} bind def\n/I {{2 1 8 M {source} image}} def\n/U {{currentfile 2 string readstring pop}} def\n2 1 scale\n{operation}\n007f\nshowpage\n", op = if operation == "I" { "I" } else { "image" });
            fs::write(&path, eps).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [0, 127]);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn named_colorimage_reads_layout_operands_from_caller() {
        let path = temp_eps_path("named_colorimage_operands");
        for (definition, operation) in [
            ("/I {colorimage} bind def", "true 3 I"),
            ("/I {3 colorimage} bind def", "true I"),
            ("/C {3 colorimage} bind def /I {true C} def", "I"),
            ("/C {colorimage} bind def /I {true 3 C} def", "I"),
            ("/I /colorimage load def", "true 3 I"),
            ("/C {colorimage} bind def /I /C load def", "true 3 I"),
        ] {
            let eps = format!("%!PS\n%ImageData: 2 1 8 3 0 1 1 \"I\"\n{definition}\n2 1 8 matrix {{currentfile 2 string readhexstring pop}} dup dup {operation}\n010203040506\n");
            fs::write(&path, eps).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [1, 3, 5, 2, 4, 6]);
            assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [2, 4, 6]);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn named_colorimage_keeps_separate_row_sources() {
        let path = temp_eps_path("named_colorimage");
        for (body, expected) in [
            ("{S} dup dup true 3 colorimage", [1, 3, 5, 2, 4, 6]),
            (
                "/S load /S load /S load true 3 colorimage",
                [1, 3, 5, 2, 4, 6],
            ),
            (
                "{currentfile 6 string readhexstring pop} false 3 colorimage",
                [1, 2, 3, 4, 5, 6],
            ),
        ] {
            let eps = format!("%!PS\n%ImageData: 2 1 8 3 0 1 1 \"I\"\n/M[2 0 0 -1 0 1]def/S{{currentfile 2 string readhexstring pop}}bind def\n/I {{2 1 8 M {body}}} bind def\n2 1 scale\nI\n010203040506\nshowpage\n");
            fs::write(&path, eps).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), expected);
            assert_eq!(
                reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
                &expected[3..]
            );
            assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn loaded_source_uses_its_own_encoding_across_prologue_definitions() {
        let path = temp_eps_path("loaded_source_encoding");
        for (selected, unused, payload) in [
            ("readhexstring", "readstring", &b"007f"[..]),
            ("readstring", "readhexstring", &b"\x00\x7f"[..]),
        ] {
            let mut eps = format!("%!PS\n/M [2 0 0 -1 0 1] def\n/S\n{{currentfile 2 string {selected} pop}} bind def\n/U {{currentfile 2 string {unused} pop}} bind def\n2 1 scale\n2 1 8 M /S\nload image\n").into_bytes();
            eps.extend_from_slice(payload);
            eps.extend_from_slice(b"\nshowpage\n");
            fs::write(&path, eps).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [0, 127]);
            assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [127]);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn named_matrix_and_source_can_span_lines() {
        let path = temp_eps_path("named_matrix_split");
        fs::write(&path, b"%!PS\n%%BoundingBox: 0 0 72 72\n/M [2 0 0 -1 0 1] def\n2 1 scale\n2 1 8 M\n{currentfile 2 string readhexstring pop}\nimage\n00ff\nshowpage\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 1));
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 255]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn identity_matrix_image_uses_raster_dimensions() {
        let path = temp_eps_path("identity_matrix");
        fs::write(&path, b"%!PS\n%%BoundingBox: 0 0 72 72\n2 1 8 matrix {currentfile 2 string readhexstring pop} image\n017f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn prologue_loop_operands_are_not_raster_dimensions() {
        let path = temp_eps_path("prologue_loop");
        fs::write(&path, b"%!PS\n0 1 4 { pop } for\n2 1 8 [2 0 0 -1 0 1] {currentfile 2 string readhexstring pop} image\n017f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn inline_image_skips_prologue_operators_and_quoted_delimiters() {
        let path = temp_eps_path("prologue");
        fs::write(&path,b"%!PS\n%%BoundingBox: 0 0 100 100\n/unused {\n 4 4 8 [4 0 0 -4 0 4] {} false 3 colorimage\n} bind def\n(literal { % ) pop\n2 1 8 [2 0 0 -1 0 1] {currentfile 2 string readhexstring pop} image\n2a7f\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [42, 127]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn imagedata_dimensions_take_precedence_over_later_page_bounds() {
        let path = temp_eps_path("custom_page");
        fs::write(
            &path,
            b"%!PS\n%ImageData: 2 1 8 1 0 1 1 \"I\"\n%%BoundingBox: 10 20 82 92\nI\n0102\n",
        )
        .unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_eps_signature_keeps_registry_diagnostic() {
        let path = temp_eps_path("signature");
        fs::write(&path, b"unknown").unwrap();
        let err = EpsReader::new().set_id(&path).unwrap_err();
        assert!(err
            .to_string()
            .contains("EPS: not a PostScript file and no embedded TIFF preview found"));
        fs::remove_file(path).ok();
    }

    #[test]
    fn multiline_colorimage_uses_raster_dimensions_and_row_sources() {
        let path = temp_eps_path("rows");
        fs::write(&path,b"%!PS\n%%BoundingBox: 0 0 72 72\n2 2 8 [2 0 0 -2 0 2]\n{currentfile 2 string readhexstring pop} dup dup\ntrue 3 colorimage % planar rows\n0102030405060708090a0b0c\n").unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [2, 4, 6, 8, 10, 12]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn dos_postscript_without_tiff_reads_packed_binary_rows() {
        let path = temp_eps_path("packed");
        let ps =
            b"%!PS\n3 2 2 [3 0 0 -2 0 2]\n{currentfile 1 string readstring pop} image\n\x1b\xe4";
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[4..8].copy_from_slice(&30u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&(ps.len() as u32).to_le_bytes());
        bytes.extend(ps);
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 85, 170, 255, 170, 85]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn damaged_dos_preview_falls_back_to_inline_postscript() {
        let path = temp_eps_path("damaged_preview");
        let ps = b"%!PS\n2 1 8 image\n2244\n";
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[4..8].copy_from_slice(&34u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&(ps.len() as u32).to_le_bytes());
        bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&4u32.to_le_bytes());
        bytes.extend(b"II*\0");
        bytes.extend(ps);
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0x22, 0x44]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cmyk_tiff_preview_preserves_all_inks_when_scaled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inks.eps");
        for (photo, extra, pixel, expected) in [
            (5u32, None, [1u8, 2, 3, 0], [1u8, 2, 3, 0]), // CMYK
            (2, Some(0u32), [1, 2, 3, 0], [1, 2, 3, 0]),  // unspecified
            (2, Some(1), [1, 2, 3, 7], [1, 2, 3, 7]),     // premultiplied
            (2, Some(2), [1, 2, 3, 0], [0, 0, 0, 0]),     // transparent
            (1, Some(2), [1, 2, 3, 0], [1, 2, 3, 0]),     // gray, alpha, two extras
        ] {
            let mut bytes = vec![0; 30];
            bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
            bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
            let entries = 10 + u32::from(extra.is_some());
            let bits = 8 + 2 + entries * 12 + 4;
            let extras = bits + 8;
            let pixels = extras + if photo == 1 { 6 } else { 0 };
            bytes[24..28].copy_from_slice(&(pixels + 1024).to_le_bytes());
            bytes.extend(b"II*\0\x08\0\0\0");
            bytes.extend((entries as u16).to_le_bytes());
            for (tag, typ, count, value) in [
                (256u16, 4u16, 1u32, 256u32),
                (257, 4, 1, 1),
                (258, 3, 4, bits),
                (259, 3, 1, 1),
                (262, 3, 1, photo),
                (273, 4, 1, pixels),
                (277, 3, 1, 4),
                (278, 4, 1, 1),
                (279, 4, 1, 1024),
                (284, 3, 1, 1),
            ]
            .into_iter()
            .chain(extra.map(|v| {
                if photo == 1 {
                    (338, 3, 3, extras)
                } else {
                    (338, 3, 1, v)
                }
            })) {
                bytes.extend(tag.to_le_bytes());
                bytes.extend(typ.to_le_bytes());
                bytes.extend(count.to_le_bytes());
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend([0; 4]);
            bytes.extend([8, 0].repeat(4));
            if photo == 1 {
                bytes.extend([2, 0, 0, 0, 0, 0]);
            }
            bytes.extend(pixel.repeat(256));
            fs::write(&path, bytes).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            let sample = reader.open_bytes_region(0, 0, 0, 1, 1).unwrap();
            assert_eq!(sample, pixel);
            assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected.repeat(128));
        }
    }

    #[test]
    fn white_is_zero_preview_does_not_invert_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gray.eps");
        for samples in [1u32, 2] {
            let mut bytes = vec![0; 30];
            bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
            bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
            let entries = 8 + samples;
            let pixels = 8 + 2 + entries * 12 + 4;
            bytes[24..28].copy_from_slice(&(pixels + 2 * samples).to_le_bytes());
            bytes.extend(b"II*\0\x08\0\0\0");
            bytes.extend((entries as u16).to_le_bytes());
            for (tag, typ, count, value) in [
                (256u16, 4u16, 1u32, 2u32),
                (257, 4, 1, 1),
                (258, 3, samples, if samples == 2 { 0x00080008 } else { 8 }),
                (259, 3, 1, 1),
                (262, 3, 1, 0),
                (273, 4, 1, pixels),
                (277, 3, 1, samples),
                (278, 4, 1, 1),
                (279, 4, 1, 2 * samples),
            ]
            .into_iter()
            .chain((samples == 2).then_some((338, 3, 1, 2)))
            {
                bytes.extend(tag.to_le_bytes());
                bytes.extend(typ.to_le_bytes());
                bytes.extend(count.to_le_bytes());
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend([0; 4]);
            let expected = if samples == 2 {
                bytes.extend([5, 0, 17, 255]);
                vec![5, 0, 17, 255]
            } else {
                bytes.extend([5, 17]);
                vec![250, 238]
            };
            fs::write(&path, bytes).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), expected);
            assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
            assert_eq!(
                reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
                expected[samples as usize..]
            );
        }
    }

    #[test]
    fn packed_gray_tiff_preview_keeps_native_sample_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed.eps");
        const PIXELS: u32 = 8 + 2 + 9 * 12 + 4;
        for (bits, width) in [
            (1u32, 256u32),
            (3, 256),
            (9, 256),
            (12, 256),
            (15, 256),
            (1, 8 * 1024 * 1024 + 8),
        ] {
            let len = width * bits / 8;
            let mut bytes = vec![0; 30];
            bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
            bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
            bytes[24..28].copy_from_slice(&(PIXELS + len).to_le_bytes());
            bytes.extend(b"II*\0\x08\0\0\0\x09\0");
            for (tag, typ, value) in [
                (256u16, 4u16, width),
                (257, 4, 1),
                (258, 3, bits),
                (259, 3, 1),
                (262, 3, 1),
                (273, 4, PIXELS),
                (277, 3, 1),
                (278, 4, 1),
                (279, 4, len),
            ] {
                bytes.extend(tag.to_le_bytes());
                bytes.extend(typ.to_le_bytes());
                bytes.extend(1u32.to_le_bytes());
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend([0; 4]);
            bytes.extend(vec![255; len as usize]);
            fs::write(&path, bytes).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            let max = ((1u16 << bits) - 1).to_le_bytes();
            let sample = &max[..bits.div_ceil(8) as usize];
            assert_eq!(
                reader.open_bytes_region(0, 2, 0, 3, 1).unwrap(),
                sample.repeat(3)
            );
            assert_eq!(reader.open_thumb_bytes(0).unwrap(), sample.repeat(128));
            // The crop and thumbnail each visit the strip once, even
            // when the expanded row exceeds the sparse sampling threshold.
            assert_eq!(reader.preview.as_ref().unwrap().region_reads, 2);
        }
    }

    #[test]
    fn planar_ink_preview_reads_each_strip_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planar.eps");
        const BITS: u32 = 8 + 2 + 10 * 12 + 4;
        const OFFSETS: u32 = BITS + 8;
        const COUNTS: u32 = OFFSETS + 16;
        const PIXELS: u32 = COUNTS + 16;
        const PLANE: u32 = 256 * 256;
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&(PIXELS + 4 * PLANE).to_le_bytes());
        bytes.extend(b"II*\0\x08\0\0\0\x0a\0");
        for (tag, typ, count, value) in [
            (256u16, 4u16, 1u32, 256u32),
            (257, 4, 1, 256),
            (258, 3, 4, BITS),
            (259, 3, 1, 1),
            (262, 3, 1, 5),
            (273, 4, 4, OFFSETS),
            (277, 3, 1, 4),
            (278, 4, 1, 256),
            (279, 4, 4, COUNTS),
            (284, 3, 1, 2),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(typ.to_le_bytes());
            bytes.extend(count.to_le_bytes());
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([0; 4]);
        bytes.extend([8, 0].repeat(4));
        for c in 0..4 {
            bytes.extend((PIXELS + c * PLANE).to_le_bytes());
        }
        bytes.extend(PLANE.to_le_bytes().repeat(4));
        for value in [7, 45, 99, 0] {
            bytes.extend(std::iter::repeat_n(value, PLANE as usize));
        }
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_thumb_bytes(0).unwrap(),
            [7, 45, 99, 0].repeat(128 * 128)
        );
        assert_eq!(reader.preview.as_ref().unwrap().region_reads, 1);
    }

    #[test]
    fn compressed_tiff_thumbnail_batches_sampled_rows_by_strip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strips.eps");
        const PIXELS: u32 = 8 + 2 + 9 * 12 + 4;
        for bits in [1u32, 8] {
            let (width, height) = (2048u32, 1024u32);
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            let row = vec![255; (width * bits / 8) as usize];
            let zero = vec![0; row.len()];
            for y in 0..height {
                encoder
                    .write_all(if y < height / 2 { &zero } else { &row })
                    .unwrap();
            }
            let data = encoder.finish().unwrap();
            let len = data.len() as u32;
            let mut bytes = vec![0; 30];
            bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
            bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
            bytes[24..28].copy_from_slice(&(PIXELS + len).to_le_bytes());
            bytes.extend(b"II*\0\x08\0\0\0\x09\0");
            for (tag, typ, value) in [
                (256u16, 4u16, width),
                (257, 4, height),
                (258, 3, bits),
                (259, 3, 8),
                (262, 3, 1),
                (273, 4, PIXELS),
                (277, 3, 1),
                (278, 4, height),
                (279, 4, len),
            ] {
                bytes.extend(tag.to_le_bytes());
                bytes.extend(typ.to_le_bytes());
                bytes.extend(1u32.to_le_bytes());
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend([0; 4]);
            bytes.extend(data);
            fs::write(&path, bytes).unwrap();
            let mut reader = EpsReader::new();
            reader.set_id(&path).unwrap();
            let thumb = reader.open_thumb_bytes(0).unwrap();
            assert_eq!(thumb.len(), 128 * 64);
            assert_eq!(&thumb[..128 * 32], &[0; 128 * 32]);
            let white = if bits == 1 { 1 } else { 255 };
            assert_eq!(&thumb[128 * 32..], &[white; 128 * 32]);
            assert_eq!(reader.preview.as_ref().unwrap().region_reads, 1);
        }
    }

    #[test]
    fn palette_preview_retains_explicit_alpha_in_crops() {
        let path = temp_eps_path("palette_alpha");
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        const LUT: u32 = 8 + 2 + 11 * 12 + 4;
        const PIXELS: u32 = LUT + 768 * 2;
        bytes[24..28].copy_from_slice(&(PIXELS + 4).to_le_bytes());
        bytes.extend(b"II*\0\x08\0\0\0\x0b\0");
        for (tag, typ, count, value) in [
            (256u16, 4u16, 1u32, 2u32),
            (257, 4, 1, 1),
            (258, 3, 2, 0x00080008),
            (259, 3, 1, 1),
            (262, 3, 1, 3),
            (273, 4, 1, PIXELS),
            (277, 3, 1, 2),
            (278, 4, 1, 1),
            (279, 4, 1, 4),
            (320, 3, 768, LUT),
            (338, 3, 1, 2),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(typ.to_le_bytes());
            bytes.extend(count.to_le_bytes());
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([0; 4]);
        for channel in [1, 2, 3] {
            let mut lut = [0; 512];
            lut[3] = channel;
            bytes.extend(lut);
        }
        bytes.extend([0, 123, 1, 45]);
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_c, 4);
        assert!(!reader.metadata().is_indexed);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 0, 0, 123, 1, 2, 3, 45]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            [1, 2, 3, 45]
        );
        reader.close().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn grouped_tiff_preview_exposes_only_the_first_rgb_plane() {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("groups.tif");
        let path = dir.path().join("groups.eps");
        let xml = r#"<OME><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="6" SizeT="1">
            <Channel ID="Channel:0:0" SamplesPerPixel="3"/><Channel ID="Channel:0:1" SamplesPerPixel="3"/>
            <TiffData IFD="1" FirstC="0" PlaneCount="1"/>
            <TiffData IFD="0" FirstC="1" PlaneCount="1"/>
          </Pixels></Image></OME>"#;
        let mut writer = crate::tiff::TiffWriter::new().with_ome_xml(xml.into());
        writer
            .set_metadata(&ImageMetadata {
                size_x: 2,
                size_y: 1,
                size_c: 3,
                size_z: 2,
                image_count: 2,
                pixel_type: PixelType::Uint8,
                bits_per_pixel: 8,
                is_rgb: true,
                is_interleaved: true,
                ..Default::default()
            })
            .unwrap();
        writer.set_id(&tif).unwrap();
        writer.save_bytes(0, &[1, 2, 3, 4, 5, 6]).unwrap();
        writer.save_bytes(1, &[7; 6]).unwrap();
        writer.close().unwrap();
        // An ordinary OME reader sees the second physical IFD first.
        let mut acquisition = crate::tiff::TiffReader::new();
        acquisition.set_id(&tif).unwrap();
        assert_eq!(acquisition.open_bytes(0).unwrap(), [7; 6]);
        let tiff = fs::read(tif).unwrap();
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&(tiff.len() as u32).to_le_bytes());
        bytes.extend(tiff);
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_c, 3);
        assert_eq!(reader.preview.as_ref().unwrap().reader.ifd_count(), 1);
        assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [4, 5, 6]);
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn tiff_rgb_preview_is_interleaved_before_cropping() {
        let path = temp_eps_path("preview_rgb");
        let tif = path.with_extension("tif");
        let mut writer = crate::tiff::TiffWriter::new();
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_c: 3,
            image_count: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            is_rgb: true,
            is_interleaved: true,
            ..Default::default()
        };
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&tif).unwrap();
        writer.save_bytes(0, &[1, 2, 3, 4, 5, 6]).unwrap();
        writer.close().unwrap();
        let tiff = fs::read(&tif).unwrap();
        fs::remove_file(tif).unwrap();
        let mut bytes = vec![0; 30];
        bytes[..4].copy_from_slice(&[0xc5, 0xd0, 0xd3, 0xc6]);
        bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&(tiff.len() as u32).to_le_bytes());
        bytes.extend(tiff);
        fs::write(&path, bytes).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().is_interleaved);
        assert!(
            matches!(reader.metadata().series_metadata.get("image_name"),
            Some(MetadataValue::String(name)) if Some(name.as_str()) == path.file_name().unwrap().to_str())
        );
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].name.as_deref(),
            path.file_name().unwrap().to_str()
        );
        assert!(reader.pixels.is_empty());
        let tmp = reader.preview.as_ref().unwrap()._path.to_path_buf();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6]);
        assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [4, 5, 6]);
        reader.close().unwrap();
        assert!(!tmp.exists());
        assert!(reader.ome_metadata().is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn preview_crop_counts_bytes_per_sample() {
        let mut reader = EpsReader::new();
        reader.meta = Some(ImageMetadata {
            size_x: 2,
            size_y: 2,
            size_c: 1,
            pixel_type: PixelType::Uint16,
            ..Default::default()
        });
        reader.pixels = (1..=8).collect();
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [3, 4, 7, 8]
        );
    }

    #[test]
    fn narrow_separate_eps_rows_batch_contiguous_input_only() {
        struct CountReads {
            data: std::io::Cursor<Vec<u8>>,
            reads: usize,
            bytes: usize,
        }
        impl Read for CountReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.data.read(buf)?;
                self.reads += 1;
                self.bytes += n;
                Ok(n)
            }
        }
        impl Seek for CountReads {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.data.seek(pos)
            }
        }
        let layout = PackedLayout {
            depth: 8,
            sources: 3,
            source_bytes: 2,
        };
        let mut input = CountReads {
            data: std::io::Cursor::new([1, 2, 3, 4, 5, 6].repeat(2048)),
            reads: 0,
            bytes: 0,
        };
        assert_eq!(
            layout.region(&mut input, 0, 3, (0, 0, 2, 2048)).unwrap(),
            [1, 3, 5, 2, 4, 6].repeat(2048)
        );
        assert_eq!(input.reads, 1);
        input.bytes = 0;
        assert_eq!(
            layout.region(&mut input, 0, 3, (1, 1, 1, 2)).unwrap(),
            [2, 4, 6, 2, 4, 6]
        );
        assert_eq!(input.bytes, 6);
    }

    #[test]
    fn separate_packed_binary_crop_is_lazy_and_respects_source_padding() {
        let path = temp_eps_path("packed_crop");
        let mut data=b"%!PS\n5 2 2 [5 0 0 -2 0 2]\n{currentfile 2 string readstring pop} dup dup true 3 colorimage\n".to_vec();
        data.extend([0u8; 6]);
        data.extend([0x01, 0x80, 0x02, 0xc0, 0x03, 0x40]);
        fs::write(&path, data).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.raw.is_some() && reader.pixels.is_empty());
        assert_eq!(
            reader.open_bytes_region(0, 3, 1, 2, 1).unwrap(),
            [85, 170, 255, 170, 255, 85]
        );
        reader.close().unwrap();
        fs::remove_file(path).ok();
    }

    #[test]
    fn single_letter_image_operator_and_packed_hex_crop() {
        let path = temp_eps_path("single_letter");
        fs::write(
            &path,
            b"%!PS\n%ImageData: 5 2 2 1 0 1 1 \"I\"\nI\n00001bc0\n",
        )
        .unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.pixels.len(), 4);
        assert_eq!(
            reader.open_bytes_region(0, 2, 1, 3, 1).unwrap(),
            [170, 255, 255]
        );
        fs::remove_file(path).ok();
    }

    #[test]
    fn binary_eps_split_dimensions_use_file_based_crops() {
        let path = temp_eps_path("binary_splits");
        let mut data=b"%!PS\r%%BoundingBox: 0 0 72 72\r3\r\n2\n8\n[3 0 0 -2 0 2]\n{currentfile 9 string readstring pop}\nfalse 3 colorimage\r\n".to_vec();
        let pixels: Vec<u8> = (9..27).collect();
        data.extend_from_slice(&pixels);
        fs::write(&path, data).unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.raw.is_some() && reader.pixels.is_empty());
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [12, 13, 14, 21, 22, 23]
        );
        assert_eq!(reader.open_bytes(0).unwrap(), pixels);
        reader.close().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn eps_writer_rejects_impossible_plane_before_binding_destination() {
        let path = temp_eps_path("oversized_writer");
        let mut writer = EpsWriter::new();
        let mut meta = ImageMetadata {
            size_x: u32::MAX,
            size_y: u32::MAX,
            size_c: 3,
            is_rgb: true,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        assert!(writer.set_metadata(&meta).is_err());
        assert!(writer.set_id(&path).is_err());
        meta.size_x = 1;
        meta.size_y = 1;
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1, 2, 3]).unwrap();
        writer.close().unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn eps_writer_bounds_wide_reads_and_preserves_pending_output() {
        let path = temp_eps_path("wide");
        let mut writer = EpsWriter::new();
        let meta = ImageMetadata {
            size_x: 21846,
            size_y: 1,
            size_c: 3,
            is_rgb: true,
            is_interleaved: true,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let pixels: Vec<_> = (0..65538).map(|v| v as u8).collect();
        writer.set_metadata(&meta).unwrap();
        assert!(writer.save_bytes(0, &pixels).is_err());
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &pixels).unwrap();
        assert!(writer.set_id(&temp_eps_path("wrong_destination")).is_err());
        assert!(writer.set_metadata(&meta).is_err());
        writer.close().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("pixelsLeft 21845 gt"));
        assert!(!text.contains("65538 string"));
        assert!(text.contains("picstr 0 n 3 mul getinterval"));
        assert!(text
            .lines()
            .any(|l| l.starts_with("21846 1 8 [") && l.ends_with("false 3 colorimage")));
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), pixels);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn planar_eps_crosses_hex_lines_and_publishes_only_at_close() {
        let path = temp_eps_path("planar");
        fs::write(&path, b"old").unwrap();
        let meta = ImageMetadata {
            size_x: 12,
            size_y: 2,
            size_c: 3,
            is_rgb: true,
            is_interleaved: false,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let mut writer = EpsWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &(0..72).collect::<Vec<_>>()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        writer.close().unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 9, 1, 3, 1).unwrap(),
            [21, 45, 69, 22, 46, 70, 23, 47, 71]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_publication_can_retry_and_spilled_crops_seek_independently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.eps");
        fs::create_dir(&path).unwrap();
        let width = 8192;
        let height = EPS_MEMORY_LIMIT / width + 1;
        let mut pixels = vec![0; width * height];
        pixels[width - 1] = 9;
        pixels[width * height - 1] = 77;
        let mut writer = EpsWriter::new();
        writer
            .set_metadata(&ImageMetadata {
                size_x: width as u32,
                size_y: height as u32,
                size_c: 1,
                pixel_type: PixelType::Uint8,
                ..Default::default()
            })
            .unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &pixels).unwrap();
        drop(pixels);
        assert!(writer.close().is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        writer.close().unwrap();
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.raw.is_some());
        assert!(reader.pixels.is_empty());
        assert_eq!(
            reader
                .open_bytes_region(0, 8191, height as u32 - 1, 1, 1)
                .unwrap(),
            [77]
        );
        assert_eq!(reader.open_bytes_region(0, 8191, 0, 1, 2).unwrap(), [9, 0]);
        reader.close().unwrap();
    }

    #[test]
    fn hex_decoder_flushes_blocks_across_whitespace_and_odd_input_splits() {
        let data = b"a
5"
        .repeat(65539);
        let mut reader = BufReader::with_capacity(257, data.as_slice());
        let mut file = tempfile::tempfile().unwrap();
        parse_hex_payload(&mut reader, 65539, &mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 65539);
        file.seek(SeekFrom::Start(65534)).unwrap();
        let mut last = [0; 5];
        file.read_exact(&mut last).unwrap();
        assert_eq!(last, [0xa5; 5]);
    }

    #[test]
    fn writer_uses_decoded_row_length_and_wraps_hex() {
        let path = temp_eps_path("wrapped");
        let mut writer = EpsWriter::new();
        let meta = ImageMetadata {
            size_x: 33,
            size_y: 2,
            size_c: 1,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let data: Vec<u8> = (0..66).collect();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &data).unwrap();
        writer.close().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        // EPSReader.java needs the operands and operator on one line,
        // followed directly by the hex rows.
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.iter().position(|l| l.ends_with("image")).unwrap();
        assert!(lines[start].starts_with("33 2 8 [33 0 0 -2 0 2] {currentfile"));
        assert!(lines[start + 1].starts_with("000102"));
        assert!(text.contains("/picstr 33 string def"));
        assert!(text.contains("currentfile picstr readhexstring"));
        assert!(text.contains("33 2 scale"));
        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), data);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn eps_reader_opens_java_inline_hex_raster_subset() {
        let path = temp_eps_path("inline_hex");
        std::fs::write(
            &path,
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 10 20 12 22\n2 2 8 image\n00010203\n%%EOF\n",
        )
        .unwrap();

        let mut reader = EpsReader::new();
        reader.set_id(&path).unwrap();

        let meta = reader.metadata();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_c, 1);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert!(matches!(
            meta.series_metadata.get("X-coordinate of origin"),
            Some(MetadataValue::Int(10))
        ));
        assert!(matches!(
            meta.series_metadata.get("Y-coordinate of origin"),
            Some(MetadataValue::Int(20))
        ));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0, 1, 2, 3]);
        assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(), vec![1, 3]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn eps_reader_rejects_vector_only_postscript_like_java() {
        let path = temp_eps_path("vector_only");
        std::fs::write(
            &path,
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 10 10\n%%EOF\n",
        )
        .unwrap();

        let err = EpsReader::new().set_id(&path).unwrap_err();
        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message)
                if message.contains("vector data without inline image pixels")
        ));

        let _ = std::fs::remove_file(path);
    }
}
