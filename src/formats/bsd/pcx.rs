//! PCX format reader.
//!
//! PCX is a raster image format originally developed for PC Paintbrush, also
//! used by Zeiss' LSM Image Browser. Ported from the upstream Java PCXReader:
//! channels are stored planar (channel-separated, not interleaved) and a
//! version-5 256-entry palette/LUT is read for single-plane images.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, LookupTable};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;

pub struct PcxReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixels: Option<PcxRaster>,
}

impl PcxReader {
    pub fn new() -> Self {
        PcxReader {
            path: None,
            meta: None,
            pixels: None,
        }
    }
}

impl Default for PcxReader {
    fn default() -> Self {
        Self::new()
    }
}

struct PcxRaster {
    reader: BufReader<File>,
    bits: usize,
    planes: usize,
    bytes_per_line: usize,
    // Empty for uncompressed images, whose rows have a fixed stride.
    offsets: Vec<u64>,
}

// A compressed scanline contains one padded byte range per plane.
// The destination concatenates only the requested bytes of each range.
struct RunWindow<'a> {
    bytes: &'a mut [u8],
    first: usize,
    width: usize,
    gap: usize,
}

/// Runs may cross color planes, but cannot extend into the next scanline.
/// Pass no destination to index a scanline without expanding the pixels.
fn read_run_row(
    reader: &mut BufReader<File>,
    stride: usize,
    mut dest: Option<RunWindow<'_>>,
) -> Result<u64> {
    let mut written = 0;
    let mut write_span = |start: usize, n: usize, src: &[u8]| {
        let Some(window) = &mut dest else { return };
        let end = start + n;
        if window.bytes.len() == stride {
            if src.len() == 1 {
                window.bytes[start..end].fill(src[0]);
            } else {
                window.bytes[start..end].copy_from_slice(src);
            }
            return;
        }
        // A run or a literal span may intersect several cropped planes.
        while written < window.bytes.len() && end > window.first {
            let from = start.max(window.first);
            let stop = end.min(window.first + window.width);
            let out = &mut window.bytes[written..written + stop - from];
            if src.len() == 1 {
                out.fill(src[0]);
            } else {
                out.copy_from_slice(&src[from - start..stop - start]);
            }
            written += out.len();
            if stop < window.first + window.width {
                break;
            }
            window.first = stop + window.gap;
        }
    };
    let mut pos = 0;
    let mut consumed = 0;
    while pos < stride {
        // A literal span needs neither per-byte I/O nor one fill per pixel.
        let buf = reader.fill_buf()?;
        let available = &buf[..buf.len().min(stride - pos)];
        let literal = available
            .iter()
            .position(|&b| b >= 0xc0)
            .unwrap_or(available.len());
        if literal > 0 {
            write_span(pos, literal, &available[..literal]);
            reader.consume(literal);
            pos += literal;
            consumed += literal as u64;
            continue;
        }
        let mut pair = [0; 2];
        reader.read_exact(&mut pair)?;
        let count = (pair[0] & 0x3f) as usize;
        consumed += 2;
        if count > stride - pos {
            return Err(BioFormatsError::InvalidData(
                "PCX: invalid scanline run".into(),
            ));
        }
        // Java and Pillow consume an empty run without producing a byte.
        if count == 0 {
            continue;
        }
        write_span(pos, count, &pair[1..]);
        pos += count;
    }
    Ok(consumed)
}

fn load_pcx(path: &Path) -> Result<(ImageMetadata, PcxRaster)> {
    let mut f = File::open(path).map_err(BioFormatsError::Io)?;
    let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();

    let mut header = [0u8; 128];
    f.read_exact(&mut header)?;
    if header[0] != 0x0A {
        return Err(BioFormatsError::InvalidData(
            "PCX: invalid manufacturer byte".into(),
        ));
    }
    let version = header[1];
    let encoding = header[2];
    let bits = header[3] as usize;
    let word = |off: usize| u16::from_le_bytes([header[off], header[off + 1]]) as usize;
    let planes = header[65] as usize;
    let bytes_per_line = word(66);
    let palette_type = word(68);
    if word(8) < word(4) || word(10) < word(6) || planes == 0 || bytes_per_line == 0 {
        return Err(BioFormatsError::InvalidData(
            "PCX: invalid dimensions / plane count".into(),
        ));
    }
    if encoding > 1
        || !matches!(bits, 1 | 2 | 4 | 8)
        || planes > 4
        || (bits < 8 && planes * bits > 4)
    {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "PCX: unsupported encoding {encoding}, {planes} planes at {bits} bits"
        )));
    }

    // PCX coordinates are unsigned and inclusive, including one-pixel axes.
    let width = word(8) - word(4) + 1;
    let height = word(10) - word(6) + 1;
    if bytes_per_line < (width * bits).div_ceil(8) {
        return Err(BioFormatsError::InvalidData(
            "PCX: bytes-per-line is shorter than image width".into(),
        ));
    }
    let size_x = width as u32;
    let size_y = height as u32;
    let n_color_planes = if bits == 8 { planes } else { 1 };
    let stride = bytes_per_line * planes;
    let total = stride as u64 * height as u64;
    let min_bytes = if encoding == 0 {
        total
    } else {
        // Each run stores at most 63 samples in two bytes and cannot
        // cross the scanline boundary. A lone trailing literal costs one.
        (stride / 63 * 2 + (stride % 63).min(2)) as u64 * height as u64
    };
    if min_bytes > file_len - 128 {
        return Err(BioFormatsError::InvalidData(
            "PCX: truncated pixel data".into(),
        ));
    }
    // When a raw plane row spans a full buffer, a narrow crop discards
    // all read-ahead on every seek. Use direct reads for these rows while
    // keeping buffering for RLE and short rows that fit together.
    const BUFFER_SIZE: usize = 8192;
    let capacity = if encoding == 0 && bytes_per_line >= BUFFER_SIZE {
        0
    } else {
        BUFFER_SIZE
    };
    let mut reader = BufReader::with_capacity(capacity, f);
    let mut offsets = Vec::new();
    let mut raster_end = 128 + total;
    if encoding == 1 {
        offsets.push(128);
        // Every encoded byte costs at most two bytes. If a candidate
        // palette cannot overlap any valid stream, locate it directly.
        // Otherwise resolve ambiguous marker bytes by indexing the raster.
        raster_end = 128 + 2 * total;
        if version == 5
            && bits == 8
            && planes == 1
            && file_len - 128 >= min_bytes + 768
            && file_len <= raster_end + 768
        {
            let mut start = 128;
            for _ in 0..height {
                start += read_run_row(&mut reader, stride, None)?;
                offsets.push(start);
            }
            raster_end = start;
        }
    }

    // A long greyscale raster is not necessarily followed by a palette.
    // Only inspect bytes left after decoding; tolerate older markerless LUTs.
    let mut palette = [0u8; 768];
    let colors = if bits < 8 {
        let n = 1usize << (bits * planes);
        palette[..3 * n].copy_from_slice(&header[16..16 + 3 * n]);
        // Older monochrome writers leave the header palette unset.
        if n == 2 && palette[..6] == [0; 6] {
            palette[3..6].fill(255);
        }
        n
    } else if version == 5 && planes == 1 {
        let remaining = file_len.saturating_sub(raster_end);
        let marked = if remaining >= 769 {
            // The version-5 palette is anchored to EOF. Some encoders
            // leave fill bytes between the last scanline and the marker.
            reader.seek(SeekFrom::Start(file_len - 769))?;
            let mut marker = [0];
            reader.read_exact(&mut marker)?;
            marker[0] == 12
        } else {
            false
        };
        if remaining == 768 || marked {
            if !marked {
                reader.seek(SeekFrom::Start(file_len - 768))?;
            }
            reader.read_exact(&mut palette)?;
            256
        } else {
            0
        }
    } else {
        0
    };
    let lookup_table = (colors > 0).then(|| {
        let channel = |c: usize| (0..colors).map(|i| palette[3 * i + c] as u16).collect();
        LookupTable {
            red: channel(0),
            green: channel(1),
            blue: channel(2),
        }
    });
    let is_indexed = lookup_table.is_some();

    let is_rgb = n_color_planes > 1;
    let mut series_metadata = HashMap::new();
    series_metadata.insert(
        "Palette type".to_string(),
        crate::common::metadata::MetadataValue::Int(palette_type as i64),
    );

    let meta = ImageMetadata {
        size_x,
        size_y,
        size_z: 1,
        size_c: n_color_planes as u32,
        size_t: 1,
        pixel_type: PixelType::Uint8,
        bits_per_pixel: 8,
        image_count: 1,
        dimension_order: DimensionOrder::XYCZT,
        is_rgb,
        is_interleaved: false,
        is_indexed,
        is_little_endian: true,
        resolution_count: 1,
        thumbnail: false,
        false_color: true,
        series_metadata,
        lookup_table,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    };

    Ok((
        meta,
        PcxRaster {
            reader,
            bits,
            planes,
            bytes_per_line,
            offsets,
        },
    ))
}

impl FormatReader for PcxReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("pcx"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.is_empty() {
            return false;
        }
        header[0] == 0x0A
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let (meta, pixels) = load_pcx(path)?;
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
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        crate::common::region::validate_region("PCX", meta.size_x, meta.size_y, x, y, w, h)?;
        let raster = self
            .pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
        let stride = raster.planes * raster.bytes_per_line;
        let bits = raster.bits;
        let raw = raster.offsets.is_empty();
        let byte_x = x * bits / 8;
        if raw {
            let start = 128 + y as u64 * stride as u64 + byte_x as u64;
            raster.reader.seek(SeekFrom::Start(start))?;
        } else {
            // Start at the closest indexed scanline. If we have to advance
            // to a new one, keep the already buffered data for the crop.
            let indexed = y.min(raster.offsets.len() - 1);
            let mut offset = raster.offsets[indexed];
            raster.reader.seek(SeekFrom::Start(offset))?;
            for _ in indexed..y {
                offset += read_run_row(&mut raster.reader, stride, None)?;
                raster.offsets.push(offset);
            }
        }
        let len = w
            .checked_mul(h)
            .and_then(|v| v.checked_mul(meta.size_c as usize))
            .ok_or_else(|| {
                BioFormatsError::InvalidData("PCX: image byte count overflows".into())
            })?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| BioFormatsError::InvalidData("PCX: region too large".into()))?;
        out.resize(len, 0u8);
        if bits == 8 && w == stride {
            if raw {
                raster.reader.read_exact(&mut out)?;
            } else {
                for (i, dst) in out.chunks_exact_mut(w).enumerate() {
                    let window = RunWindow {
                        bytes: dst,
                        first: 0,
                        width: stride,
                        gap: 0,
                    };
                    let consumed = read_run_row(&mut raster.reader, stride, Some(window))?;
                    if y + i + 1 == raster.offsets.len() {
                        raster.offsets.push(raster.offsets[y + i] + consumed);
                    }
                }
            }
            return Ok(out);
        }
        let bit_x = x * bits - byte_x * 8;
        let plane_bytes = (bit_x + w * bits).div_ceil(8);
        let mut row = if raw && bits == 8 {
            Vec::new()
        } else {
            vec![0; plane_bytes * raster.planes]
        };
        for i in 0..h {
            if raw {
                // A fixed stride lets packed and byte-aligned crops skip the
                // same gap between successive planes, including row padding.
                let gap = (raster.bytes_per_line - plane_bytes) as i64;
                for c in 0..raster.planes {
                    if gap > 0 && (i != 0 || c != 0) {
                        raster.reader.seek_relative(gap)?;
                    }
                    if bits == 8 {
                        let dst = (c * h + i) * w;
                        raster.reader.read_exact(&mut out[dst..dst + w])?;
                    } else {
                        raster
                            .reader
                            .read_exact(&mut row[c * plane_bytes..(c + 1) * plane_bytes])?;
                    }
                }
                if bits == 8 {
                    continue;
                }
            } else {
                let window = RunWindow {
                    bytes: &mut row,
                    first: byte_x,
                    width: plane_bytes,
                    gap: raster.bytes_per_line - plane_bytes,
                };
                let consumed = read_run_row(&mut raster.reader, stride, Some(window))?;
                if y + i + 1 == raster.offsets.len() {
                    raster.offsets.push(raster.offsets[y + i] + consumed);
                }
            }
            for (c, src) in row.chunks_exact(plane_bytes).enumerate() {
                if bits == 8 {
                    let dst = (c * h + i) * w;
                    out[dst..dst + w].copy_from_slice(src);
                } else {
                    // Packed pixels are MSB first. Plane zero holds the low bits.
                    for (col, v) in out[i * w..(i + 1) * w].iter_mut().enumerate() {
                        let bit = bit_x + col * bits;
                        let shift = 8 - bits - bit % 8;
                        *v |= ((src[bit / 8] >> shift) & ((1 << bits) - 1)) << (bits * c);
                    }
                }
            }
        }
        Ok(out)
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
        let packed = self.pixels.as_ref().is_some_and(|p| p.bits < 8);
        crate::common::thumbnail::region_thumbnail_with_packing(self, plane_index, packed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(width: u16, height: u16, bits: u8, planes: u8, bpl: u16) -> Vec<u8> {
        let mut bytes = vec![0; 128];
        bytes[..4].copy_from_slice(&[10, 5, 1, bits]);
        bytes[8..10].copy_from_slice(&(width - 1).to_le_bytes());
        bytes[10..12].copy_from_slice(&(height - 1).to_le_bytes());
        bytes[65] = planes;
        bytes[66..68].copy_from_slice(&bpl.to_le_bytes());
        bytes
    }
    fn open(name: &str, bytes: Vec<u8>) -> PcxReader {
        let path = std::env::temp_dir().join(format!("bf_pcx_{}_{}.pcx", std::process::id(), name));
        std::fs::write(&path, bytes).unwrap();
        let mut reader = PcxReader::new();
        reader.set_id(&path).unwrap();
        std::fs::remove_file(path).ok();
        reader
    }

    #[test]
    fn ome_basename_clears_after_unsuccessful_reopen() {
        let mut bytes = header(2, 1, 8, 1, 2);
        bytes.extend([1, 2]);
        let mut reader = open("name", bytes);
        assert_eq!(
            reader.ome_metadata().unwrap().images[0].name,
            Some(format!("bf_pcx_{}_name.pcx", std::process::id()))
        );
        let invalid = tempfile::NamedTempFile::new().unwrap();
        assert!(reader.set_id(invalid.path()).is_err());
        assert!(reader.ome_metadata().is_none());
        assert_eq!(reader.series_count(), 0);
        assert!(reader.open_bytes(0).is_err());
    }

    #[test]
    fn padded_rgb_run_can_span_planes_and_crop_includes_last_pixel() {
        let mut bytes = header(3, 2, 8, 3, 4);
        bytes.extend([0xcc, 200, 1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0]);
        let mut reader = open("rgb", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 2, 0, 1, 2).unwrap(),
            [200, 3, 200, 6, 200, 9]
        );
        assert!(reader.open_bytes_region(0, 0, 0, 0, 1).is_err());
    }

    #[test]
    fn compressed_window_clips_runs_and_literals_across_packed_planes() {
        let mut bytes = header(20, 2, 1, 2, 4);
        bytes.extend([0xc8, 255, 0, 1, 0x80, 0, 0, 1, 0x40, 0]);
        let mut reader = open("packed_window", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 15, 0, 3, 2).unwrap(),
            [3, 3, 3, 3, 1, 2]
        );
        assert_eq!(reader.open_bytes_region(0, 17, 1, 2, 1).unwrap(), [2, 0]);
    }

    #[test]
    fn compressed_window_validates_skipped_suffix_before_indexing() {
        let mut bytes = header(8, 1, 8, 1, 8);
        bytes.extend([0xc4, 2, 0xc5, 3]);
        let mut reader = open("invalid_suffix", bytes);
        assert!(reader.open_bytes_region(0, 0, 0, 1, 1).is_err());
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128]);
    }

    #[test]
    fn compressed_rgb_extends_scanline_index_on_demand() {
        let mut bytes = header(2, 4, 8, 3, 2);
        bytes.extend([1, 2, 3, 4, 5, 6, 0xc6, 7, 0xc6, 8, 9, 10, 11, 12, 13, 14]);
        let mut reader = open("lazy_index", bytes);
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 1).unwrap(), [7, 7, 7]);
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128, 134, 136]);
        assert_eq!(
            reader.open_bytes_region(0, 0, 3, 1, 1).unwrap(),
            [9, 11, 13]
        );
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [2, 7, 4, 7, 6, 7]
        );
    }

    #[test]
    fn empty_runs_are_consumed_without_output() {
        let mut bytes = header(4, 2, 8, 1, 4);
        bytes.extend([0xc0, 9, 0xc2, 1, 0xc0, 7, 2, 3, 4, 0xc0, 0, 0xc3, 5]);
        let mut reader = open("empty_runs", bytes);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 1, 2, 3, 4, 5, 5, 5]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [5, 5]);
    }

    #[test]
    fn failed_run_does_not_poison_indexed_or_earlier_scanlines() {
        let mut bytes = header(2, 3, 8, 3, 2);
        bytes.extend([0xc6, 1, 0xc6, 2, 0xc7, 3]);
        let mut reader = open("bad_last_run", bytes);
        assert!(reader.open_bytes_region(0, 0, 2, 1, 1).is_err());
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128, 130, 132]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            [1, 2, 1, 2, 1, 2]
        );
        assert!(reader.open_bytes(0).is_err());
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128, 130, 132]);
    }

    #[test]
    fn packed_planes_use_header_palette_and_msb_first_pixels() {
        let mut bytes = header(4, 1, 1, 2, 2);
        bytes[1] = 3;
        bytes[16 + 3 * 3] = 125;
        bytes.extend([0x50, 0, 0x30, 0]);
        let mut reader = open("packed", bytes);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 1, 2, 3]);
        assert_eq!(reader.metadata().lookup_table.as_ref().unwrap().red[3], 125);
    }

    #[test]
    fn raw_high_bytes_are_literal_and_large_raster_is_not_a_lut() {
        let mut bytes = header(32, 32, 8, 1, 32);
        bytes[2] = 0;
        bytes.extend([0xc3; 1024]);
        let mut reader = open("raw", bytes);
        assert!(!reader.metadata().is_indexed);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0xc3; 1024]);
    }

    #[test]
    fn packed_monochrome_crop_uses_source_bit_and_row_offsets() {
        let mut bytes = header(10, 2, 1, 1, 2);
        bytes.extend([0xc2, 0, 0x01, 0xc1, 0xc0]);
        let mut reader = open("mono", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 6, 1, 4, 1).unwrap(),
            [0, 1, 1, 1]
        );
        assert_eq!(reader.open_bytes_region(0, 6, 0, 4, 1).unwrap(), [0; 4]);
        assert_eq!(
            reader.metadata().lookup_table.as_ref().unwrap().green,
            [0, 255]
        );
    }

    #[test]
    fn monochrome_thumbnails_preserve_palette_indices_at_both_sizes() {
        let mut bytes = header(8, 1, 1, 1, 2);
        bytes.extend([0x55, 0]);
        let mut small = open("mono_thumb", bytes);
        assert_eq!(small.open_thumb_bytes(0).unwrap(), [0, 1, 0, 1, 0, 1, 0, 1]);

        let mut bytes = header(256, 1, 1, 1, 32);
        // Every second bit alternates at the centers of the 128 output pixels.
        bytes.extend([0xe0, 0x11]);
        let mut wide = open("wide_mono_thumb", bytes);
        assert_eq!(wide.open_thumb_bytes(0).unwrap(), [0, 1].repeat(64));
    }

    #[test]
    fn raw_rgb_crop_seeks_across_padding_and_planes() {
        let mut bytes = header(3, 2, 8, 3, 4);
        bytes[2] = 0;
        bytes.extend(0..24);
        let mut reader = open("rawrgb", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            [1, 2, 13, 14, 5, 6, 17, 18, 9, 10, 21, 22]
        );
    }

    #[test]
    fn narrow_raw_crop_does_not_read_a_buffer_per_wide_plane_row() {
        let width = 16384;
        let mut bytes = header(width, 2, 8, 3, width);
        bytes[2] = 0;
        for value in 1..=6 {
            bytes.extend(std::iter::repeat_n(value, width as usize));
        }
        let mut reader = open("wide_raw", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 3, 0, 1, 2).unwrap(),
            [1, 4, 2, 5, 3, 6]
        );
        let file = reader.pixels.as_mut().unwrap().reader.get_mut();
        assert_eq!(
            file.stream_position().unwrap(),
            128 + 5 * u64::from(width) + 4
        );
        assert_eq!(reader.open_bytes_region(0, 8, 0, 1, 1).unwrap(), [1, 2, 3]);
    }

    #[test]
    fn raw_packed_multiplane_crop_skips_leading_bytes_and_padding() {
        let mut bytes = header(20, 2, 1, 2, 4);
        bytes[2] = 0;
        bytes.extend([0, 1, 0x80, 0, 0, 0, 0xc0, 0, 0, 1, 0x40, 0, 0, 1, 0x80, 0]);
        let mut reader = open("rawpacked", bytes);
        assert_eq!(
            reader.open_bytes_region(0, 15, 0, 3, 2).unwrap(),
            [1, 3, 2, 3, 2, 1]
        );
    }

    #[test]
    fn marked_palette_beyond_maximum_encoded_length_keeps_lazy_index() {
        let mut bytes = header(2, 2, 8, 1, 2);
        bytes.extend([0xc1, 255, 0xc1, 200, 0xc1, 254, 0xc1, 220, 12]);
        bytes.extend([11, 22, 33].repeat(256));
        let mut reader = open("lazy_palette", bytes);
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128]);
        assert_eq!(
            reader.metadata().lookup_table.as_ref().unwrap().green[0],
            22
        );
        assert_eq!(reader.open_bytes(0).unwrap(), [255, 200, 254, 220]);
        assert_eq!(reader.pixels.as_ref().unwrap().offsets, [128, 132, 136]);
    }

    #[test]
    fn markerless_raw_palette_is_read_after_raster() {
        let mut bytes = header(2, 1, 8, 1, 2);
        bytes[2] = 0;
        bytes.extend([0, 1]);
        bytes.extend([11, 22, 33].repeat(256));
        let mut reader = open("markerless", bytes);
        assert_eq!(reader.metadata().lookup_table.as_ref().unwrap().red[0], 11);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 1]);
    }

    #[test]
    fn marked_palette_follows_one_pixel_raster() {
        let mut bytes = header(1, 1, 8, 1, 2);
        bytes.extend([1, 0, 0, 0, 12]);
        bytes.extend([1, 2, 3].repeat(256));
        let mut reader = open("lut", bytes);
        assert_eq!(reader.open_bytes(0).unwrap(), [1]);
        assert_eq!(reader.metadata().lookup_table.as_ref().unwrap().blue[1], 3);
    }
}
