//! Khoros VIFF / XV (Visualization Image File Format) reader.
//!
//! Ported from the Java `KhorosReader` ("Khoros XV"). Magic: 16-bit value
//! `0xAB01` (first byte `0xAB`). Java registers the reader for `.xv`.
//!
//! The 1024-byte header is parsed per `KhorosReader.initFile`: a `dependency`
//! word selects byte order, the comment block is skipped, dimensions and the
//! `imageCount`/`sizeC`/pixel-type fields are read, and an optional colour
//! lookup table is parsed. Multiple bands are exposed as Z planes
//! (`sizeZ = imageCount`).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, LookupTable, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

fn read_i32(buf: &[u8], offset: usize, little: bool) -> i32 {
    let b = [
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ];
    if little {
        i32::from_le_bytes(b)
    } else {
        i32::from_be_bytes(b)
    }
}

struct ViffParsed {
    meta: ImageMetadata,
    offset: u64,
}

fn parse_khoros(f: &mut std::fs::File, file_len: u64) -> Result<ViffParsed> {
    // Java reads the fixed 1024-byte header (and the LUT, when present)
    // through a RandomAccessInputStream; never buffer the pixel payload.
    let mut data = vec![0u8; file_len.min(1024) as usize];
    f.read_exact(&mut data).map_err(BioFormatsError::Io)?;
    if data.len() < 584 {
        return Err(BioFormatsError::Format(
            "VIFF/Khoros header too short".into(),
        ));
    }

    // Java does `skipBytes(4); order(true); dependency = readInt()`: the
    // dependency word itself is always read little-endian, and then selects the
    // byte order for the remaining header fields.
    let dependency = read_i32(&data, 4, true);

    // Comment block: readString(512) at pos 8..520.
    let comment = String::from_utf8_lossy(&data[8..520])
        .trim_end_matches('\0')
        .to_string();

    // Remaining reads use little-endian iff dependency is 4 or 8.
    let little = dependency == 4 || dependency == 8;

    let size_x = positive_i32_dim(read_i32(&data, 520, little), "width")?;
    let size_y = positive_i32_dim(read_i32(&data, 524, little), "height")?;
    // skipBytes(28) -> pos 556
    let image_count = match read_i32(&data, 556, little) {
        0 => 1,
        value => positive_i32_dim(value, "image count")?,
    };
    let header_size_c = read_i32(&data, 560, little);

    let type_code = read_i32(&data, 564, little);
    let pixel_type = match type_code {
        0 => PixelType::Int8,
        1 => PixelType::Uint8,
        2 => PixelType::Uint16,
        4 => PixelType::Int32,
        5 => PixelType::Float32,
        9 => PixelType::Float64,
        other => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Khoros/VIFF unsupported pixel type: {other}"
            )))
        }
    };

    // read lookup table: skipBytes(12) -> pos 580; c = readInt() at 580.
    let lut_c = read_i32(&data, 580, little);
    let mut lookup_table = None;
    let final_size_c_from_header: u32;
    let offset: u64;

    if lut_c > 1 {
        let size_c = lut_c as u32;
        // n = readInt() at 584.
        if data.len() < 588 {
            return Err(BioFormatsError::Format(
                "VIFF/Khoros header too short for LUT".into(),
            ));
        }
        let n = read_i32(&data, 584, little);
        if n < 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "VIFF/Khoros LUT has negative entry count".into(),
            ));
        }
        let n = n as usize;
        // skipBytes(436): pos 588 -> 1024. LUT bytes start at 1024.
        let lut_start = 1024usize;
        let lut_bytes = (lut_c as usize)
            .checked_mul(n)
            .ok_or_else(|| BioFormatsError::Format("VIFF/Khoros LUT size overflow".into()))?;
        let lut_end = lut_start
            .checked_add(lut_bytes)
            .ok_or_else(|| BioFormatsError::Format("VIFF/Khoros LUT size overflow".into()))?;
        if lut_end as u64 > file_len || data.len() < lut_start {
            return Err(BioFormatsError::Format(
                "VIFF/Khoros LUT extends past end of file".into(),
            ));
        }
        data.resize(lut_end, 0);
        f.read_exact(&mut data[lut_start..])
            .map_err(BioFormatsError::Io)?;
        // lut[c][n]: build an RGB LookupTable from the first three bands when
        // available (n entries per band). Java exposes it as a c x n table; we
        // map bands 0/1/2 to R/G/B for the common 3-band palette case.
        if lut_c >= 3 && n > 0 {
            let mut red = vec![0u16; n];
            let mut green = vec![0u16; n];
            let mut blue = vec![0u16; n];
            for j in 0..n {
                red[j] = data[lut_start + j] as u16;
                green[j] = data[lut_start + n + j] as u16;
                blue[j] = data[lut_start + 2 * n + j] as u16;
            }
            lookup_table = Some(LookupTable { red, green, blue });
        } else if n > 0 {
            // Single-band palette: replicate across RGB.
            let mut chan = vec![0u16; n];
            for j in 0..n {
                chan[j] = data[lut_start + j] as u16;
            }
            lookup_table = Some(LookupTable {
                red: chan.clone(),
                green: chan.clone(),
                blue: chan,
            });
        } else {
            lookup_table = Some(LookupTable {
                red: Vec::new(),
                green: Vec::new(),
                blue: Vec::new(),
            });
        }
        offset = lut_end as u64;
        final_size_c_from_header = size_c;
    } else {
        // skipBytes(440): pos 584 -> 1024.
        final_size_c_from_header = positive_i32_dim(header_size_c, "channel count")?;
        offset = 1024;
    }

    let is_indexed = lookup_table.is_some();
    let mut final_size_c = final_size_c_from_header;
    let mut is_rgb = final_size_c_from_header > 1;
    if is_indexed {
        final_size_c = 1;
        is_rgb = false;
    }

    let mut series_metadata = HashMap::new();
    if !comment.is_empty() {
        series_metadata.insert("Comment".into(), MetadataValue::String(comment));
    }

    let bps = pixel_type.bytes_per_sample();
    let meta = ImageMetadata {
        size_x,
        size_y,
        size_z: image_count,
        size_c: final_size_c,
        size_t: 1,
        pixel_type,
        bits_per_pixel: (bps * 8) as u16,
        image_count,
        dimension_order: DimensionOrder::XYCZT,
        is_rgb,
        is_interleaved: false,
        is_indexed,
        is_little_endian: little,
        resolution_count: 1,
        thumbnail: false,
        false_color: false,
        series_metadata,
        lookup_table,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    };

    validate_viff_payload(file_len, offset, &meta)?;

    Ok(ViffParsed { meta, offset })
}

fn positive_i32_dim(value: i32, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "VIFF/Khoros header has non-positive {label}"
        )));
    }
    Ok(value as u32)
}

fn validate_viff_payload(file_len: u64, data_offset: u64, meta: &ImageMetadata) -> Result<()> {
    let plane_bytes = (meta.size_x as u64)
        .checked_mul(meta.size_y as u64)
        .and_then(|px| px.checked_mul(meta.size_c as u64))
        .and_then(|samples| samples.checked_mul(meta.pixel_type.bytes_per_sample() as u64))
        .ok_or_else(|| BioFormatsError::Format("VIFF/Khoros payload size overflows".into()))?;
    let required_len = data_offset
        .checked_add(
            plane_bytes
                .checked_mul(meta.image_count as u64)
                .ok_or_else(|| {
                    BioFormatsError::Format("VIFF/Khoros payload size overflows".into())
                })?,
        )
        .ok_or_else(|| BioFormatsError::Format("VIFF/Khoros payload size overflows".into()))?;
    if file_len < required_len {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "VIFF/Khoros pixel payload is shorter than declared ({file_len} < {required_len})"
        )));
    }
    Ok(())
}

pub struct KhorosReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
}

impl KhorosReader {
    pub fn new() -> Self {
        KhorosReader {
            path: None,
            meta: None,
            data_offset: 1024,
        }
    }
}

impl Default for KhorosReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for KhorosReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("xv"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // KHOROS_MAGIC_BYTES = 0xab01 (big-endian short).
        header.len() >= 2 && header[0] == 0xAB && header[1] == 0x01
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 1024;
        let mut f = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
        let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();
        let parsed = parse_khoros(&mut f, file_len)?;
        self.path = Some(path.to_path_buf());
        self.data_offset = parsed.offset;
        self.meta = Some(parsed.meta);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 1024;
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
        let (w, h) = (meta.size_x, meta.size_y);
        self.open_bytes_region(plane_index, 0, 0, w, h)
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
        validate_region("VIFF", meta.size_x, meta.size_y, x, y, w, h)?;
        // Java: in.seek(offset + no * planeSize); readPlane(in, x, y, w, h, buf)
        // -- planar (non-interleaved) channels, only the window's rows are read.
        let bps = meta.pixel_type.bytes_per_sample() as u64;
        let channels = meta.size_c as u64;
        let row = u64::from(meta.size_x) * bps;
        let channel_plane = row * u64::from(meta.size_y);
        let plane_start = self.data_offset + u64::from(plane_index) * channel_plane * channels;
        let out_row = (w as u64 * bps) as usize;
        let out_plane = out_row * h as usize;
        let mut out = vec![0u8; out_plane * channels as usize];
        if out.is_empty() {
            return Ok(out);
        }
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let mut f = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
        for (c, dst) in out.chunks_exact_mut(out_plane).enumerate() {
            let start = plane_start
                + c as u64 * channel_plane
                + u64::from(y) * row
                + u64::from(x) * bps;
            crate::common::io::read_raw_rows(&mut f, start, row, out_row, dst)?;
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let tw = meta.size_x.min(256);
        let th = meta.size_y.min(256);
        let tx = (meta.size_x - tw) / 2;
        let ty = (meta.size_y - th) / 2;
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_detection_matches_java_xv_suffix_only() {
        let reader = KhorosReader::new();
        assert!(reader.is_this_type_by_name(Path::new("image.XV")));
        assert!(!reader.is_this_type_by_name(Path::new("image.viff")));
        assert!(!reader.is_this_type_by_name(Path::new("image.xv.txt")));
    }

    #[test]
    fn set_id_reads_header_only_not_whole_payload() {
        // 8 GiB sparse payload: buffering the whole file (as the old
        // std::fs::read did) would allocate the full pixel payload.
        let path = std::env::temp_dir().join(format!(
            "bioformats_khoros_sparse_{}.xv",
            std::process::id()
        ));
        let mut header = vec![0u8; 1024];
        header[..2].copy_from_slice(&[0xab, 0x01]);
        let be = |b: &mut Vec<u8>, off: usize, v: i32| {
            b[off..off + 4].copy_from_slice(&v.to_be_bytes())
        };
        be(&mut header, 520, 65536);
        be(&mut header, 524, 32768);
        be(&mut header, 556, 4);
        be(&mut header, 560, 1);
        be(&mut header, 564, 1);
        std::fs::write(&path, &header).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(1024 + 65536u64 * 32768 * 4).unwrap();
        drop(f);

        let mut reader = KhorosReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 4);
        assert_eq!(reader.open_bytes_region(3, 0, 0, 2, 1).unwrap(), vec![0, 0]);
        let _ = std::fs::remove_file(path);
    }
}
