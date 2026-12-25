use crate::common::io::InputFile;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, LookupTable, MetadataLevel, MetadataOptions,
};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;

pub struct BmpReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixels: Option<BmpPixels>,
    level: MetadataLevel,
}

// BMP compression types.
const BMP_RAW: u32 = 0;
const BMP_RLE_8: u32 = 1;
const BMP_RLE_4: u32 = 2;
const BMP_BITFIELDS: u32 = 3;
const MAX_COMPRESSED_BMP_DECODE_BYTES: usize = 512 * 1024 * 1024;

impl BmpReader {
    pub fn new() -> Self {
        BmpReader {
            path: None,
            meta: None,
            pixels: None,
            level: MetadataLevel::All,
        }
    }
}

impl Default for BmpReader {
    fn default() -> Self {
        Self::new()
    }
}

fn rd_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn rd_i16(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}

fn bmp_abs_dimension(value: i32, axis: &str) -> Result<(u32, bool)> {
    if value == i32::MIN {
        return Err(BioFormatsError::InvalidData(format!(
            "BMP: {axis} dimension is out of range"
        )));
    }
    let invert = value < 0;
    let abs = value.abs();
    if abs < 1 {
        return Err(BioFormatsError::InvalidData(format!(
            "BMP: {axis} dimension must be non-zero"
        )));
    }
    Ok((abs as u32, invert))
}

enum BmpPixels {
    Indexed(RleRaster),
    Rows {
        file: InputFile,
        offset: u64,
        stride: u64,
        top_down: bool,
        depth: usize,
        masks: Option<[u32; 4]>,
    },
}

fn invalid(message: &str) -> BioFormatsError {
    BioFormatsError::InvalidData(format!("BMP: {message}"))
}

struct RleRaster {
    input: BufReader<InputFile>,
    end_offset: u64,
    /// Rows at or beyond this file-order index are blank after an early EOB.
    blank_from: Option<usize>,
    four: bool,
    // Checkpoints in bottom-up file order. A vertical delta may also
    // change X, so the byte offset alone is insufficient to resume.
    checkpoints: Vec<(usize, usize, u64)>,
}

impl RleRaster {
    fn region(
        &mut self,
        meta: &ImageMetadata,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        let (w, h) = (width as usize, height as usize);
        let left = left as usize;
        let bottom = (meta.size_y - top - height) as usize;
        let end = bottom + h;
        let four = self.four;
        let len = w
            .checked_mul(h)
            .filter(|&n| n <= MAX_COMPRESSED_BMP_DECODE_BYTES)
            .ok_or_else(|| invalid("decoded image is too large"))?;
        let mut out = vec![0; len];
        self.visit_runs(meta, bottom, end, left + w, |y, x, n, code, literal| {
            let from = x.max(left);
            let to = (x + n).min(left + w);
            if from < to {
                let start = (end - 1 - y) * w + (from - left);
                let dst = &mut out[start..start + (to - from)];
                let skip = from - x;
                if four {
                    for (i, pixel) in dst.iter_mut().enumerate() {
                        *pixel = Self::nibble(code, literal, skip + i);
                    }
                } else if literal.is_empty() {
                    dst.fill(code);
                } else {
                    dst.copy_from_slice(&literal[skip..skip + dst.len()]);
                }
            }
        })?;
        Ok(out)
    }

    fn nibble(code: u8, literal: &[u8], index: usize) -> u8 {
        let packed = if literal.is_empty() {
            code
        } else {
            literal[index / 2]
        };
        if index.is_multiple_of(2) {
            packed >> 4
        } else {
            packed & 15
        }
    }

    // Visit the sampled points in file order. Skipped rows and horizontal
    // deltas leave their destination samples zero. No full row is needed.
    fn sampled_thumbnail(&mut self, meta: &ImageMetadata) -> Result<Vec<u8>> {
        use crate::common::thumbnail::{source_center, thumbnail_dimensions};
        let (w, h) = (meta.size_x as usize, meta.size_y as usize);
        let (tw, th) = thumbnail_dimensions(meta);
        let (tw, th) = (tw as usize, th as usize);
        let mut out = vec![0; tw * th];
        let cols: Vec<_> = (0..tw).map(|dx| source_center(dx, w, tw)).collect();
        let rows: Vec<_> = (0..th)
            .rev()
            .map(|dy| h - 1 - source_center(dy, h, th))
            .collect();
        let (mut row, mut col) = (0, 0);
        let four = self.four;
        self.visit_runs(
            meta,
            rows[0],
            rows[th - 1] + 1,
            cols[tw - 1] + 1,
            |y, x, n, code, literal| {
                while rows[row] < y {
                    row += 1;
                    col = 0;
                }
                if rows[row] != y {
                    return;
                }
                while col < tw && cols[col] < x + n {
                    if cols[col] >= x {
                        let index = cols[col] - x;
                        out[(th - 1 - row) * tw + col] = if four {
                            Self::nibble(code, literal, index)
                        } else if literal.is_empty() {
                            code
                        } else {
                            literal[index]
                        };
                    }
                    col += 1;
                }
            },
        )?;
        Ok(out)
    }

    // An empty literal denotes an encoded run. The visitor receives
    // complete runs so cropped and sampled reads retain the nibble phase.
    fn visit_runs(
        &mut self,
        meta: &ImageMetadata,
        bottom: usize,
        end: usize,
        right: usize,
        mut visit: impl FnMut(usize, usize, usize, u8, &[u8]),
    ) -> Result<()> {
        if self.blank_from.is_some_and(|row| bottom >= row) {
            return Ok(());
        }
        let image_w = meta.size_x as usize;
        let four = self.four;
        // Area previews request bands in reverse file order. On a wide
        // RLE8 image, a fixed 64-row interval could replay 63 entire rows
        // per one-row request. Limit replay to one band for these images.
        // The large, sparsely sampled rasters still use coarse checkpoints.
        let checkpoint_rows =
            if !four && u64::from(meta.size_x) * u64::from(meta.size_y) <= i32::MAX as u64 {
                crate::common::thumbnail::thumbnail_band_rows(image_w).min(64)
            } else {
                64
            };
        let index = self.checkpoints.partition_point(|&(y, _, _)| y <= bottom) - 1;
        let (mut y, mut x, offset) = self.checkpoints[index];
        let input = &mut self.input;
        input.seek(SeekFrom::Start(offset))?;
        // Do not decode a trailing profile as commands if the RLE block
        // ends before the requested window. A zero biSizeImage means EOF.
        let mut input = input.take(self.end_offset - offset);
        let mut pair = [0; 2];
        let mut literal = [0; 256];
        while y < end {
            // Once the last requested scanline passes the window, no
            // subsequent command can change its pixels. A later request
            // resumes from a row checkpoint, never from this mid-row stop.
            if y + 1 == end && x >= right {
                break;
            }
            input.read_exact(&mut pair)?;
            let [count, code] = pair;
            match (count, code) {
                (0, 0) => {
                    x = 0;
                    y += 1;
                }
                (0, 1) => {
                    // Repeated bands above an early end marker would
                    // otherwise replay the last populated row each time.
                    self.blank_from = Some(y + usize::from(x != 0));
                    break;
                }
                (0, 2) => {
                    input.read_exact(&mut pair)?;
                    x += pair[0] as usize;
                    y += pair[1] as usize;
                    if x > image_w || y >= meta.size_y as usize {
                        return Err(invalid("RLE delta outside image"));
                    }
                }
                _ => {
                    let n = if count == 0 { code } else { count } as usize;
                    if n > image_w - x {
                        return Err(invalid("RLE run crosses row boundary"));
                    }
                    let data = if count == 0 {
                        let bytes = if four { n.div_ceil(2) } else { n };
                        input.read_exact(&mut literal[..bytes.next_multiple_of(2)])?;
                        &literal[..bytes]
                    } else {
                        &[]
                    };
                    if y >= bottom {
                        visit(y, x, n, code, data);
                    }
                    x += n;
                }
            }
            if y >= self.checkpoints.last().unwrap().0 + checkpoint_rows {
                self.checkpoints
                    .push((y, x, self.end_offset - input.limit()));
            }
        }
        Ok(())
    }
}

fn read_masks(file: &mut InputFile, depth: usize, alpha: bool) -> Result<[u32; 4]> {
    let mut used = 0u32;
    let mut masks = [0; 4];
    for (i, mask) in masks.iter_mut().take(if alpha { 4 } else { 3 }).enumerate() {
        let mut bytes = [0; 4];
        file.read_exact(&mut bytes)?;
        *mask = u32::from_le_bytes(bytes);
        if i == 3 && *mask == 0 {
            break;
        }
        if *mask == 0 || used & *mask != 0 || (depth == 16 && *mask > 65535) {
            return Err(invalid("invalid or overlapping color masks"));
        }
        let field = *mask >> mask.trailing_zeros();
        if field & field.wrapping_add(1) != 0 {
            return Err(invalid("noncontiguous color mask"));
        }
        used |= *mask;
    }
    Ok(masks)
}

fn open_bmp(path: &Path, level: MetadataLevel) -> Result<(ImageMetadata, BmpPixels)> {
    let mut file = InputFile::open(path)?;
    let len = file.len()?;
    let mut header = [0u8; 54];
    if len < 26 {
        return Err(invalid("short header"));
    }
    file.read_exact(&mut header[..26])?;
    if &header[..2] != b"BM" {
        return Err(invalid("bad magic"));
    }
    let offset = u64::from(rd_i32(&header, 10) as u32);
    let dib = u64::from(rd_i32(&header, 14) as u32);
    if offset < 14 + dib || offset > len {
        return Err(invalid("invalid header or pixel offset"));
    }
    // BITMAPCOREHEADER stores unsigned 16-bit dimensions and BGR triples.
    // The later BITMAPINFOHEADER family stores signed dimensions and BGRX.
    let core = dib == 12;
    let (width, height, planes, depth, compression) = if core {
        (
            i32::from(rd_i16(&header, 18) as u16),
            i32::from(rd_i16(&header, 20) as u16),
            rd_i16(&header, 22),
            rd_i16(&header, 24) as usize,
            BMP_RAW,
        )
    } else {
        if dib < 40 {
            return Err(invalid("unsupported DIB header"));
        }
        file.read_exact(&mut header[26..])?;
        (
            rd_i32(&header, 18),
            rd_i32(&header, 22),
            rd_i16(&header, 26),
            rd_i16(&header, 28) as usize,
            rd_i32(&header, 30) as u32,
        )
    };
    if planes != 1 {
        return Err(invalid("invalid plane count"));
    }
    let (size_x, negative) = bmp_abs_dimension(width, "width")?;
    if negative {
        return Err(invalid("negative width"));
    }
    let (size_y, top_down) = bmp_abs_dimension(height, "height")?;
    let masks = match (compression, depth) {
        (BMP_RAW, 16) => Some([0x7c00, 0x03e0, 0x001f, 0]),
        (BMP_RAW, 1 | 2 | 4 | 8 | 24 | 32) => None,
        (BMP_RLE_4, 4) | (BMP_RLE_8, 8) if !top_down => None,
        (BMP_BITFIELDS | 6, 16 | 32) => {
            if offset < 66 || (compression == 6 && offset < 70) {
                return Err(invalid("missing color masks"));
            }
            // A 40-byte DIB may include an unofficial fourth mask. A declared
            // optimization palette follows the RGB masks at this same offset.
            let palette = rd_i32(&header, 46) as u32;
            let alpha =
                dib >= 56 || (dib == 40 && offset == 70 && palette == 0) || compression == 6;
            let masks = read_masks(&mut file, depth, alpha)?;
            if compression == 6 && masks[3] == 0 {
                return Err(invalid("missing alpha mask"));
            }
            Some(masks)
        }
        _ => return Err(invalid("unsupported compression or bit depth")),
    };
    let size_c = match masks {
        Some(m) if m[3] != 0 => 4,
        Some(_) => 3,
        None if depth == 32 => 4,
        None if depth == 24 => 3,
        _ => 1,
    };
    let mut lookup_table = None;
    if depth <= 8 {
        let start = 14 + dib;
        let entry_bytes = if core { 3 } else { 4 };
        let available = (offset - start) as usize / entry_bytes;
        let declared = rd_i32(&header, 46) as usize;
        if declared > 1 << depth || declared > available {
            return Err(invalid("invalid palette color count"));
        }
        let count = if declared == 0 {
            available.min(1 << depth)
        } else {
            declared
        };
        if count > 0 {
            file.seek(SeekFrom::Start(start))?;
            let mut entries = [0u8; 1024];
            file.read_exact(&mut entries[..count * entry_bytes])?;
            let channel = |i: usize| {
                (0..256)
                    .map(|p| u16::from(entries[p * entry_bytes + i]))
                    .collect()
            };
            lookup_table = Some(LookupTable {
                red: channel(2),
                green: channel(1),
                blue: channel(0),
            });
        }
    }
    let pixels = if matches!(compression, BMP_RLE_4 | BMP_RLE_8) {
        let image_size = u64::from(rd_i32(&header, 34) as u32);
        BmpPixels::Indexed(RleRaster {
            input: BufReader::new(file),
            blank_from: None,
            end_offset: if image_size == 0 {
                len
            } else {
                len.min(offset + image_size)
            },
            four: depth == 4,
            checkpoints: vec![(0, 0, offset)],
        })
    } else {
        let stride = (u64::from(size_x) * depth as u64).div_ceil(32) * 4;
        // Some writers omit the alignment padding after the final stored
        // row. Java and Pillow still read these files.
        let last_row = (u64::from(size_x) * depth as u64).div_ceil(8);
        if (len - offset) < u64::from(size_y - 1) * stride + last_row {
            return Err(invalid("pixel data is shorter than expected"));
        }
        BmpPixels::Rows {
            file,
            offset,
            stride,
            top_down,
            depth,
            masks,
        }
    };
    let mut meta = ImageMetadata {
        size_x,
        size_y,
        size_z: 1,
        size_c,
        size_t: 1,
        pixel_type: PixelType::Uint8,
        bits_per_pixel: 8,
        image_count: 1,
        dimension_order: DimensionOrder::XYCTZ,
        is_rgb: size_c > 1,
        is_interleaved: true,
        is_indexed: lookup_table.is_some(),
        is_little_endian: true,
        resolution_count: 1,
        lookup_table,
        ..Default::default()
    };
    meta.false_color = false;
    if level == MetadataLevel::Minimal {
        return Ok((meta, pixels));
    }
    use crate::common::metadata::MetadataValue;
    let compression_name = match compression {
        BMP_RAW => "None",
        BMP_RLE_4 => "4 bit run length encoding",
        BMP_RLE_8 => "8 bit run length encoding",
        _ => "RGB bitmap with mask",
    };
    meta.series_metadata.extend([
        (
            "Magic identifier".into(),
            MetadataValue::String("BM".into()),
        ),
        (
            "File size (in bytes)".into(),
            MetadataValue::Int(i64::from(rd_i32(&header, 2) as u32)),
        ),
        ("Color planes".into(), MetadataValue::Int(planes.into())),
        ("Indexed color".into(), MetadataValue::Bool(meta.is_indexed)),
        ("Image width".into(), MetadataValue::Int(size_x.into())),
        ("Image height".into(), MetadataValue::Int(size_y.into())),
        (
            "Bits per pixel".into(),
            MetadataValue::Int(if depth >= 24 { 8 } else { depth as i64 }),
        ),
        (
            "Compression type".into(),
            MetadataValue::String(compression_name.into()),
        ),
    ]);
    if !core {
        for (key, pos) in [("X resolution", 38), ("Y resolution", 42)] {
            meta.series_metadata
                .insert(key.into(), MetadataValue::Int(rd_i32(&header, pos).into()));
        }
    }
    Ok((meta, pixels))
}

impl BmpPixels {
    fn region(&mut self, meta: &ImageMetadata, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        crate::common::region::validate_region("BMP", meta.size_x, meta.size_y, x, y, w, h)?;
        let Self::Rows {
            file,
            offset,
            stride,
            top_down,
            depth,
            masks,
        } = self
        else {
            let Self::Indexed(plane) = self else {
                unreachable!()
            };
            return plane.region(meta, x, y, w, h);
        };
        let channels = meta.size_c as usize;
        let depth = *depth;
        let row_len = (w as usize)
            .checked_mul(channels)
            .ok_or_else(|| invalid("row size overflow"))?;
        let len = row_len
            .checked_mul(h as usize)
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| invalid("image size overflow"))?;
        let mut out = vec![0; len];
        let first_bit = u64::from(x) * depth as u64;
        let bit = (first_bit % 8) as usize;
        let bytes = usize::try_from((bit as u64 + u64::from(w) * depth as u64).div_ceil(8))
            .map_err(|_| invalid("packed row overflow"))?;
        let mut packed = if masks.is_some() || depth < 8 {
            vec![0; bytes]
        } else {
            Vec::new()
        };
        // The masks are fixed for the image. Precompute channel shifts and
        // scales once per crop, avoiding division for ordinary 8-bit fields.
        let fields = masks.as_ref().map(|masks| {
            masks.map(|mask| {
                let shift = mask.trailing_zeros().min(31);
                (mask, shift, u64::from(mask >> shift))
            })
        });
        let first = if *top_down { y } else { meta.size_y - y - h };
        let start = *offset + u64::from(first) * *stride + first_bit / 8;
        file.seek(SeekFrom::Start(start))?;
        // Contiguous top-down, byte-aligned rows need a single read.
        if *top_down && depth >= 8 && masks.is_none() && row_len as u64 == *stride {
            file.read_exact(&mut out)?;
            if channels >= 3 {
                for pixel in out.chunks_exact_mut(channels) {
                    pixel.swap(0, 2);
                }
            }
            return Ok(out);
        }
        // Buffer narrow contiguous scanlines, including padding. For sparse
        // crops in wide images read only the bytes requested by the caller.
        // A one-byte scanline still occupies four bytes after alignment.
        // Avoid a seek and a read per row on these tall, narrow images.
        let capacity = if h > 1 && *stride <= 8192 && (*stride == 4 || bytes as u64 * 2 >= *stride)
        {
            (u64::from(h - 1) * *stride + bytes as u64).min(64 * 1024) as usize
        } else {
            0
        };
        let mut file = BufReader::with_capacity(capacity, file);
        for i in 0..h as usize {
            if i != 0 && bytes as u64 != *stride {
                file.seek_relative((*stride - bytes as u64) as i64)?;
            }
            let row = if *top_down { i } else { h as usize - 1 - i };
            let dst = &mut out[row * row_len..(row + 1) * row_len];
            if let Some(fields) = &fields {
                file.read_exact(&mut packed)?;
                for (src, pixel) in packed
                    .chunks_exact(depth / 8)
                    .zip(dst.chunks_exact_mut(channels))
                {
                    let word = if depth == 16 {
                        u16::from_le_bytes([src[0], src[1]]) as u32
                    } else {
                        u32::from_le_bytes(src.try_into().unwrap())
                    };
                    for (v, &(mask, shift, max)) in pixel.iter_mut().zip(fields.iter()) {
                        let sample = u64::from((word & mask) >> shift);
                        *v = if max == 255 {
                            sample as u8
                        } else {
                            ((sample * 255 + max / 2) / max) as u8
                        };
                    }
                }
            } else if depth < 8 {
                file.read_exact(&mut packed)?;
                for (j, pixel) in dst.iter_mut().enumerate() {
                    let b = bit + j * depth;
                    *pixel = (packed[b / 8] >> (8 - depth - b % 8)) & ((1 << depth) - 1);
                }
            } else {
                file.read_exact(dst)?;
                if channels >= 3 {
                    for pixel in dst.chunks_exact_mut(channels) {
                        pixel.swap(0, 2);
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
fn load_bmp(path: &Path) -> Result<(ImageMetadata, Vec<u8>)> {
    let (meta, mut pixels) = open_bmp(path, MetadataLevel::All)?;
    let buf = pixels.region(&meta, 0, 0, meta.size_x, meta.size_y)?;
    Ok((meta, buf))
}

impl FormatReader for BmpReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("bmp"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(b"BM")
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.level = options.level;
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let (meta, pixels) = open_bmp(path, self.level)?;
        self.path = Some(path.to_path_buf());
        self.meta = Some(meta);
        self.pixels = Some(pixels);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.pixels = None;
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
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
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
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        self.pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?
            .region(meta, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if let (Some(BmpPixels::Indexed(rle)), Some(meta)) = (&mut self.pixels, &self.meta) {
            // Ordinary RLE8 previews retain Java's area averaging. When one
            // row exceeds the decode limit or the raster cannot fit a Java
            // array, sample native indices at pixel centres as for RLE4.
            // This bounds memory but can miss features between sample points.
            if rle.four
                || meta.size_x as usize > MAX_COMPRESSED_BMP_DECODE_BYTES
                || u64::from(meta.size_x) * u64::from(meta.size_y) > i32::MAX as u64
            {
                if plane_index != 0 {
                    return Err(BioFormatsError::PlaneOutOfRange(plane_index));
                }
                return rle.sampled_thumbnail(meta);
            }
        }
        match &self.pixels {
            // BI_RGB stores BGRX. The unused high byte is often zero, so
            // treating it as alpha would turn a colour preview black.
            Some(BmpPixels::Rows { depth, masks, .. })
                if *depth < 8 || (*depth == 32 && masks.is_none()) =>
            {
                crate::common::thumbnail::native_region_thumbnail(self, plane_index)
            }
            _ => crate::common::thumbnail::region_thumbnail(self, plane_index),
        }
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::metadata::MetadataValue;
        use crate::common::ome_metadata::OmeMetadata;
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        if let Some(img) = ome.images.get_mut(0) {
            // MetadataTools.populatePixels sets the image name to the basename.
            img.name = self
                .path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
            // BMPReader.java: resolution is stored as pixels-per-metre; convert
            // to microns-per-pixel via 1000000 / pixelsPerMetre. A non-positive
            // value yields no PhysicalSize (FormatTools.getPhysicalSizeX -> null).
            let phys = |key: &str| -> Option<f64> {
                match meta.series_metadata.get(key) {
                    Some(MetadataValue::Int(v)) if *v > 0 => Some(1_000_000.0 / *v as f64),
                    _ => None,
                }
            };
            if self.level != MetadataLevel::Minimal {
                img.physical_size_x = phys("X resolution");
                img.physical_size_y = phys("Y resolution");
            } else {
                img.physical_size_x = None;
                img.physical_size_y = None;
            }
        }
        Some(ome)
    }
}

use crate::common::writer::FormatWriter;

const BMP_WRITE_PIXELS: usize = 16 * 1024;

struct BmpLayout {
    file_size: u32,
    padding: usize,
    size_x: u32,
    size_y: u32,
    is_interleaved: bool,
    resolution: [i32; 2],
}

pub struct BmpWriter {
    path: Option<PathBuf>,
    meta: Option<BmpLayout>,
    wrote: bool,
}

impl BmpWriter {
    pub fn new() -> Self {
        BmpWriter {
            path: None,
            meta: None,
            wrote: false,
        }
    }
}

impl Default for BmpWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatWriter for BmpWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("bmp"))
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if self.path.is_some() && !self.wrote {
            return Err(invalid("current output is missing plane 0"));
        }
        let logical_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        let required_planes = meta
            .size_z
            .max(1)
            .checked_mul(logical_c)
            .and_then(|v| v.checked_mul(meta.size_t.max(1)))
            .ok_or_else(|| BioFormatsError::Format("BMP writer plane count overflow".into()))?;
        if required_planes > 1 || meta.image_count > 1 {
            return Err(BioFormatsError::UnsupportedFormat(
                "BMP writer supports only one plane".into(),
            ));
        }
        if meta.pixel_type != PixelType::Uint8 {
            return Err(BioFormatsError::UnsupportedFormat(
                "BMP writer only supports Uint8".into(),
            ));
        }
        if !meta.is_rgb || meta.size_c != 3 {
            return Err(BioFormatsError::UnsupportedFormat(
                "BMP writer only supports RGB Uint8 data".into(),
            ));
        }
        // An open destination requires a successful plane before reuse.
        // Reject unrepresentable layouts while callers can still correct them.
        let (w, h) = (meta.size_x, meta.size_y);
        if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 {
            return Err(invalid("invalid writer dimensions"));
        }
        let stride = (u64::from(w) * 3).next_multiple_of(4);
        let file_size = u32::try_from(54 + stride * u64::from(h))
            .map_err(|_| invalid("file size exceeds BMP limit"))?;
        // A legal 32-bit BMP file size can exceed a 32-bit Rust slice.
        crate::common::writer::expected_plane_len(meta)?;
        self.path = None;
        let resolution =
            ["X resolution", "Y resolution"].map(|key| match meta.series_metadata.get(key) {
                Some(crate::common::metadata::MetadataValue::Int(v)) => {
                    i32::try_from(*v).unwrap_or_default()
                }
                _ => 0,
            });
        self.meta = Some(BmpLayout {
            file_size,
            padding: (stride - u64::from(w) * 3) as usize,
            size_x: meta.size_x,
            size_y: meta.size_y,
            is_interleaved: meta.is_interleaved,
            resolution,
        });
        self.wrote = false;
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        if self.path.is_some() && !self.wrote {
            return Err(invalid("current output is missing plane 0"));
        }
        self.path = Some(path.to_path_buf());
        self.wrote = false;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.path.is_some() && !self.wrote {
            return Err(BioFormatsError::Format(
                "BMP writer closed before plane 0 was written".into(),
            ));
        }
        self.path = None;
        self.meta = None;
        self.wrote = false;
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        if plane_index != 0 {
            return Err(BioFormatsError::Format(
                "BMP writer supports only one plane".into(),
            ));
        }
        if self.wrote {
            return Err(BioFormatsError::Format(
                "BMP writer already wrote plane 0".into(),
            ));
        }
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (w, h) = (meta.size_x, meta.size_y);
        use std::io::Write;
        let file_size = meta.file_size;
        let plane = w as usize * h as usize;
        if data.len() != plane * 3 {
            return Err(invalid("bad data length"));
        }
        let mut header = [0u8; 54];
        header[..2].copy_from_slice(b"BM");
        header[2..6].copy_from_slice(&file_size.to_le_bytes());
        header[10] = 54;
        header[14] = 40;
        header[18..22].copy_from_slice(&w.to_le_bytes());
        header[22..26].copy_from_slice(&h.to_le_bytes());
        header[26] = 1;
        header[28] = 24;
        header[34..38].copy_from_slice(&(file_size - 54).to_le_bytes());
        header[38..42].copy_from_slice(&meta.resolution[0].to_le_bytes());
        header[42..46].copy_from_slice(&meta.resolution[1].to_le_bytes());
        let mut file = std::io::BufWriter::new(File::create(path)?);
        file.write_all(&header)?;
        let width = w as usize;
        let padding = meta.padding;
        let mut chunk = vec![0u8; width.min(BMP_WRITE_PIXELS) * 3];
        for y in (0..h as usize).rev() {
            for x in (0..width).step_by(BMP_WRITE_PIXELS) {
                let start = y * width + x;
                let pixels = &mut chunk[..(width - x).min(BMP_WRITE_PIXELS) * 3];
                if meta.is_interleaved {
                    pixels.copy_from_slice(&data[start * 3..start * 3 + pixels.len()]);
                    for pixel in pixels.as_chunks_mut::<3>().0 {
                        pixel.swap(0, 2);
                    }
                } else {
                    for (i, pixel) in pixels.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                        let p = start + i;
                        pixel.copy_from_slice(&[data[p + plane * 2], data[p + plane], data[p]]);
                    }
                }
                file.write_all(pixels)?;
            }
            file.write_all(&[0; 3][..padding])?;
        }
        file.flush()?;
        self.wrote = true;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_bmp_{name}_{nanos}.bmp"))
    }

    /// Build a minimal BMP header for a BITFIELDS image.
    fn write_bmp(path: &Path, w: i32, h: i32, bpp: u16, masks: &[u32], pixel_data: &[u8]) {
        let palette_or_mask_bytes = masks.len() * 4;
        let header = 14 + 40 + palette_or_mask_bytes;
        let mut buf: Vec<u8> = Vec::new();
        // BITMAPFILEHEADER
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&((header + pixel_data.len()) as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // reserved
        buf.extend_from_slice(&(header as u32).to_le_bytes()); // pixel offset
                                                               // BITMAPINFOHEADER (40 bytes)
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&w.to_le_bytes());
        buf.extend_from_slice(&h.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // planes
        buf.extend_from_slice(&bpp.to_le_bytes());
        buf.extend_from_slice(&3u32.to_le_bytes()); // BITFIELDS
        buf.extend_from_slice(&0u32.to_le_bytes()); // image size
        buf.extend_from_slice(&0i32.to_le_bytes()); // x ppm
        buf.extend_from_slice(&0i32.to_le_bytes()); // y ppm
        buf.extend_from_slice(&0u32.to_le_bytes()); // colors used
        buf.extend_from_slice(&0u32.to_le_bytes()); // colors important
        for m in masks {
            buf.extend_from_slice(&m.to_le_bytes());
        }
        buf.extend_from_slice(pixel_data);
        let mut f = File::create(path).unwrap();
        f.write_all(&buf).unwrap();
    }

    fn write_raw_bmp(path: &Path, w: i32, h: i32, bpp: u16, pixel_data: &[u8]) {
        let header = 14 + 40;
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&((header + pixel_data.len()) as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(header as u32).to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&w.to_le_bytes());
        buf.extend_from_slice(&h.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&bpp.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(pixel_data);
        let mut f = File::create(path).unwrap();
        f.write_all(&buf).unwrap();
    }

    fn write_compressed_bmp(
        path: &Path,
        w: i32,
        h: i32,
        bpp: u16,
        compression: u32,
        n_colors: u32,
        pixel_data: &[u8],
    ) {
        let palette_bytes = n_colors as usize * 4;
        let header = 14 + 40 + palette_bytes;
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&((header + pixel_data.len()) as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(header as u32).to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&w.to_le_bytes());
        buf.extend_from_slice(&h.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&bpp.to_le_bytes());
        buf.extend_from_slice(&compression.to_le_bytes());
        buf.extend_from_slice(&(pixel_data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&n_colors.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        for i in 0..n_colors {
            let v = i as u8;
            buf.extend_from_slice(&[v, v, v, 0]);
        }
        buf.extend_from_slice(pixel_data);
        let mut f = File::create(path).unwrap();
        f.write_all(&buf).unwrap();
    }

    #[test]
    fn bitmap_core_header_has_short_dimensions_and_three_byte_palette_entries() {
        let path = tmp_path("core");
        let mut bytes = [0u8; 40];
        bytes[..2].copy_from_slice(b"BM");
        bytes[2] = 40;
        bytes[10] = 32;
        bytes[14] = 12;
        bytes[18] = 3;
        bytes[20] = 2;
        bytes[22] = 1;
        bytes[24] = 1;
        bytes[26..32].copy_from_slice(&[0, 0, 0, 10, 20, 30]);
        bytes[32] = 0x40;
        bytes[36] = 0xa0;
        std::fs::write(&path, bytes).unwrap();
        let (meta, data) = load_bmp(&path).unwrap();
        assert_eq!(data, [1, 0, 1, 0, 1, 0]);
        assert_eq!(meta.lookup_table.as_ref().unwrap().red[1], 30);
        assert!(matches!(
            meta.series_metadata["Bits per pixel"],
            crate::common::metadata::MetadataValue::Int(1)
        ));
        assert_eq!(meta.series_metadata["Compression type"].to_string(), "None");
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), data);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn two_bit_palette_crop_preserves_indices_across_bytes() {
        let path = tmp_path("packed_two");
        write_compressed_bmp(
            &path,
            5,
            2,
            2,
            BMP_RAW,
            4,
            &[0xe4, 0xc0, 0, 0, 0x1b, 0x40, 0, 0],
        );
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().lookup_table.as_ref().unwrap().blue[3], 3);
        assert_eq!(
            reader.open_bytes_region(0, 2, 0, 3, 2).unwrap(),
            [2, 3, 1, 1, 0, 3]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn minimal_mode_skips_original_header_and_calibration() {
        let path = tmp_path("minimal");
        write_raw_bmp(&path, 1, 1, 24, &[3, 2, 1, 0]);
        let mut data = std::fs::read(&path).unwrap();
        data[38..42].copy_from_slice(&4000i32.to_le_bytes());
        std::fs::write(&path, data).unwrap();
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        let metadata = &reader.metadata().series_metadata;
        assert_eq!(metadata["Magic identifier"].to_string(), "BM");
        assert_eq!(metadata["File size (in bytes)"].to_string(), "58");
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].physical_size_x,
            Some(250.0)
        );
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().series_metadata.is_empty());
        assert!(!reader.metadata().false_color);
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].physical_size_x,
            None
        );
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rgb_writer_preserves_calibration_and_buffers_padded_rows() {
        for interleaved in [true, false] {
            let path = tmp_path("calibrated");
            let mut meta = ImageMetadata {
                size_x: 1,
                size_y: 3,
                size_c: 3,
                is_rgb: true,
                is_interleaved: interleaved,
                pixel_type: PixelType::Uint8,
                ..Default::default()
            };
            meta.series_metadata.insert(
                "X resolution".into(),
                crate::common::metadata::MetadataValue::Int(4000),
            );
            meta.series_metadata.insert(
                "Y resolution".into(),
                crate::common::metadata::MetadataValue::Int(2000),
            );
            let mut writer = BmpWriter::new();
            writer.set_metadata(&meta).unwrap();
            writer.set_id(&path).unwrap();
            let raw = if interleaved {
                [1, 2, 3, 4, 5, 6, 7, 8, 9]
            } else {
                [1, 4, 7, 2, 5, 8, 3, 6, 9]
            };
            writer.save_bytes(0, &raw).unwrap();
            writer.close().unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(&bytes[54..], &[9, 8, 7, 0, 6, 5, 4, 0, 3, 2, 1, 0]);
            let mut reader = BmpReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].physical_size_x, Some(250.0));
            assert_eq!(ome.images[0].physical_size_y, Some(500.0));
            reader.close().unwrap();
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn writer_pads_only_after_the_final_chunk_of_a_wide_row() {
        let w = BMP_WRITE_PIXELS + 1;
        let plane = w * 2;
        for interleaved in [true, false] {
            let path = tmp_path("wide_chunk");
            let mut writer = BmpWriter::new();
            let meta = ImageMetadata {
                size_x: w as u32,
                size_y: 2,
                size_c: 3,
                is_rgb: true,
                is_interleaved: interleaved,
                ..Default::default()
            };
            let rgb: Vec<u8> = (0..plane * 3).map(|i| i as u8).collect();
            let data = if interleaved {
                rgb.clone()
            } else {
                let mut planar = Vec::new();
                for c in 0..3 {
                    planar.extend(rgb.iter().skip(c).step_by(3).copied());
                }
                planar
            };
            writer.set_metadata(&meta).unwrap();
            writer.set_id(&path).unwrap();
            writer.save_bytes(0, &data).unwrap();
            writer.close().unwrap();
            assert_eq!(load_bmp(&path).unwrap().1, rgb);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn writer_rejects_impossible_layout_before_binding_destination() {
        let path = tmp_path("corrected_layout");
        let mut writer = BmpWriter::new();
        let mut meta = ImageMetadata {
            size_c: 3,
            is_rgb: true,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        for (w, h) in [(0, 1), (1, 0), (u32::MAX, 1), (1, 1_073_741_824)] {
            meta.size_x = w;
            meta.size_y = h;
            assert!(writer.set_metadata(&meta).is_err());
            assert!(writer.set_id(&path).is_err());
        }
        meta.size_x = 1;
        meta.size_y = 1;
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[4, 5, 6]).unwrap();
        writer.close().unwrap();
        assert_eq!(load_bmp(&path).unwrap().1, [4, 5, 6]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn writer_checks_input_slice_limit_separately_from_file_size() {
        let meta = ImageMetadata {
            size_x: 1_000_000_000,
            size_y: 1,
            size_c: 3,
            is_rgb: true,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let mut writer = BmpWriter::new();
        assert_eq!(writer.set_metadata(&meta).is_ok(), usize::BITS > 32);
    }

    #[test]
    fn writer_reuse_requires_a_new_plane_per_destination() {
        let first = tmp_path("first");
        let second = tmp_path("second");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_c: 3,
            is_rgb: true,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let mut writer = BmpWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&first).unwrap();
        assert!(writer.set_id(&second).is_err());
        assert!(writer.set_metadata(&meta).is_err());
        writer.save_bytes(0, &[1, 2, 3]).unwrap();
        writer.set_id(&second).unwrap();
        assert!(writer.close().is_err());
        writer.save_bytes(0, &[4, 5, 6]).unwrap();
        writer.close().unwrap();
        assert_eq!(load_bmp(&first).unwrap().1, [1, 2, 3]);
        assert_eq!(load_bmp(&second).unwrap().1, [4, 5, 6]);
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
    }

    #[test]
    fn optimization_palette_does_not_supply_an_alpha_mask() {
        let path = tmp_path("optimization_palette");
        write_bmp(
            &path,
            1,
            1,
            16,
            &[0xf800, 0x07e0, 0x001f, 0x00ff0000],
            &[0, 0xf8, 0, 0],
        );
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[46..50].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let (meta, data) = load_bmp(&path).unwrap();
        assert_eq!(meta.size_c, 3);
        assert_eq!(data, [255, 0, 0]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn top_down_contiguous_rgb_preserves_crop_order() {
        let path = tmp_path("top_down_contiguous");
        write_raw_bmp(&path, 1, -3, 32, &[3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 0, 1, 1, 2).unwrap(),
            [5, 6, 7, 8, 9, 10, 11, 12]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn single_byte_rows_skip_three_padding_bytes_across_buffer_refills() {
        let path = tmp_path("single_byte_rows");
        let height = 16_387;
        let data: Vec<_> = (0..height).flat_map(|i| [i as u8, 77, 88, 99]).collect();
        write_raw_bmp(&path, 1, height, 8, &data);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        let expected: Vec<_> = (0..height).rev().map(|i| i as u8).collect();
        assert_eq!(reader.open_bytes(0).unwrap(), expected);
        assert_eq!(
            reader.open_bytes_region(0, 0, 1, 1, 4).unwrap(),
            expected[1..5]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wide_raw_preview_reads_only_sampled_packed_bytes() {
        let path = tmp_path("sparse_packed_preview");
        let width = 1u64 << 25;
        write_raw_bmp(&path, width as i32, 1, 1, &[]);
        let mut file = File::options().write(true).open(&path).unwrap();
        file.set_len(54 + width / 8).unwrap();
        let last = 54 + (width - width / 256) / 8;
        file.seek(SeekFrom::Start(last)).unwrap();
        file.write_all(&[0x80]).unwrap();
        drop(file);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        let mut expected = [0; 128];
        expected[127] = 1;
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
        let Some(BmpPixels::Rows { file, .. }) = &mut reader.pixels else {
            panic!()
        };
        assert_eq!(file.stream_position().unwrap(), last + 1);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bgrx_thumbnail_does_not_treat_padding_as_alpha() {
        let path = tmp_path("bgrx_thumbnail");
        let mut reader = BmpReader::new();
        let pixels = [30, 20, 10, 0].repeat(256);
        write_raw_bmp(&path, 256, 1, 32, &pixels);
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_thumb_bytes(0).unwrap(),
            [10, 20, 30, 0].repeat(128)
        );
        reader.close().unwrap();

        // The same bytes do denote transparency with an explicit alpha mask.
        write_bmp(
            &path,
            256,
            1,
            32,
            &[0x00ff0000, 0x0000ff00, 0x000000ff, 0xff000000],
            &pixels,
        );
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), vec![0; 128 * 4]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bitfields_16bit_decodes_rgb565() {
        let path = tmp_path("bf16");
        let red: u16 = 0x1F << 11;
        let row = [red.to_le_bytes()[0], red.to_le_bytes()[1], 0, 0];
        write_bmp(&path, 1, 1, 16, &[0xF800, 0x07E0, 0x001F], &row);
        let (meta, buf) = load_bmp(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(buf, [255, 0, 0]);
    }

    #[test]
    fn bitfields_32bit_decodes_rgba() {
        let path = tmp_path("bf32");
        let pixel: u32 = 0x80102030;
        write_bmp(
            &path,
            1,
            1,
            32,
            &[0x00FF0000, 0x0000FF00, 0x000000FF, 0xFF000000],
            &pixel.to_le_bytes(),
        );
        let (meta, buf) = load_bmp(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(meta.size_c, 4);
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(buf, [16, 32, 48, 128]);
    }

    #[test]
    fn raw_payload_rejects_truncated_rows() {
        let path = tmp_path("raw_truncated");
        // 2x2 24-bit rows need 6 pixel bytes each, padded to 8 bytes. This
        // provides only one complete row, so the second must not decode as
        // zero-filled pixels.
        write_raw_bmp(&path, 2, 2, 24, &[1, 2, 3, 4, 5, 6, 0, 0]);
        let err = load_bmp(&path).expect_err("truncated raw BMP payload should be rejected");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("shorter"))
        );
    }

    #[test]
    fn raw_payload_accepts_missing_final_row_padding() {
        let path = tmp_path("raw_final_unpadded");
        // 3x2 24-bit rows use 9 bytes padded to 12. The last stored row
        // (the top image row) has no trailing padding, as Pillow accepts.
        let mut data = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0];
        data.extend_from_slice(&[11, 12, 13, 14, 15, 16, 17, 18, 19]);
        write_raw_bmp(&path, 3, 2, 24, &data);
        let (_, pixels) = load_bmp(&path).unwrap();
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        let crop = reader.open_bytes_region(0, 1, 0, 2, 2).unwrap();
        reader.open_thumb_bytes(0).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            pixels,
            [13, 12, 11, 16, 15, 14, 19, 18, 17, 3, 2, 1, 6, 5, 4, 9, 8, 7]
        );
        assert_eq!(crop, [16, 15, 14, 19, 18, 17, 6, 5, 4, 9, 8, 7]);
    }

    #[test]
    fn malformed_header_fields_return_errors_without_panics() {
        let zero_width = tmp_path("zero_width");
        write_raw_bmp(&zero_width, 0, 1, 24, &[]);
        let err = load_bmp(&zero_width).expect_err("zero width must be rejected");
        std::fs::remove_file(&zero_width).ok();
        assert!(matches!(err, BioFormatsError::InvalidData(_)));

        let zero_height = tmp_path("zero_height");
        write_raw_bmp(&zero_height, 1, 0, 24, &[]);
        let err = load_bmp(&zero_height).expect_err("zero height must be rejected");
        std::fs::remove_file(&zero_height).ok();
        assert!(matches!(err, BioFormatsError::InvalidData(_)));

        let min_width = tmp_path("min_width");
        write_raw_bmp(&min_width, i32::MIN, 1, 24, &[]);
        let err = load_bmp(&min_width).expect_err("i32::MIN width must be rejected");
        std::fs::remove_file(&min_width).ok();
        assert!(matches!(err, BioFormatsError::InvalidData(_)));

        let bad_bpp = tmp_path("bad_bpp");
        write_raw_bmp(&bad_bpp, 1, 1, 0, &[]);
        let err = load_bmp(&bad_bpp).expect_err("zero bits per pixel must be rejected");
        std::fs::remove_file(&bad_bpp).ok();
        assert!(matches!(err, BioFormatsError::InvalidData(_)));

        let bad_colors = tmp_path("bad_colors");
        write_compressed_bmp(&bad_colors, 1, 1, 8, BMP_RLE_8, 257, &[0, 1]);
        let err = load_bmp(&bad_colors).expect_err("oversized palette must be rejected");
        std::fs::remove_file(&bad_colors).ok();
        assert!(matches!(err, BioFormatsError::InvalidData(_)));
    }

    #[test]
    fn huge_raw_declaration_rejects_before_plane_allocation() {
        let path = tmp_path("huge_raw_short");
        write_raw_bmp(&path, 50_000, 50_000, 24, &[]);
        let err = load_bmp(&path).expect_err("short huge BMP must not allocate declared plane");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("shorter"))
        );
    }

    #[test]
    fn huge_compressed_declaration_rejects_before_plane_allocation() {
        let path = tmp_path("huge_rle_short");
        write_compressed_bmp(&path, 50_000, 50_000, 8, BMP_RLE_8, 4, &[0, 1]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 2000, 3000, 2, 1).unwrap(),
            [0, 0]
        );
        let err = reader
            .open_bytes(0)
            .expect_err("huge compressed BMP must not allocate plane");
        std::fs::remove_file(&path).ok();
        assert!(
            matches!(err, BioFormatsError::InvalidData(message) if message.contains("too large"))
        );
    }

    #[test]
    fn rle8_deltas_short_rows_absolute_padding_and_bottom_up_order() {
        let path = tmp_path("rle8");
        write_compressed_bmp(
            &path,
            5,
            3,
            8,
            BMP_RLE_8,
            16,
            &[2, 1, 0, 0, 0, 2, 1, 0, 0, 3, 2, 3, 4, 0, 0, 0, 5, 6, 0, 1],
        );
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes(0).unwrap(),
            [6, 6, 6, 6, 6, 0, 2, 3, 4, 0, 1, 1, 0, 0, 0]
        );
        assert_eq!(
            reader.open_bytes_region(0, 1, 1, 3, 2).unwrap(),
            [2, 3, 4, 1, 0, 0]
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rle_crop_does_not_consume_commands_beyond_declared_size() {
        let path = tmp_path("rle_end");
        write_compressed_bmp(&path, 4, 1, 8, BMP_RLE_8, 4, &[2, 1]);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend([2, 3, 0, 1]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 0, 0, 2, 1).unwrap(), [1, 1]);
        assert!(reader.open_bytes(0).is_err());
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rle_crop_stops_after_window_and_replays_suffix_for_later_requests() {
        let path = tmp_path("rle_suffix");
        write_compressed_bmp(&path, 6, 1, 8, BMP_RLE_8, 4, &[2, 1, 2, 2, 2, 3, 0, 1]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 0, 0, 1, 1).unwrap(), [1]);
        let Some(BmpPixels::Indexed(raster)) = reader.pixels.as_mut() else {
            panic!("expected RLE raster")
        };
        assert_eq!(
            raster.input.stream_position().unwrap(),
            raster.checkpoints[0].2 + 2
        );
        assert_eq!(reader.open_bytes_region(0, 3, 0, 3, 1).unwrap(), [2, 3, 3]);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 1, 2, 2, 3, 3]);
        reader.close().unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rle_crop_resumes_after_vertical_delta_at_odd_nibble() {
        let path = tmp_path("rle_sparse");
        write_compressed_bmp(
            &path,
            10,
            66,
            4,
            BMP_RLE_4,
            16,
            &[0, 2, 2, 64, 5, 0xab, 0, 0, 0, 5, 0x12, 0x34, 0x50, 0, 0, 1],
        );
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 0, 3, 1).unwrap(), [2, 3, 4]);
        assert_eq!(
            reader.open_bytes_region(0, 3, 1, 4, 1).unwrap(),
            [11, 10, 11, 10]
        );
        assert_eq!(reader.open_bytes_region(0, 3, 2, 4, 1).unwrap(), [0; 4]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn early_rle_end_does_not_replay_populated_rows_for_blank_bands() {
        let path = tmp_path("early_rle_end");
        write_compressed_bmp(&path, 1 << 20, 32, 8, BMP_RLE_8, 4, &[4, 2, 4, 1, 0, 1]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 0, 0, 1, 1).unwrap(), [0]);
        assert_eq!(reader.open_bytes_region(0, 0, 31, 1, 1).unwrap(), [2]);
        assert_eq!(reader.open_bytes_region(0, 0, 30, 1, 1).unwrap(), [0]);
        let Some(BmpPixels::Indexed(rle)) = reader.pixels.as_mut() else {
            panic!()
        };
        assert_eq!(
            rle.input.stream_position().unwrap(),
            rle.checkpoints[0].2 + 2
        );
        assert_eq!(reader.open_bytes_region(0, 4, 31, 1, 1).unwrap(), [1]);
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wide_rle8_reverse_reads_resume_at_each_band() {
        let path = tmp_path("rle_reverse_bands");
        // Each decoded scanline fills one thumbnail band. Short rows
        // keep the input small while exercising the same decoder.
        write_compressed_bmp(
            &path,
            1 << 20,
            4,
            8,
            BMP_RLE_8,
            4,
            &[5, 1, 0, 0, 5, 2, 0, 0, 5, 3, 0, 0, 5, 0, 0, 1],
        );
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        for y in 0..4 {
            let expected = [0, 3, 2, 1][y as usize];
            assert_eq!(
                reader.open_bytes_region(0, 2, y, 4, 1).unwrap(),
                [expected, expected, expected, 0]
            );
        }
        let Some(BmpPixels::Indexed(rle)) = &reader.pixels else {
            panic!()
        };
        let start = rle.checkpoints[0].2;
        assert_eq!(
            rle.checkpoints,
            [
                (0, 0, start),
                (1, 0, start + 4),
                (2, 0, start + 8),
                (3, 0, start + 12)
            ]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn oversized_rle8_preview_samples_literal_and_encoded_indices() {
        let path = tmp_path("sparse_rle8_preview");
        // Pixel centres are at width / 256, 3 * width / 256, ...
        // Exercise both an oversized row and a legal row in a huge raster.
        for (blocks, height) in [(16384, 1), (8192, 5)] {
            let first = 255 * blocks;
            let width = first * 256;
            let mut commands = [0, 0].repeat(height / 2);
            commands.extend([255, 0].repeat(blocks));
            commands.extend([0, 3, 201, 202, 203, 0]);
            commands.extend([255, 0].repeat(2 * blocks - 1));
            commands.extend([255, 175, 0, 1]);
            write_compressed_bmp(
                &path,
                width as i32,
                height as i32,
                8,
                BMP_RLE_8,
                256,
                &commands,
            );
            let mut reader = BmpReader::new();
            reader.set_id(&path).unwrap();
            let mut expected = [0; 128];
            expected[..2].copy_from_slice(&[201, 175]);
            assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
            assert!(reader.open_thumb_bytes(1).is_err());
            assert_eq!(
                reader
                    .open_bytes_region(0, first as u32, height as u32 / 2, 3, 1)
                    .unwrap(),
                [201, 202, 203]
            );
            reader.close().unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rle4_thumbnail_samples_sparse_rows_without_expanding_them() {
        let path = tmp_path("sparse_rle_preview");
        write_compressed_bmp(&path, 1 << 30, 1, 4, BMP_RLE_4, 16, &[0, 1]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), [0; 128]);
        assert!(reader.open_thumb_bytes(1).is_err());
        assert!(reader.open_bytes(0).is_err());
        reader.close().unwrap();

        // The thumbnail samples odd X and odd top-down Y coordinates.
        // File rows 0 and 4 map to preview rows 3 and 1 respectively.
        write_compressed_bmp(
            &path,
            256,
            8,
            4,
            BMP_RLE_4,
            16,
            &[4, 0xab, 0, 2, 2, 4, 0, 5, 0x12, 0x34, 0x50, 0, 0, 1],
        );
        reader.set_id(&path).unwrap();
        let mut expected = [0; 128 * 4];
        expected[3 * 128..3 * 128 + 2].copy_from_slice(&[11, 11]);
        expected[128 + 3..128 + 5].copy_from_slice(&[2, 4]);
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), expected);
        assert_eq!(
            reader.open_bytes_region(0, 6, 3, 5, 1).unwrap(),
            [1, 2, 3, 4, 5]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rle4_byte_commands_high_nibbles_and_aligned_literals() {
        let path = tmp_path("rle4");
        write_compressed_bmp(
            &path,
            5,
            2,
            4,
            BMP_RLE_4,
            16,
            &[0, 5, 0x12, 0x34, 0x50, 0, 0, 0, 5, 0xab, 0, 1],
        );
        let (meta, buf) = load_bmp(&path).unwrap();
        assert!(meta.is_indexed);
        assert_eq!(meta.lookup_table.unwrap().red[10], 10);
        assert_eq!(buf, [10, 11, 10, 11, 10, 1, 2, 3, 4, 5]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), buf);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn packed_top_down_crops_preserve_bit_offset_and_padding() {
        let path = tmp_path("packed");
        write_raw_bmp(&path, 10, -2, 1, &[0x01, 0x80, 0, 0, 0x02, 0x40, 0, 0]);
        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 6, 0, 4, 2).unwrap(),
            [0, 1, 1, 0, 1, 0, 0, 1]
        );
        write_raw_bmp(&path, 3, -1, 4, &[0x12, 0x30, 0, 0]);
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 0, 2, 1).unwrap(), [2, 3]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn invalid_bitfields_and_rle_are_rejected() {
        let path = tmp_path("malformed");
        write_bmp(&path, 2, 1, 16, &[0xF800, 0x07E0, 0x001F], &[0, 0xF8]);
        assert!(load_bmp(&path).is_err());
        write_bmp(&path, 2, 1, 16, &[0xF800, 0x07E0, 0x003F], &[0; 4]);
        assert!(load_bmp(&path).is_err());
        for command in [&[3, 1][..], &[0, 2, 3, 0], &[0, 3, 1]] {
            write_compressed_bmp(&path, 2, 1, 8, BMP_RLE_8, 4, command);
            assert!(load_bmp(&path).is_err());
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn rgb_metadata_region_and_ome_basics_match_java_layout() {
        let path = tmp_path("rgb_region_ome");
        write_raw_bmp(
            &path,
            2,
            2,
            24,
            &[
                10, 20, 30, 40, 50, 60, 0, 0, // bottom row in BGR + padding
                70, 80, 90, 100, 110, 120, 0, 0, // top row in BGR + padding
            ],
        );

        let mut reader = BmpReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.image_count, 1);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCTZ);
        assert!(meta.is_rgb);
        assert!(meta.is_interleaved);
        assert!(!meta.is_indexed);

        assert_eq!(
            reader.open_bytes(0).unwrap(),
            vec![90, 80, 70, 120, 110, 100, 30, 20, 10, 60, 50, 40]
        );
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            vec![120, 110, 100, 60, 50, 40]
        );

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 1);
        assert_eq!(
            ome.images[0].name.as_deref(),
            path.file_name().and_then(|n| n.to_str())
        );
        assert_eq!(ome.images[0].channels.len(), 1);
        assert_eq!(ome.images[0].channels[0].samples_per_pixel, 3);
        assert_eq!(ome.images[0].planes.len(), 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_second_set_id_clears_previous_pixels() {
        let good = tmp_path("good");
        let bad = tmp_path("bad");
        write_raw_bmp(&good, 1, 1, 24, &[30, 20, 10, 0]);
        std::fs::write(&bad, b"not a bmp").unwrap();

        let mut reader = BmpReader::new();
        reader.set_id(&good).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![10, 20, 30]);

        assert!(reader.set_id(&bad).is_err());
        assert_eq!(reader.series_count(), 0);
        assert!(matches!(
            reader.set_series(0),
            Err(BioFormatsError::SeriesOutOfRange(0))
        ));
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::NotInitialized)
        ));

        std::fs::remove_file(good).ok();
        std::fs::remove_file(bad).ok();
    }

    #[test]
    fn close_clears_series_state() {
        let path = tmp_path("close_state");
        write_raw_bmp(&path, 1, 1, 24, &[30, 20, 10, 0]);

        let mut reader = BmpReader::new();
        assert_eq!(reader.series_count(), 0);
        assert!(matches!(
            reader.set_series(0),
            Err(BioFormatsError::SeriesOutOfRange(0))
        ));

        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        reader.set_series(0).unwrap();

        reader.close().unwrap();
        assert_eq!(reader.series_count(), 0);
        assert!(matches!(
            reader.set_series(0),
            Err(BioFormatsError::SeriesOutOfRange(0))
        ));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn detection_and_uninitialized_region_fail_cleanly() {
        let reader = BmpReader::new();
        assert!(reader.is_this_type_by_name(Path::new("sample.BMP")));
        assert!(!reader.is_this_type_by_name(Path::new("sample.bmp.txt")));
        assert!(reader.is_this_type_by_bytes(b"BMshort"));
        assert!(!reader.is_this_type_by_bytes(b"B"));
        assert!(!reader.is_this_type_by_bytes(b"not a bmp"));

        let mut reader = BmpReader::new();
        assert!(matches!(
            reader.open_bytes_region(0, 0, 0, 1, 1),
            Err(BioFormatsError::NotInitialized)
        ));
    }
}
