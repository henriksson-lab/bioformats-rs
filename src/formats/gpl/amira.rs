//! Amira Mesh (.am / .amiramesh) and Spider EM (.spi / .xmp) format readers.

use crate::common::io::InputFile;
use std::collections::HashMap;
#[cfg(test)]
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::{crop_full_plane, validate_region};

// ─── Amira Mesh ───────────────────────────────────────────────────────────────

/// Per-stream compression of an AmiraMesh lattice (port of AmiraReader's
/// `compression` token from the `@N(...)` stream descriptor).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AmiraCompression {
    /// No compression — raw binary stream.
    None,
    /// `HxZip,<size>`: a single zlib/deflate stream for the whole stack.
    HxZip,
    /// `HxByteRLE,<size>`: byte run-length encoding for the whole stack.
    HxByteRLE,
}

/// HxByteRLE decoder position at a plane boundary (Java `HxRLE.offsets`
/// plus the remainder of a run that continues into the next plane).
#[derive(Clone, Copy)]
struct HxRleState {
    offset: u64,
    literal: usize,
    fill: Option<(u8, usize)>,
}

/// Parsed Amira Mesh header.
struct AmiraHeader {
    nx: u32,
    ny: u32,
    nz: u32,
    channels: u32,
    pixel_type: PixelType,
    data_offset: u64,
    little_endian: bool,
    /// True when the data stream is stored as ASCII numbers, not raw binary.
    ascii: bool,
    /// Per-stream compression of the `@N` data stream.
    compression: AmiraCompression,
    /// Bounding box (x0 x1 y0 y1 z0 z1), used to derive physical pixel sizes.
    bounding_box: Option<[f64; 6]>,
    unit: Option<String>,
}

/// Parse the Amira Mesh ASCII header (port of AmiraParameters.java).
///
/// Endianness comes from the per-stream encoding token on the first line:
///   `BINARY`               -> big-endian
///   `BINARY-LITTLE-ENDIAN` -> little-endian
///   `ASCII`                -> ASCII-encoded numbers
fn parse_amira_header(path: &Path) -> Result<AmiraHeader> {
    let f = InputFile::open(path)?;
    let mut reader = BufReader::new(f);

    let mut nx = 0u32;
    let mut ny = 0u32;
    let mut nz = 0u32;
    let mut pixel_type = PixelType::Uint8;
    let mut little_endian = false;
    let mut ascii = false;
    let mut data_section: Option<u32> = None;
    let mut stream_sections: Vec<u32> = Vec::new();
    let mut compression = AmiraCompression::None;
    let mut bounding_box: Option<[f64; 6]> = None;
    let mut unit = None;

    let mut raw_line = Vec::new();
    loop {
        raw_line.clear();
        let n = reader
            .read_until(b'\n', &mut raw_line)
            .map_err(BioFormatsError::Io)?;
        if n == 0 {
            break;
        }
        // AmiraParameters.readByte: `c = (char) in.read()` -- one byte per char
        // (Latin-1), so header strings with non-UTF-8 bytes do not fail.
        let line: String = raw_line.iter().map(|&b| b as char).collect();
        let t = line.trim();

        // First line: encoding token determines endianness / ASCII mode.
        if t.starts_with("# AmiraMesh") || t.starts_with("# Avizo") {
            let up = t.to_ascii_uppercase();
            if up.contains("BINARY-LITTLE-ENDIAN") {
                little_endian = true;
            } else if up.contains("BINARY") {
                // Plain BINARY is big-endian.
                little_endian = false;
            } else if up.contains("ASCII") {
                ascii = true;
                little_endian = true; // immaterial for ASCII
            }
        }

        // "define Lattice NX NY NZ"
        if t.starts_with("define Lattice") {
            let parts: Vec<&str> = t.split_ascii_whitespace().collect();
            if parts.len() >= 5 {
                nx = parts[2].parse().map_err(|_| {
                    BioFormatsError::Format(format!(
                        "Amira Mesh: invalid lattice width {:?}",
                        parts[2]
                    ))
                })?;
                ny = parts[3].parse().map_err(|_| {
                    BioFormatsError::Format(format!(
                        "Amira Mesh: invalid lattice height {:?}",
                        parts[3]
                    ))
                })?;
                nz = parts[4].parse().map_err(|_| {
                    BioFormatsError::Format(format!(
                        "Amira Mesh: invalid lattice depth {:?}",
                        parts[4]
                    ))
                })?;
            } else if parts.len() >= 4 {
                nx = parts[2].parse().map_err(|_| {
                    BioFormatsError::Format(format!(
                        "Amira Mesh: invalid lattice width {:?}",
                        parts[2]
                    ))
                })?;
                ny = parts[3].parse().map_err(|_| {
                    BioFormatsError::Format(format!(
                        "Amira Mesh: invalid lattice height {:?}",
                        parts[3]
                    ))
                })?;
                nz = 1;
            }
        }

        // "BoundingBox x0 x1 y0 y1 z0 z1" gives the voxel-centre extents.
        if let Some((_, tail)) = t.split_once("BoundingBox") {
            let mut numbers = tail
                .split_ascii_whitespace()
                .take(6)
                .map(|v| v.trim_end_matches([',', '}']).parse::<f64>());
            let mut bounds = [0.; 6];
            if bounds.iter_mut().all(|slot| {
                if let Some(Ok(v)) = numbers.next() {
                    *slot = v;
                    true
                } else {
                    false
                }
            }) {
                bounding_box = Some(bounds);
            }
        }
        if let Some((_, tail)) = t.split_once("Coordinates") {
            let symbol = tail
                .trim_start()
                .trim_start_matches('"')
                .split(['"', ',', '}', ' '])
                .next()
                .unwrap_or("");
            if matches!(symbol, "nm" | "pm" | "mm" | "cm" | "m" | "um" | "µm" | "Å") {
                unit = Some(if symbol == "um" { "µm" } else { symbol }.into());
            }
        }

        // Lattice data type: "Lattice { byte Data } @1" etc.
        if t.starts_with("Lattice") && t.contains('{') && t.contains('@') {
            let lo = t
                .split_once('{')
                .unwrap()
                .1
                .trim_start()
                .to_ascii_lowercase();
            let previous = pixel_type;
            // Order matters: check "ushort" before "short", "double" before
            // "float" is fine, and "int" must not match "point"-like tokens.
            pixel_type = if lo.starts_with("double") {
                PixelType::Float64
            } else if lo.starts_with("float") {
                PixelType::Float32
            } else if lo.starts_with("ushort") || lo.starts_with("unsigned short") {
                PixelType::Uint16
            } else if lo.starts_with("short") {
                PixelType::Int16
            } else if lo.starts_with("int") {
                PixelType::Int32
            } else if lo.starts_with("byte") {
                PixelType::Uint8
            } else {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "Amira Mesh: unsupported lattice data type in {t:?}"
                )));
            };
            if data_section.is_some() && pixel_type != previous {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Amira Mesh: mixed lattice types".into(),
                ));
            }
            // Extract @N section number and optional compression token. The
            // stream descriptor looks like "... @1" or "... @1(HxByteRLE,12345)"
            // (the parenthesised string is the AmiraReader `compression` token).
            if let Some(at_pos) = t.rfind('@') {
                let rest = t[at_pos + 1..].trim();
                // Split off any "(...)" compression descriptor.
                let (num_part, comp_part) = match rest.find('(') {
                    Some(p) => (rest[..p].trim(), Some(&rest[p + 1..])),
                    None => (rest, None),
                };
                if let Ok(n) = num_part.parse::<u32>() {
                    stream_sections.push(n);
                    if data_section.is_none() {
                        data_section = Some(n);
                    }
                }
                if let Some(comp) = comp_part {
                    // Strip the trailing ')' if present.
                    let comp = comp.trim_end_matches(')').trim();
                    if comp.starts_with("HxZip,") {
                        compression = AmiraCompression::HxZip;
                    } else if comp.starts_with("HxByteRLE,") {
                        compression = AmiraCompression::HxByteRLE;
                    } else if !comp.is_empty() {
                        return Err(BioFormatsError::UnsupportedFormat(format!(
                            "Amira Mesh: unsupported stream compression {comp:?}"
                        )));
                    }
                }
            }
        }

        // Find @N marker in body — data starts on the next line
        if t == format!("@{}", data_section.unwrap_or(1)) {
            let data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
            validate_positive_dims("Amira Mesh", nx, ny, nz)?;
            stream_sections.sort_unstable();
            stream_sections.dedup();
            let mut channels = 0u32;
            for section in stream_sections {
                if section != channels + 1 {
                    break;
                }
                channels += 1;
            }
            let channels = channels.max(1);
            return Ok(AmiraHeader {
                nx,
                ny,
                nz,
                channels,
                pixel_type,
                data_offset,
                little_endian,
                ascii,
                compression,
                bounding_box,
                unit,
            });
        }
    }

    Err(BioFormatsError::Format(
        "Amira Mesh: could not find data section".into(),
    ))
}

fn validate_positive_dims(format: &str, width: u32, height: u32, depth: u32) -> Result<()> {
    if width == 0 || height == 0 || depth == 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "{format}: invalid non-positive dimensions {width}x{height}x{depth}"
        )));
    }
    Ok(())
}

fn checked_plane_bytes(format: &str, meta: &ImageMetadata) -> Result<u64> {
    (meta.size_x as u64)
        .checked_mul(meta.size_y as u64)
        .and_then(|pixels| pixels.checked_mul(meta.pixel_type.bytes_per_sample() as u64))
        .ok_or_else(|| BioFormatsError::Format(format!("{format}: plane size overflows")))
}

pub struct AmiraReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
    ascii: bool,
    compression: AmiraCompression,
    /// Bounding box (x0 x1 y0 y1 z0 z1) for deriving physical pixel sizes.
    bounding_box: Option<[f64; 6]>,
    unit: Option<String>,
    /// Java `HxZip.decompressor` / `currentNo`: the open inflater and the next
    /// plane it will produce (re-initialised when seeking backwards).
    hx_zip: Option<(u32, flate2::read::ZlibDecoder<BufReader<InputFile>>)>,
    /// Java `HxRLE.offsets`: decoder state at the start of each decoded plane
    /// (file offset of the next code plus any run spanning the boundary).
    hx_rle_offsets: Vec<HxRleState>,
    stream_offsets: Vec<u64>,
    ascii_offsets: Vec<u64>,
}

impl AmiraReader {
    pub fn new() -> Self {
        AmiraReader {
            path: None,
            meta: None,
            data_offset: 0,
            ascii: false,
            compression: AmiraCompression::None,
            bounding_box: None,
            unit: None,
            stream_offsets: Vec::new(),
            ascii_offsets: Vec::new(),
            hx_zip: None,
            hx_rle_offsets: Vec::new(),
        }
    }

    /// Port of `AmiraReader.HxZip.read`: the stack is one zlib stream, read
    /// sequentially; going backwards re-initialises the decompressor.
    fn read_hx_zip_plane(&mut self, no: u32, buf: &mut [u8]) -> Result<()> {
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if self
            .hx_zip
            .as_ref()
            .is_none_or(|(current_no, _)| no < *current_no)
        {
            let mut f = InputFile::open(path)?;
            f.seek(SeekFrom::Start(self.data_offset))
                .map_err(BioFormatsError::Io)?;
            self.hx_zip = Some((0, flate2::read::ZlibDecoder::new(BufReader::new(f))));
        }
        let (current_no, decompressor) = self.hx_zip.as_mut().expect("HxZip initialised");
        while *current_no <= no {
            if let Err(e) = decompressor.read_exact(buf) {
                self.hx_zip = None;
                return Err(BioFormatsError::InvalidData(format!(
                    "Amira HxZip: stream ends before plane {no}: {e}"
                )));
            }
            *current_no += 1;
        }
        Ok(())
    }

    /// Port of `AmiraReader.HxRLE.read`. A control byte `insn` with the high
    /// bit set is followed by `insn & 0x7f` literal bytes; otherwise the next
    /// byte is repeated `insn` times. Runs may span plane boundaries; the
    /// state at each plane start is remembered so planes can be revisited
    /// without decoding the stack from the beginning.
    fn read_hx_rle_plane(&mut self, no: u32, buf: &mut [u8]) -> Result<()> {
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if self.hx_rle_offsets.is_empty() {
            self.hx_rle_offsets.push(HxRleState {
                offset: self.data_offset,
                literal: 0,
                fill: None,
            });
        }
        let first = (no as usize).min(self.hx_rle_offsets.len() - 1);
        let mut state = self.hx_rle_offsets[first];
        let mut input = BufReader::new(InputFile::open(path)?);
        input
            .seek(SeekFrom::Start(state.offset))
            .map_err(BioFormatsError::Io)?;
        for plane in first..=no as usize {
            let mut off = 0;
            while off < buf.len() {
                if state.literal > 0 {
                    let n = state.literal.min(buf.len() - off);
                    input.read_exact(&mut buf[off..off + n]).map_err(|_| {
                        BioFormatsError::InvalidData("Amira HxByteRLE: End of file!".into())
                    })?;
                    state.literal -= n;
                    state.offset += n as u64;
                    off += n;
                } else if let Some((byte, count)) = state.fill {
                    let n = count.min(buf.len() - off);
                    buf[off..off + n].fill(byte);
                    state.fill = (count > n).then_some((byte, count - n));
                    off += n;
                } else {
                    let mut code = [0u8; 2];
                    input.read_exact(&mut code[..1]).map_err(|_| {
                        BioFormatsError::InvalidData(format!(
                            "Amira HxByteRLE: stream ends before plane {plane}"
                        ))
                    })?;
                    state.offset += 1;
                    let insn = code[0] as i8;
                    if insn < 0 {
                        state.literal = (code[0] & 0x7f) as usize;
                    } else {
                        input.read_exact(&mut code[1..]).map_err(|_| {
                            BioFormatsError::InvalidData(
                                "Amira HxByteRLE: fill run missing byte".into(),
                            )
                        })?;
                        state.offset += 1;
                        state.fill = (insn > 0).then_some((code[1], insn as usize));
                    }
                }
            }
            if self.hx_rle_offsets.len() == plane + 1 {
                self.hx_rle_offsets.push(state);
            }
        }
        Ok(())
    }

    /// Read one plane's worth of ASCII-encoded numbers and pack into bytes
    /// according to the pixel type. Numbers are whitespace-separated.
    fn read_ascii_plane(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let pixel_type = meta.pixel_type;
        let bps = pixel_type.bytes_per_sample();
        let count = usize::try_from(checked_plane_bytes("Amira Mesh", meta)?)
            .map_err(|_| BioFormatsError::Format("Amira plane too large".into()))?
            / bps;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        let f = InputFile::open(path)?;
        let mut reader = BufReader::new(f);
        let first = (plane_index as usize).min(self.ascii_offsets.len() - 1);
        reader.seek(SeekFrom::Start(self.ascii_offsets[first]))?;
        let mut out = vec![0; count * bps];
        let mut token = Vec::new();
        for plane in first..=plane_index as usize {
            let mut input = reader.by_ref().bytes();
            for i in 0..count {
                loop {
                    token.clear();
                    for byte in &mut input {
                        let byte = byte?;
                        if byte.is_ascii_whitespace() {
                            if !token.is_empty() {
                                break;
                            }
                        } else {
                            token.push(byte);
                        }
                    }
                    if token.is_empty() {
                        return Err(BioFormatsError::InvalidData(format!(
                            "Amira ASCII plane {plane} has {i} samples, expected {count}"
                        )));
                    }
                    if !token.starts_with(b"@") {
                        break;
                    }
                }
                if plane != plane_index as usize {
                    continue;
                }
                let tok = std::str::from_utf8(&token).map_err(|_| {
                    BioFormatsError::InvalidData("Amira ASCII invalid sample".into())
                })?;
                let dst = &mut out[i * bps..(i + 1) * bps];
                match pixel_type {
                    PixelType::Float32 => {
                        let v: f32 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                            "Amira ASCII plane {plane_index} contains non-Float32 sample {tok:?}"
                        ))
                        })?;
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                    PixelType::Float64 => {
                        let v: f64 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                            "Amira ASCII plane {plane_index} contains non-Float64 sample {tok:?}"
                        ))
                        })?;
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                    PixelType::Int32 => {
                        let v: i32 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                                "Amira ASCII plane {plane_index} contains non-Int32 sample {tok:?}"
                            ))
                        })?;
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                    PixelType::Uint16 => {
                        let v: u16 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                            "Amira ASCII plane {plane_index} contains non-Uint16 sample {tok:?}"
                        ))
                        })?;
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                    PixelType::Int16 => {
                        let v: i16 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                                "Amira ASCII plane {plane_index} contains non-Int16 sample {tok:?}"
                            ))
                        })?;
                        dst.copy_from_slice(&v.to_le_bytes());
                    }
                    _ => {
                        let v: i64 = tok.parse().map_err(|_| {
                            BioFormatsError::InvalidData(format!(
                            "Amira ASCII plane {plane_index} contains non-integer sample {tok:?}"
                        ))
                        })?;
                        dst[0] = v as u8;
                    }
                }
            }
            if self.ascii_offsets.len() == plane + 1 {
                self.ascii_offsets.push(reader.stream_position()?);
            }
        }
        Ok(out)
    }
}
impl Default for AmiraReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for AmiraReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(
            ext.as_deref(),
            Some("am") | Some("amiramesh") | Some("grey") | Some("hx") | Some("labels")
        )
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        let s = std::str::from_utf8(&header[..header.len().min(32)]).unwrap_or("");
        s.starts_with("# AmiraMesh") || s.starts_with("# Avizo")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 0;
        self.ascii = false;
        self.compression = AmiraCompression::None;
        self.bounding_box = None;
        self.unit = None;
        self.stream_offsets.clear();
        self.ascii_offsets.clear();
        self.hx_zip = None;
        self.hx_rle_offsets.clear();
        let hdr = parse_amira_header(path)?;
        let image_count = hdr
            .nz
            .checked_mul(hdr.channels)
            .ok_or_else(|| BioFormatsError::Format("Amira Mesh: image count overflows".into()))?;
        // ASCII-decoded planes are emitted as little-endian byte buffers.
        let little_endian = if hdr.ascii { true } else { hdr.little_endian };
        let meta = ImageMetadata {
            size_x: hdr.nx,
            size_y: hdr.ny,
            size_z: hdr.nz,
            size_c: hdr.channels,
            size_t: 1,
            pixel_type: hdr.pixel_type,
            bits_per_pixel: (hdr.pixel_type.bytes_per_sample() * 8) as u16,
            image_count,
            dimension_order: DimensionOrder::XYZCT,
            // Java AmiraReader counts multiple @N streams as SizeC but does
            // not mark the image as RGB.
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: little_endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: HashMap::new(),
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };
        // For raw binary streams we can validate the on-disk payload length.
        // Compressed (HxZip/HxByteRLE) streams are shorter than the decoded
        // payload, so length validation happens after decompression instead.
        if !hdr.ascii && hdr.compression == AmiraCompression::None {
            let channel_bytes = checked_plane_bytes("Amira Mesh", &meta)?
                .checked_mul(u64::from(meta.size_z))
                .ok_or_else(|| {
                    BioFormatsError::Format("Amira Mesh: channel size overflow".into())
                })?;
            let mut file = InputFile::open(path)?;
            let mut offset = hdr.data_offset;
            let file_len = file.len()?;
            let minimum = channel_bytes
                .checked_mul(u64::from(hdr.channels))
                .and_then(|n| offset.checked_add(n))
                .ok_or_else(|| {
                    BioFormatsError::Format("Amira Mesh: payload size overflows".into())
                })?;
            if file_len < minimum {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "Amira Mesh: pixel payload is shorter than declared ({file_len} < {minimum})"
                )));
            }
            let mut spare = file_len - minimum;
            self.stream_offsets.push(offset);
            for section in 2..=hdr.channels {
                offset = offset.checked_add(channel_bytes).ok_or_else(|| {
                    BioFormatsError::Format("Amira Mesh: payload offset overflow".into())
                })?;
                if spare == 0 {
                    self.stream_offsets.push(offset);
                    continue;
                }
                file.seek(SeekFrom::Start(offset))?;
                // Some producers concatenate the raw streams. Others separate
                // them with an @N line immediately after the known payload.
                let mut probe = [0u8; 16];
                let n = file.read(&mut probe)?;
                let marker = format!("@{section}");
                let tail = &probe[..n];
                let tail = tail
                    .strip_prefix(b"\r\n")
                    .or_else(|| tail.strip_prefix(b"\n"))
                    .unwrap_or(tail);
                if let Some(after) = tail.strip_prefix(marker.as_bytes()) {
                    if let Some(rest) = after
                        .strip_prefix(b"\r\n")
                        .or_else(|| after.strip_prefix(b"\n"))
                    {
                        let length = (n - rest.len()) as u64;
                        spare = spare.checked_sub(length).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "Amira Mesh: truncated stream after marker".into(),
                            )
                        })?;
                        offset += length;
                    }
                }
                self.stream_offsets.push(offset);
            }
        }
        self.ascii_offsets.push(hdr.data_offset);
        self.unit = hdr.unit;
        self.meta = Some(meta);
        self.data_offset = hdr.data_offset;
        self.ascii = hdr.ascii;
        self.compression = hdr.compression;
        self.bounding_box = hdr.bounding_box;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.hx_zip = None;
        self.hx_rle_offsets.clear();
        self.ascii_offsets.clear();
        self.stream_offsets.clear();
        Ok(())
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() || s != 0 {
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
        if self.ascii {
            return self.read_ascii_plane(plane_index);
        }
        let plane_bytes = checked_plane_bytes("Amira Mesh", meta)? as usize;

        if self.compression != AmiraCompression::None {
            // Java planeReader.read(no, planeBuf)
            let mut buf = vec![0u8; plane_bytes];
            match self.compression {
                AmiraCompression::HxZip => self.read_hx_zip_plane(plane_index, &mut buf)?,
                _ => self.read_hx_rle_plane(plane_index, &mut buf)?,
            }
            return Ok(buf);
        }

        let offset = self.stream_offsets[(plane_index / meta.size_z) as usize]
            + u64::from(plane_index % meta.size_z) * plane_bytes as u64;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let mut f = InputFile::open(path)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(BioFormatsError::Io)?;
        let mut buf = vec![0u8; plane_bytes];
        f.read_exact(&mut buf).map_err(BioFormatsError::Io)?;
        Ok(buf)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        {
            let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
            validate_region("Amira", meta.size_x, meta.size_y, x, y, w, h)?;
            if plane_index >= meta.image_count {
                return Err(BioFormatsError::PlaneOutOfRange(plane_index));
            }
            if !self.ascii && self.compression == AmiraCompression::None {
                let bpp = meta.pixel_type.bytes_per_sample();
                let stride = u64::from(meta.size_x) * bpp as u64;
                let start = self.stream_offsets[(plane_index / meta.size_z) as usize]
                    + u64::from(plane_index % meta.size_z)
                        * checked_plane_bytes("Amira Mesh", meta)?
                    + u64::from(y) * stride
                    + u64::from(x) * bpp as u64;
                let row = w as usize * bpp;
                let mut out = vec![0; row * h as usize];
                let mut file =
                    InputFile::open(self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?)?;
                crate::common::io::read_raw_rows(&mut file, start, stride, row, &mut out)?;
                return Ok(out);
            }
        }
        let full = self.open_bytes(plane_index)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crop_full_plane("Amira", &full, meta, 1, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        let img = ome.images.get_mut(0)?;

        // AmiraReader does not call setImageName, so Java falls back to the
        // current file's basename (with extension).
        if let Some(path) = self.path.as_ref() {
            img.name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        }

        // Physical pixel size from the bounding box (voxel-centre extents):
        //   pixelSize = (high - low) / (count - 1)   (Java AmiraReader).
        if let Some(bb) = self.bounding_box {
            // FormatTools.getPhysicalSize*(value, unit): null unless finite and > 0
            // (a single slice divides by zero -> infinity -> null).
            let span = |hi: f64, lo: f64, n: u32| {
                let size = (hi - lo) / (n as f64 - 1.0);
                (size.is_finite() && size > 0.0).then_some(size)
            };
            img.physical_size_x = span(bb[1], bb[0], meta.size_x);
            img.physical_size_y = span(bb[3], bb[2], meta.size_y);
            img.physical_size_z = span(bb[5], bb[4], meta.size_z);
            img.physical_size_x_unit = self.unit.clone();
            img.physical_size_y_unit = self.unit.clone();
            img.physical_size_z_unit = self.unit.clone();
        }

        Some(ome)
    }
}

// ─── Spider EM ────────────────────────────────────────────────────────────────
//
// Spider files store all data as float32. The header is also float32 values.
// Key word offsets (word N = byte offset (N-1)*4):
//   Word 1 (off  0): NSLICE — number of slices (z-planes)
//   Word 2 (off  4): NROW   — rows (height)
//   Word 5 (off 16): IFORM  — file type: 1=2D, 3=3D, 11=2D sequence
//   Word 12 (off 44): NSAM   — columns (width)
//   Word 13 (off 48): LABREC — records in header
//   Word 22 (off 84): LABBYT — total header bytes (metadata only in Java)

fn r_f32_w(b: &[u8], off: usize, little_endian: bool) -> f32 {
    let bytes = [b[off], b[off + 1], b[off + 2], b[off + 3]];
    if little_endian {
        f32::from_le_bytes(bytes)
    } else {
        f32::from_be_bytes(bytes)
    }
}

// Mirrors the addGlobalMeta(...) block of Java SpiderReader.initFile: reads the
// named header words (4-byte little-endian floats) plus the trailing date/time/
// title strings and stores them under Java's exact key names. Header layout in
// words (word N = byte offset (N-1)*4); some words Java skips are omitted here.
fn read_spider_metadata(hdr: &[u8], little_endian: bool) -> HashMap<String, MetadataValue> {
    let int_w = |off: usize| MetadataValue::Int(r_f32_w(hdr, off, little_endian) as i32 as i64);
    let float_w = |off: usize| MetadataValue::Float(r_f32_w(hdr, off, little_endian) as f64);
    let str_at = |off: usize, len: usize| {
        MetadataValue::String(
            String::from_utf8_lossy(&hdr[off..off + len])
                .trim_end_matches('\0')
                .trim()
                .to_string(),
        )
    };

    let mut m = HashMap::new();
    m.insert("NSLICE".into(), int_w(0));
    m.insert("NROW".into(), int_w(4));
    m.insert("IREC".into(), int_w(8));
    m.insert("IFORM".into(), int_w(16));
    m.insert("IMAMI".into(), int_w(20));
    m.insert("FMAX".into(), float_w(24));
    m.insert("FMIN".into(), float_w(28));
    m.insert("AV".into(), float_w(32));
    m.insert("SIG".into(), float_w(36));
    m.insert("NSAM".into(), int_w(44));
    m.insert("LABREC".into(), int_w(48));
    m.insert("IANGLE".into(), int_w(52));
    m.insert("PHI".into(), float_w(56));
    m.insert("THETA".into(), float_w(60));
    m.insert("GAMMA".into(), float_w(64));
    m.insert("XOFF".into(), float_w(68));
    m.insert("YOFF".into(), float_w(72));
    m.insert("ZOFF".into(), float_w(76));
    m.insert("SCALE".into(), float_w(80));
    m.insert("LABBYT".into(), int_w(84));
    m.insert("LENBYT".into(), int_w(88));
    m.insert("ISTACK/MAXINDX".into(), int_w(92));
    m.insert("MAXIM".into(), float_w(100));
    m.insert("IMGNUM".into(), float_w(104));
    m.insert("LASTINDX".into(), float_w(108));
    m.insert("KANGLE".into(), float_w(120));
    m.insert("PHI1".into(), float_w(124));
    m.insert("THETA1".into(), float_w(128));
    m.insert("PSI1".into(), float_w(132));
    m.insert("PHI2".into(), float_w(136));
    m.insert("THETA2".into(), float_w(140));
    m.insert("PSI2".into(), float_w(144));
    m.insert("PIXSIZ".into(), float_w(148));
    m.insert("EV".into(), float_w(152));
    m.insert("PHI3".into(), float_w(408));
    m.insert("THETA3".into(), float_w(404));
    m.insert("PSI3".into(), float_w(400));
    m.insert("LANGLE".into(), float_w(412));
    m.insert("CDAT".into(), str_at(844, 12));
    m.insert("CTIM".into(), str_at(856, 8));
    m.insert("CTIT".into(), str_at(864, 160));
    m
}

struct SpiderLayout {
    width: u32,
    height: u32,
    planes: u32,
    little_endian: bool,
    header_size: u64,
    index_size: u64,
    planes_per_header: Option<u32>,
    required_len: u64,
}

// SPIDER image_doc.html specifies a header per volume in a stack. IREC
// is optional and cannot distinguish a simple volume from a stack.
fn parse_spider_header(hdr: &[u8], file_len: u64) -> Result<SpiderLayout> {
    let order = |little| {
        [4, 44, 48].into_iter().all(|off| {
            let v = r_f32_w(hdr, off, little);
            v >= 1.0 && v.fract() == 0.0 && v < u32::MAX as f32
        })
    };
    let little_endian = order(true) || !order(false);
    let word = |offset| r_f32_w(hdr, offset, little_endian);
    let slices = spider_positive_u32(word(0).max(1.0), "NSLICE")?;
    let height = spider_positive_u32(word(4), "NROW")?;
    let width = spider_positive_u32(word(44), "NSAM")?;
    let labrec = spider_positive_u32(word(48), "LABREC")?;
    let istack = word(92);
    let volumes = spider_positive_u32(word(100).max(1.0), "MAXIM")?;
    let overflow = || BioFormatsError::Format("Spider: payload size overflows".into());
    let planes = slices.checked_mul(volumes).ok_or_else(overflow)?;
    let row_bytes = u64::from(width) * 4;
    let header_size = row_bytes.checked_mul(labrec.into()).ok_or_else(overflow)?;
    // Indexed stacks add ceil(MAXINDX / NX) records after the global
    // header. Expose the stored volumes in physical order.
    let index_size = if istack < 0. {
        let entries = spider_positive_u32(-istack, "MAXINDX")?;
        u64::from(entries.div_ceil(width)) * row_bytes
    } else {
        0
    };
    let plain_len = row_bytes
        .checked_mul(height.into())
        .and_then(|n| n.checked_mul(planes.into()))
        .and_then(|n| n.checked_add(header_size))
        .and_then(|n| n.checked_add(index_size))
        .ok_or_else(overflow)?;
    let with_headers = |n: u32| {
        header_size
            .checked_mul(n.into())
            .and_then(|bytes| plain_len.checked_add(bytes))
            .ok_or_else(overflow)
    };
    let (planes_per_header, required_len) = if istack != 0.0 {
        (Some(slices), with_headers(volumes)?)
    } else if file_len == plain_len {
        (None, plain_len)
    } else if volumes > 1 && file_len == with_headers(volumes)? {
        (Some(slices), file_len)
    } else {
        // Preserve the Java layout for legacy files with implicit
        // per-slice headers, only when those headers actually fit.
        let irec = word(8);
        let implicit = irec != height as f32 && irec - 1.0 != width as f32 * height as f32;
        if implicit && file_len >= with_headers(planes)? {
            (Some(1), with_headers(planes)?)
        } else {
            (None, plain_len)
        }
    };
    Ok(SpiderLayout {
        width,
        height,
        planes,
        little_endian,
        header_size,
        index_size,
        planes_per_header,
        required_len,
    })
}

fn spider_positive_u32(value: f32, label: &str) -> Result<u32> {
    if !value.is_finite() || value <= 0.0 || value.fract() != 0.0 || value >= u32::MAX as f32 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "Spider: invalid {label} dimension {value}"
        )));
    }
    Ok(value as u32)
}

fn spider_type_matches_stream_len(header: &[u8], stream_len: u64) -> bool {
    header.len() >= 104
        && parse_spider_header(header, stream_len)
            .is_ok_and(|layout| layout.header_size >= 104 && layout.required_len == stream_len)
}

pub(crate) fn is_spider_file(path: &Path) -> bool {
    let mut f = match InputFile::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut header = [0u8; 104];
    if f.read_exact(&mut header).is_err() {
        return false;
    }
    // Reject unrelated headers before scanning for decompressed length.
    parse_spider_header(&header, 0).is_ok()
        && f.len()
            .is_ok_and(|len| spider_type_matches_stream_len(&header, len))
}

pub struct SpiderReader {
    file: Option<InputFile>,
    index_size: u64,
    meta: Option<ImageMetadata>,
    data_offset: u64,
    planes_per_header: Option<u32>,
}

impl SpiderReader {
    pub fn new() -> Self {
        SpiderReader {
            file: None,
            index_size: 0,
            meta: None,
            data_offset: 0,
            planes_per_header: None,
        }
    }
}
impl Default for SpiderReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for SpiderReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("spi") | Some("xmp"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // The byte-only trait has no real stream length, so direct callers use
        // the supplied buffer length as Java's RandomAccessInputStream length.
        // The registry uses `is_spider_file` when it has a path and can check
        // the full file length.
        spider_type_matches_stream_len(header, header.len() as u64)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.file = None;
        self.meta = None;
        self.data_offset = 0;
        self.planes_per_header = None;
        let mut file = InputFile::open(path)?;
        let file_len = file.len()?;
        let mut hdr = [0; 1024];
        file.read_exact(&mut hdr[..104])?;
        let SpiderLayout {
            width,
            height,
            planes: image_count,
            little_endian,
            header_size: data_offset,
            index_size,
            planes_per_header,
            required_len,
        } = parse_spider_header(&hdr, file_len)?;
        if data_offset < 104 || file_len < required_len {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Spider: header or pixel payload is shorter than declared ({file_len} < {required_len})"
            )));
        }
        let end = data_offset.min(hdr.len() as u64) as usize;
        file.read_exact(&mut hdr[104..end])?;
        let meta = ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: image_count,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Float32,
            bits_per_pixel: 32,
            image_count,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: little_endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: {
                let mut m = read_spider_metadata(&hdr, little_endian);
                m.insert("format".into(), MetadataValue::String("Spider EM".into()));
                m
            },
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };
        self.meta = Some(meta);
        self.data_offset = data_offset;
        self.planes_per_header = planes_per_header;
        self.file = Some(file);
        self.index_size = index_size;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.file = None;
        self.meta = None;
        self.planes_per_header = None;
        Ok(())
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() || s != 0 {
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
        validate_region("Spider", meta.size_x, meta.size_y, x, y, w, h)?;
        let headers = 1 + self
            .planes_per_header
            .map_or(0, |step| u64::from(plane_index / step) + 1);
        let row_stride = u64::from(meta.size_x) * 4;
        let first = self.index_size
            + self.data_offset * headers
            + (u64::from(plane_index) * u64::from(meta.size_y) + u64::from(y)) * row_stride
            + u64::from(x) * 4;
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let row_bytes = w as usize * 4;
        let mut pixels = vec![0; row_bytes * h as usize];
        crate::common::io::read_raw_rows(file, first, row_stride, row_bytes, &mut pixels)?;
        Ok(pixels)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        let image = ome.images.get_mut(0)?;
        let text = |key: &str| match meta.series_metadata.get(key) {
            Some(MetadataValue::String(v)) => Some(v.clone()),
            _ => None,
        };
        // store.setImageName(title, 0)
        image.name = text("CTIT");
        // DateTools.formatDate(creationDate + " " + creationTime, DATE_FORMAT)
        if let (Some(date), Some(time)) = (text("CDAT"), text("CTIM")) {
            image.acquisition_date = crate::common::date_tools::format_date(
                &format!("{date} {time}"),
                "dd-MMM-yyyy HH:mm:ss",
                None,
            );
        }
        // FormatTools.getPhysicalSizeX/Y(pixelSize, UNITS.ANGSTROM)
        if let Some(MetadataValue::Float(size)) = meta.series_metadata.get("PIXSIZ") {
            if let Some((size, unit)) =
                crate::common::ome_metadata::get_physical_size(*size, Some("Å"))
            {
                image.physical_size_x = Some(size);
                image.physical_size_y = Some(size);
                image.physical_size_x_unit = unit.clone();
                image.physical_size_y_unit = unit;
            }
        }
        Some(ome)
    }
}

#[cfg(test)]
mod amira_tests {
    use super::*;

    fn temp_amira_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bioformats_amira_{}_{}_{}.am",
            name,
            std::process::id(),
            line!()
        ))
    }

    #[test]
    fn amira_stream_markers_units_and_random_ascii_planes() {
        let path = temp_amira_path("markers");
        for (format, payload) in [
            (
                "BINARY-LITTLE-ENDIAN",
                &b"\x01\x02\x03\x04\r\n@2\r\n\x05\x06\x07\x08"[..],
            ),
            ("ASCII", &b"1 2 3 4\n@2\n5 6 7 8"[..]),
        ] {
            let mut bytes=format!("# AmiraMesh {format} 2.1\ndefine Lattice 2 1 2\nParameters {{\nBoundingBox 0 3 0 0 0 7,\nUnits {{ Coordinates \"nm\" }}\n}}\nLattice {{ byte Data }} @1\nLattice {{ byte Labels }} @2\n@1\n").into_bytes();
            bytes.extend_from_slice(payload);
            std::fs::write(&path, bytes).unwrap();
            let mut reader = AmiraReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes_region(3, 1, 0, 1, 1).unwrap(), [8]);
            assert_eq!(reader.open_bytes(2).unwrap(), [5, 6]);
            assert_eq!(reader.open_bytes(0).unwrap(), [1, 2]);
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].physical_size_x, Some(3.));
            assert_eq!(ome.images[0].physical_size_z, Some(7.));
            assert_eq!(ome.images[0].physical_size_x_unit.as_deref(), Some("nm"));
        }
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn amira_header_with_latin1_bytes_opens_like_java() {
        // Real SerialEM/MRC-derived headers carry raw non-UTF-8 bytes in string
        // parameters (e.g. `extType "    \xacN"`); Java reads one char per byte.
        let path = temp_amira_path("latin1_header");
        let mut bytes = b"# AmiraMesh BINARY-LITTLE-ENDIAN 3.0\ndefine Lattice 2 1 1\nParameters {\n    extType \"  \xacN\",\n}\nLattice { byte Data } @1\n@1\n".to_vec();
        bytes.extend_from_slice(&[7, 9]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AmiraReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), [7, 9]);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn amira_hx_compressed_planes_stream_without_decoding_whole_stack() {
        use std::io::Write;
        let path = temp_amira_path("hx_compressed");
        let planes: [[u8; 4]; 3] = [[1, 1, 1, 9], [9, 9, 9, 9], [9, 2, 3, 4]];
        let raw: Vec<u8> = planes.concat();
        // HxByteRLE: fill runs span the plane-0/1 and plane-1/2 boundaries.
        let rle: Vec<u8> = vec![3, 1, 6, 9, 0x83, 2, 3, 4];
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&raw).unwrap();
        let zipped = zlib.finish().unwrap();
        for (comp, payload) in [
            (format!("HxByteRLE,{}", rle.len()), rle.clone()),
            (format!("HxZip,{}", zipped.len()), zipped.clone()),
        ] {
            let mut bytes = format!(
                "# AmiraMesh BINARY-LITTLE-ENDIAN 2.1\ndefine Lattice 2 2 3\nLattice {{ byte Data }} @1({comp})\n@1\n"
            )
            .into_bytes();
            bytes.extend_from_slice(&payload);
            std::fs::write(&path, bytes).unwrap();
            let mut reader = AmiraReader::new();
            reader.set_id(&path).unwrap();
            // Out of order, including backwards seeks.
            for no in [2u32, 0, 1, 2, 1, 0] {
                assert_eq!(
                    reader.open_bytes(no).unwrap(),
                    planes[no as usize],
                    "{comp} plane {no}"
                );
            }
            assert_eq!(reader.open_bytes_region(2, 1, 1, 1, 1).unwrap(), [4]);
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn amira_raw_streams_are_reported_as_non_rgb_channels_like_java() {
        let path = temp_amira_path("two_stream_channels");
        let mut bytes = b"# AmiraMesh BINARY-LITTLE-ENDIAN 2.1
define Lattice 2 1 1
Lattice { byte Data } @1
Lattice2 { byte Data } @2
@1
"
        .to_vec();
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = AmiraReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        let c0 = reader.open_bytes(0).unwrap();
        let c1 = reader.open_bytes(1).unwrap();
        std::fs::remove_file(path).ok();

        assert_eq!(meta.size_c, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.image_count, 2);
        assert_eq!(meta.dimension_order, DimensionOrder::XYZCT);
        assert!(!meta.is_rgb);
        assert!(!meta.is_interleaved);
        assert_eq!(c0, vec![1, 2]);
        assert_eq!(c1, vec![3, 4]);
    }
}

#[cfg(test)]
mod spider_tests {
    use super::*;
    use std::io::Write;

    fn put_f32(buf: &mut [u8], word: usize, v: f32) {
        let off = word * 4;
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put_f32_be(buf: &mut [u8], word: usize, v: f32) {
        let off = word * 4;
        buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    #[test]
    fn spider_title_date_and_angstrom_pixel_size_reach_ome_like_java() {
        let mut hdr = vec![0u8; 1024];
        put_f32(&mut hdr, 0, 1.0);
        put_f32(&mut hdr, 1, 2.0);
        put_f32(&mut hdr, 2, 2.0);
        put_f32(&mut hdr, 4, 1.0);
        put_f32(&mut hdr, 11, 2.0);
        put_f32(&mut hdr, 12, 128.0);
        put_f32(&mut hdr, 37, 2.5); // PIXSIZ (angstroms), byte offset 148
        hdr[844..856].copy_from_slice(b"05-MAR-2007 ");
        hdr[856..864].copy_from_slice(b"10:11:12");
        hdr[864..874].copy_from_slice(b"Spider run");
        let path =
            std::env::temp_dir().join(format!("spider_ome_{}_{}.spi", std::process::id(), line!()));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&[0u8; 2 * 2 * 4]).unwrap();
        }
        let mut r = SpiderReader::new();
        r.set_id(&path).unwrap();
        let ome = r.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(image.name.as_deref(), Some("Spider run"));
        assert_eq!(
            image.acquisition_date.as_deref(),
            Some("2007-03-05T10:11:12")
        );
        assert!((image.physical_size_x.unwrap() - 2.5e-4).abs() < 1e-12);
        assert!((image.physical_size_y.unwrap() - 2.5e-4).abs() < 1e-12);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn spider_header_metadata_keys() {
        // Build a minimal 1024-byte little-endian Spider header (a single 2x2
        // 2D image, IFORM=1) plus the float32 pixel payload.
        let mut hdr = vec![0u8; 1024];
        put_f32(&mut hdr, 0, 1.0); // NSLICE (word 1)
        put_f32(&mut hdr, 1, 2.0); // NROW
        put_f32(&mut hdr, 2, 2.0); // IREC: no per-slice headers
        put_f32(&mut hdr, 4, 1.0); // IFORM (word 5)
        put_f32(&mut hdr, 6, 9.5); // FMAX (word 7)
        put_f32(&mut hdr, 7, -3.25); // FMIN (word 8)
        put_f32(&mut hdr, 11, 2.0); // NSAM (word 12)
        put_f32(&mut hdr, 12, 128.0); // LABREC (word 13) drives Java header size
        put_f32(&mut hdr, 21, 1024.0); // LABBYT (word 22), metadata only in Java

        let path = std::env::temp_dir().join(format!(
            "spider_meta_{}_{}.spi",
            std::process::id(),
            line!()
        ));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&[0u8; 2 * 2 * 4]).unwrap(); // 2x2 float32 plane
            f.flush().unwrap();
        }

        let mut r = SpiderReader::new();
        r.set_id(&path).unwrap();
        let md = &r.metadata().series_metadata;

        let int_of = |k: &str| match md.get(k) {
            Some(MetadataValue::Int(v)) => *v,
            other => panic!("{k} not Int: {other:?}"),
        };
        let float_of = |k: &str| match md.get(k) {
            Some(MetadataValue::Float(v)) => *v,
            other => panic!("{k} not Float: {other:?}"),
        };

        assert_eq!(int_of("IFORM"), 1);
        assert_eq!(int_of("NSLICE"), 1);
        assert_eq!(float_of("FMAX"), 9.5);
        assert_eq!(float_of("FMIN"), -3.25);
        assert_eq!(int_of("NSAM"), 2);
        assert!(matches!(md.get("CTIT"), Some(MetadataValue::String(_))));

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn spider_big_endian_header_and_pixels_match_java_detection() {
        let mut hdr = vec![0u8; 1024];
        put_f32_be(&mut hdr, 0, 1.0); // NSLICE
        put_f32_be(&mut hdr, 1, 2.0); // NROW
        put_f32_be(&mut hdr, 2, 2.0); // IREC: one leading header, no per-slice headers
        put_f32_be(&mut hdr, 4, 1.0); // IFORM
        put_f32_be(&mut hdr, 11, 2.0); // NSAM
        put_f32_be(&mut hdr, 12, 128.0); // LABREC
        put_f32_be(&mut hdr, 21, 1024.0); // LABBYT

        let path =
            std::env::temp_dir().join(format!("spider_be_{}_{}.spi", std::process::id(), line!()));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&hdr).unwrap();
            for value in [1.0f32, 2.0, 3.0, 4.0] {
                f.write_all(&value.to_be_bytes()).unwrap();
            }
            f.flush().unwrap();
        }

        let mut r = SpiderReader::new();
        let file_bytes = std::fs::read(&path).unwrap();
        assert!(r.is_this_type_by_bytes(&file_bytes));
        r.set_id(&path).unwrap();
        let meta = r.metadata();
        assert!(!meta.is_little_endian);
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(
            r.open_bytes(0).unwrap(),
            [1.0f32, 2.0, 3.0, 4.0]
                .into_iter()
                .flat_map(f32::to_be_bytes)
                .collect::<Vec<_>>()
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn spider_volume_offsets_ignore_optional_irec_and_honor_stack_headers() {
        for istack in [0., 2., -3.] {
            let stack = istack != 0.;
            let mut hdr = [0u8; 1024];
            for (word, value) in [
                (0, 2.),
                (1, 2.),
                (4, 3.),
                (11, 2.),
                (12, 128.),
                (21, 1024.),
                (22, 8.),
            ] {
                put_f32(&mut hdr, word, value);
            }
            if stack {
                put_f32(&mut hdr, 23, istack);
                put_f32(&mut hdr, 25, 2.);
            }
            let mut data = hdr.to_vec();
            if istack < 0. {
                data.extend_from_slice(&[0; 16]);
            }
            for volume in 0..if stack { 2 } else { 1 } {
                if stack {
                    data.extend_from_slice(&hdr);
                }
                for n in 0..8 {
                    data.extend_from_slice(&((volume * 8 + n) as f32).to_le_bytes());
                }
            }
            let path = std::env::temp_dir()
                .join(format!("spider_volume_{}_{istack}.spi", std::process::id()));
            std::fs::write(&path, &data).unwrap();
            let mut reader = SpiderReader::new();
            assert!(reader.is_this_type_by_bytes(&data));
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().image_count, if stack { 4 } else { 2 });
            for plane in 0..reader.metadata().image_count {
                let v = (plane * 4) as f32;
                assert_eq!(
                    reader.open_bytes_region(plane, 1, 0, 1, 2).unwrap(),
                    [(v + 1.).to_le_bytes(), (v + 3.).to_le_bytes()].concat()
                );
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn spider_one_header_per_slice_offsets_match_java() {
        let mut hdr = vec![0u8; 1024];
        put_f32(&mut hdr, 0, 2.0); // NSLICE
        put_f32(&mut hdr, 1, 1.0); // NROW
        put_f32(&mut hdr, 2, 3.0); // IREC, triggers oneHeaderPerSlice
        put_f32(&mut hdr, 4, 3.0); // IFORM = 3D volume
        put_f32(&mut hdr, 11, 1.0); // NSAM
        put_f32(&mut hdr, 12, 256.0); // LABREC
        put_f32(&mut hdr, 21, 1024.0); // LABBYT

        let path = std::env::temp_dir().join(format!(
            "spider_slice_headers_{}_{}.spi",
            std::process::id(),
            line!()
        ));
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&vec![0xaa; 1024]).unwrap(); // slice 0 header
            f.write_all(&10.0f32.to_le_bytes()).unwrap();
            f.write_all(&vec![0xbb; 1024]).unwrap(); // slice 1 header
            f.write_all(&20.0f32.to_le_bytes()).unwrap();
            f.flush().unwrap();
        }

        let mut r = SpiderReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.metadata().image_count, 2);
        assert_eq!(r.open_bytes(0).unwrap(), 10.0f32.to_le_bytes());
        assert_eq!(r.open_bytes(1).unwrap(), 20.0f32.to_le_bytes());

        std::fs::remove_file(&path).ok();
    }
}
