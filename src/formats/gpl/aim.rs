//! Scanco AIM micro-CT format reader.
//!
//! Supports ISQ (.isq) and AIM (.aim) files from Scanco Medical micro-CT scanners.
//! ISQ files have magic "CTDATA-HEADER_V1" and a 512-byte header.
//! AIM files use extension-only detection.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::date_tools;
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::{crop_full_plane, validate_region};

pub struct AimReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
    acquisition_date: Option<String>,
    physical_sizes: [Option<f64>; 3],
    metadata_options: MetadataOptions,
}

impl AimReader {
    pub fn new() -> Self {
        AimReader {
            path: None,
            meta: None,
            data_offset: 512,
            acquisition_date: None,
            physical_sizes: [None; 3],
            metadata_options: MetadataOptions::default(),
        }
    }
}

impl Default for AimReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Read a NUL-terminated string starting at the current file position,
/// returning the string and the position immediately after the NUL.
fn read_cstring(f: &mut std::fs::File) -> Result<(String, u64)> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = f.read(&mut byte).map_err(BioFormatsError::Io)?;
        if n == 0 {
            break; // EOF before NUL
        }
        if byte[0] == 0 {
            break;
        }
        bytes.push(byte[0]);
    }
    let pos = f.stream_position().map_err(BioFormatsError::Io)?;
    Ok((String::from_utf8_lossy(&bytes).into_owned(), pos))
}

fn read_i32_le(f: &mut std::fs::File) -> Result<i32> {
    let mut b = [0u8; 4];
    f.read_exact(&mut b).map_err(BioFormatsError::Io)?;
    Ok(i32::from_le_bytes(b))
}

fn read_i64_le(f: &mut std::fs::File) -> Result<i64> {
    let mut b = [0u8; 8];
    f.read_exact(&mut b).map_err(BioFormatsError::Io)?;
    Ok(i64::from_le_bytes(b))
}

struct AimHeader {
    meta: ImageMetadata,
    pixel_offset: u64,
    date: Option<String>,
    physical_sizes: [Option<f64>; 3],
}

fn load_aim_header(path: &Path) -> Result<AimHeader> {
    let mut f = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
    let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();

    // Peek the first 16 bytes to determine the format flavour.
    let mut version = [0u8; 16];
    let n = f.read(&mut version).map_err(BioFormatsError::Io)?;
    let version_str = String::from_utf8_lossy(&version[..n]).into_owned();

    // Scanco ISQ files (a distinct format) carry the CTDATA magic. Keep that
    // path; everything else is treated as a genuine AIM file.
    let is_isq = n >= 16 && &version[..16] == b"CTDATA-HEADER_V1";

    if is_isq {
        // ISQ: 512-byte header, dimensions as i32 LE at offsets 28/32/36.
        f.seek(SeekFrom::Start(28)).map_err(BioFormatsError::Io)?;
        let w = positive_dim(read_i32_le(&mut f)?, "ISQ width")?;
        let h = positive_dim(read_i32_le(&mut f)?, "ISQ height")?;
        let d = positive_dim(read_i32_le(&mut f)?, "ISQ depth")?;
        let meta = aim_metadata(w, h, d);
        validate_payload_len(file_len, 512, &meta)?;
        return Ok(AimHeader {
            meta,
            pixel_offset: 512,
            date: None,
            physical_sizes: [None; 3],
        });
    }
    // Java AIMReader is suffix-only: files without an "AIMDATA_V030" marker
    // (including AIM v1.1 files, which carry no version string at all) use
    // the 32-bit layout below.

    // AIM path (port of AIMReader.java). littleEndian = true.
    // "AIMDATA_V030..." uses wider (64-bit) dimension fields.
    let wider_offsets = version_str.starts_with("AIMDATA_V030");

    let (w, h, d) = if wider_offsets {
        f.seek(SeekFrom::Start(96)).map_err(BioFormatsError::Io)?;
        let w = positive_dim_i64(read_i64_le(&mut f)?, "AIM width")?;
        let h = positive_dim_i64(read_i64_le(&mut f)?, "AIM height")?;
        let d = positive_dim_i64(read_i64_le(&mut f)?, "AIM depth")?;
        f.seek(SeekFrom::Start(280)).map_err(BioFormatsError::Io)?;
        (w, h, d)
    } else {
        f.seek(SeekFrom::Start(56)).map_err(BioFormatsError::Io)?;
        let w = positive_dim(read_i32_le(&mut f)?, "AIM width")?;
        let h = positive_dim(read_i32_le(&mut f)?, "AIM height")?;
        let d = positive_dim(read_i32_le(&mut f)?, "AIM depth")?;
        f.seek(SeekFrom::Start(160)).map_err(BioFormatsError::Io)?;
        (w, h, d)
    };

    // A variable-length NUL-terminated processing-log string precedes the
    // pixel data; the pixel offset is the position just after it.
    let (processing_log, pixel_offset) = read_cstring(&mut f)?;

    let mut meta = aim_metadata(w, h, d);
    let mut date: Option<String> = None;
    let mut voxel_counts: [Option<f64>; 3] = [None, None, None];
    let mut voxel_lengths: [Option<f64>; 3] = [None, None, None];

    // Store the processing log lines as global metadata (key  value pairs).
    for line in processing_log.split('\n') {
        let line = line.trim();
        if let Some(split) = line.find("  ") {
            let key = line[..split].trim();
            let value = line[split..].trim();
            if !key.is_empty() {
                meta.series_metadata.insert(
                    key.to_string(),
                    crate::common::metadata::MetadataValue::String(value.to_string()),
                );

                match key {
                    "Original Creation-Date" => {
                        date = date_tools::format_date(value, "dd-MMM-yyyy HH:mm:ss", Some("."));
                    }
                    "Orig-ISQ-Dim-p" => {
                        voxel_counts = parse_first_three_f64(value);
                    }
                    "Orig-ISQ-Dim-um" => {
                        voxel_lengths = parse_first_three_f64(value);
                    }
                    _ => {}
                }
            }
        }
    }

    // Java: physical size = length / count, kept only when
    // FormatTools.getPhysicalSize* accepts it (finite and > 0).
    let mut physical_sizes = [None; 3];
    for (idx, slot) in physical_sizes.iter_mut().enumerate() {
        if let (Some(count), Some(length)) = (voxel_counts[idx], voxel_lengths[idx]) {
            let size = length / count;
            if size.is_finite() && size > 0.0 {
                *slot = Some(size);
            }
        }
    }

    Ok(AimHeader {
        meta,
        pixel_offset,
        date,
        physical_sizes,
    })
}

fn parse_first_three_f64(value: &str) -> [Option<f64>; 3] {
    // Java: each non-empty token fills the first still-null slot with
    // DataTools.parseDouble(token) (null when unparsable, so the slot stays
    // open for the next token).
    let mut out = [None, None, None];
    for token in value.split(' ').map(str::trim).filter(|t| !t.is_empty()) {
        if let Some(slot) = out.iter_mut().find(|slot| slot.is_none()) {
            *slot = token.parse::<f64>().ok();
        }
    }
    out
}

fn positive_dim(value: i32, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "AIM header has non-positive {label}"
        )));
    }
    Ok(value as u32)
}

fn positive_dim_i64(value: i64, label: &str) -> Result<u32> {
    if value <= 0 || value > u32::MAX as i64 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "AIM header has invalid {label}"
        )));
    }
    Ok(value as u32)
}

fn validate_payload_len(file_len: u64, data_offset: u64, meta: &ImageMetadata) -> Result<()> {
    let plane_bytes = (meta.size_x as u64)
        .checked_mul(meta.size_y as u64)
        .and_then(|px| px.checked_mul(meta.pixel_type.bytes_per_sample() as u64))
        .ok_or_else(|| BioFormatsError::Format("AIM plane size overflows".into()))?;
    let required_len = data_offset
        .checked_add(
            plane_bytes
                .checked_mul(meta.image_count as u64)
                .ok_or_else(|| BioFormatsError::Format("AIM payload size overflows".into()))?,
        )
        .ok_or_else(|| BioFormatsError::Format("AIM payload size overflows".into()))?;
    if file_len < required_len {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "AIM pixel payload is shorter than declared ({file_len} < {required_len})"
        )));
    }
    Ok(())
}

fn aim_metadata(width: u32, height: u32, depth: u32) -> ImageMetadata {
    let image_count = depth.max(1);
    ImageMetadata {
        size_x: width,
        size_y: height,
        size_z: image_count,
        size_c: 1,
        size_t: 1,
        pixel_type: PixelType::Int16,
        bits_per_pixel: 16,
        image_count,
        dimension_order: DimensionOrder::XYZCT,
        is_rgb: false,
        is_interleaved: false,
        is_indexed: false,
        is_little_endian: true,
        resolution_count: 1,
        thumbnail: false,
        false_color: true,
        series_metadata: HashMap::new(),
        lookup_table: None,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    }
}

impl FormatReader for AimReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("aim") | Some("isq"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // ISQ magic, or AIM version marker.
        (header.len() >= 16 && &header[..16] == b"CTDATA-HEADER_V1")
            || (header.len() >= 7 && &header[..7] == b"AIMDATA")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 512;
        self.acquisition_date = None;
        self.physical_sizes = [None; 3];
        let header = load_aim_header(path)?;
        self.path = Some(path.to_path_buf());
        self.meta = Some(header.meta);
        self.data_offset = header.pixel_offset;
        self.acquisition_date = header.date;
        self.physical_sizes = header.physical_sizes;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 512;
        self.acquisition_date = None;
        self.physical_sizes = [None; 3];
        Ok(())
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.metadata_options = options;
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        if let Some(img) = ome.images.first_mut() {
            // store.setImageAcquisitionDate(new Timestamp(date), 0)
            if self.acquisition_date.is_some() {
                img.acquisition_date = self.acquisition_date.clone();
            }
            if self.metadata_options.level != MetadataLevel::Minimal {
                img.physical_size_x = self.physical_sizes[0];
                img.physical_size_y = self.physical_sizes[1];
                img.physical_size_z = self.physical_sizes[2];
            }
        }
        Some(ome)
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
        let bps = meta.pixel_type.bytes_per_sample();
        let plane_bytes = meta.size_x as usize * meta.size_y as usize * bps;
        let file_offset = self.data_offset + plane_index as u64 * plane_bytes as u64;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let mut f = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
        let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();
        let mut buf = vec![0u8; plane_bytes];
        if file_offset >= file_len {
            return Ok(buf);
        }
        f.seek(SeekFrom::Start(file_offset))
            .map_err(BioFormatsError::Io)?;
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
            validate_region("AIM", meta.size_x, meta.size_y, x, y, w, h)?;
        }
        let full = self.open_bytes(plane_index)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crop_full_plane("AIM", &full, meta, 1, x, y, w, h)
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

    fn temp_aim_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bioformats_aim_{}_{}_{}.aim",
            name,
            std::process::id(),
            line!()
        ))
    }

    #[test]
    fn aim_v020_core_metadata_and_region_match_java_layout() {
        let path = temp_aim_path("v020_region");
        let mut bytes = vec![0u8; 160];
        bytes[..12].copy_from_slice(b"AIMDATA_V020");
        bytes[56..60].copy_from_slice(&2i32.to_le_bytes());
        bytes[60..64].copy_from_slice(&2i32.to_le_bytes());
        bytes[64..68].copy_from_slice(&1i32.to_le_bytes());
        bytes.push(0);
        for sample in [1i16, 2, 3, 4] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, bytes).expect("write synthetic AIM");

        let mut reader = AimReader::new();
        reader.set_id(&path).expect("open AIM");
        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y, meta.size_z), (2, 2, 1));
        assert_eq!(meta.image_count, 1);
        assert_eq!(meta.pixel_type, PixelType::Int16);
        assert!(meta.is_little_endian);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(),
            vec![2, 0, 4, 0]
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn aim_v11_without_version_string_opens_like_java() {
        // AIM v1.1 has no "AIMDATA" marker: Java AIMReader is suffix-only and
        // reads the dims at 56 and the processing log at 160.
        let path = temp_aim_path("v11_noversion");
        let mut bytes = vec![0u8; 160];
        bytes[0..4].copy_from_slice(&20i32.to_le_bytes());
        bytes[56..60].copy_from_slice(&2i32.to_le_bytes());
        bytes[60..64].copy_from_slice(&1i32.to_le_bytes());
        bytes[64..68].copy_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(
            b"Original Creation-Date  12-MAR-2004 10:11:12.130\n\
              Orig-ISQ-Dim-p     1024 1024 200\n\
              Orig-ISQ-Dim-um    20480 10240 x 4000\n\0",
        );
        for sample in [5i16, 6] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&path, bytes).expect("write synthetic AIM v1.1");

        let mut reader = AimReader::new();
        reader.set_id(&path).expect("open AIM v1.1");
        assert_eq!(
            (reader.metadata().size_x, reader.metadata().size_y),
            (2, 1)
        );
        assert_eq!(reader.open_bytes(0).unwrap(), vec![5, 0, 6, 0]);
        let ome = reader.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert_eq!(img.physical_size_x, Some(20.0));
        assert_eq!(img.physical_size_y, Some(10.0));
        // "x" is unparsable: the slot stays open for the next token (4000).
        assert_eq!(img.physical_size_z, Some(20.0));
        assert_eq!(img.acquisition_date.as_deref(), Some("2004-03-12T10:11:12.130"));
        let _ = std::fs::remove_file(path);
    }
}
