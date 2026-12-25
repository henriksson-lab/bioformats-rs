//! SimFCS intensity and lifetime images (non-upstream extension).
//!
//! See lfdfiles SimfcsB64, SimfcsR64 and SimfcsI64 for the square image
//! layouts. Older raw 256 x 256 streams retain their original pixel types.

use flate2::read::ZlibDecoder;
use std::collections::HashMap;
use crate::common::io::InputFile as File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

// ── SimFCS Reader ─────────────────────────────────────────────────────────────

enum ImageSource {
    Raw(File),
    Cached(Cursor<Vec<u8>>),
    Stream(ZlibDecoder<File>),
}

impl ImageSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            Self::Raw(file) => {
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(buf)?;
            }
            Self::Cached(cursor) => {
                cursor.set_position(offset);
                cursor.read_exact(buf)?;
            }
            Self::Stream(decoder) => {
                if offset < decoder.total_out() {
                    decoder.get_mut().rewind()?;
                    decoder.reset(decoder.get_ref().try_clone()?);
                }
                let skip = offset - decoder.total_out();
                if skip > 0 && std::io::copy(&mut decoder.take(skip), &mut std::io::sink())? != skip
                {
                    return Err(BioFormatsError::InvalidData(
                        "SimFCS zlib stream ended early".into(),
                    ));
                }
                decoder.read_exact(buf)?;
            }
        }
        Ok(())
    }
}

pub struct SimfcsReader {
    source: Option<ImageSource>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
}

impl SimfcsReader {
    pub fn new() -> Self {
        Self {
            source: None,
            meta: None,
            data_offset: 0,
        }
    }
}

impl Default for SimfcsReader {
    fn default() -> Self {
        Self::new()
    }
}

// Keep small images in memory. For larger streams, count the remaining
// decoded bytes without retaining them and use a forward decoder for reads.
fn simfcs_source(mut file: File, ext: &str) -> Result<(ImageSource, u64)> {
    let len = file.len()?;
    if ext != "b64" && len >= 2 {
        let mut header = [0; 2];
        file.read_exact(&mut header)?;
        let zlib = header[0] & 15 == 8
            && header[0] >> 4 <= 7
            && u16::from_be_bytes(header).is_multiple_of(31);
        if zlib {
            file.rewind()?;
            let mut decoder = ZlibDecoder::new(file);
            const CACHE_LIMIT: u64 = 16 * 1024 * 1024;
            let mut cache = Vec::new();
            let size = (&mut decoder)
                .take(CACHE_LIMIT)
                .read_to_end(&mut cache)
                .and_then(|_| std::io::copy(&mut decoder, &mut std::io::sink()))
                .map(|extra| extra + cache.len() as u64);
            if let Ok(size) = size {
                if decoder.total_in() == len {
                    if size <= CACHE_LIMIT {
                        return Ok((ImageSource::Cached(Cursor::new(cache)), size));
                    }
                    let mut file = decoder.into_inner();
                    file.rewind()?;
                    return Ok((ImageSource::Stream(ZlibDecoder::new(file)), size));
                }
            }
            // Legacy raw pixels may coincidentally start with a zlib signature.
            file = decoder.into_inner();
        }
    }
    Ok((ImageSource::Raw(file), len))
}

fn dimensioned_frame(prefix: [u8; 4], size: u64, ty: PixelType) -> Option<(u32, u64)> {
    let side = u32::try_from(i32::from_le_bytes(prefix)).ok()?;
    let bytes = u64::from(side)
        .pow(2)
        .checked_mul(ty.bytes_per_sample() as u64)?;
    (bytes != 0 && size > 4 && (size - 4).is_multiple_of(bytes)).then_some((side, bytes))
}

impl FormatReader for SimfcsReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("b64") | Some("r64") | Some("i64"))
    }

    fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
        false
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let legacy = match ext.as_str() {
            "b64" => PixelType::Uint8,
            "r64" => PixelType::Float32,
            "i64" => PixelType::Int32,
            _ => {
                return Err(BioFormatsError::Format(format!(
                    "Unknown SimFCS extension: {ext}"
                )))
            }
        };
        let (mut source, size) = simfcs_source(File::open(path)?, &ext)?;
        let compressed = !matches!(source, ImageSource::Raw(_));
        let bad_length = || {
            BioFormatsError::UnsupportedFormat(format!(
                "SimFCS payload length {size} is not a whole number of 256x256 frames or valid dimensioned square images"
            ))
        };
        if size < 4 {
            return Err(bad_length());
        }
        let legacy_bytes = 256 * 256 * legacy.bytes_per_sample() as u64;
        // A raw legacy frame can start with a plausible dimension. For a
        // verified zlib stream, prefer its valid dimensioned layout.
        let legacy_layout = size.is_multiple_of(legacy_bytes);
        let mut prefix = [0; 4];
        if compressed || !legacy_layout {
            source.read_at(0, &mut prefix)?;
        }
        let ty = if ext == "b64" {
            PixelType::Int16
        } else {
            PixelType::Float32
        };
        let (side, pixel_type, data_offset, frame_bytes) =
            // A side of one divides every aligned payload and gives no
            // evidence for overriding an otherwise exact legacy layout.
            if let Some((side, bytes)) = dimensioned_frame(prefix, size, ty)
                .filter(|&(side, _)| !legacy_layout || side > 1) {
                (side, ty, 4, bytes)
            } else if legacy_layout {
                (256, legacy, 0, legacy_bytes)
            } else {
                return Err(bad_length());
            };
        let file_size = size - data_offset;
        let image_count = u32::try_from(file_size / frame_bytes).map_err(|_| bad_length())?;
        let bps = pixel_type.bytes_per_sample();
        let mut series_metadata = HashMap::new();
        series_metadata.insert("format".into(), MetadataValue::String("SimFCS".into()));
        series_metadata.insert("simfcs.extension".into(), MetadataValue::String(ext));
        series_metadata.insert("simfcs.width".into(), MetadataValue::Int(i64::from(side)));
        series_metadata.insert("simfcs.height".into(), MetadataValue::Int(i64::from(side)));
        series_metadata.insert(
            "simfcs.frame_bytes".into(),
            MetadataValue::Int(frame_bytes as i64),
        );
        series_metadata.insert(
            "simfcs.payload_bytes".into(),
            MetadataValue::Int(file_size as i64),
        );

        series_metadata.insert("simfcs.compressed".into(), MetadataValue::Bool(compressed));
        let meta = ImageMetadata {
            size_x: side,
            size_y: side,
            size_z: image_count,
            size_c: 1,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (bps * 8) as u16,
            image_count,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };

        self.source = Some(source);
        self.data_offset = data_offset;
        self.meta = Some(meta);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.source = None;
        self.meta = None;
        Ok(())
    }

    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            Err(BioFormatsError::NotInitialized)
        } else if s == 0 {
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
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        validate_region("SimFCS", meta.size_x, meta.size_y, x, y, w, h)?;
        let source = self
            .source
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        let bps = meta.pixel_type.bytes_per_sample() as u64;
        let stride = u64::from(meta.size_x) * bps;
        let offset = self.data_offset
            + (u64::from(plane_index) * u64::from(meta.size_y) + u64::from(y)) * stride
            + u64::from(x) * bps;
        let len = usize::try_from(u64::from(w) * u64::from(h) * bps)
            .map_err(|_| BioFormatsError::Format("SimFCS region size overflows".into()))?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| BioFormatsError::Format("SimFCS region too large".into()))?;
        out.resize(len, 0);
        if w == meta.size_x {
            source.read_at(offset, &mut out)?;
        } else {
            for (row, dst) in out.chunks_exact_mut(w as usize * bps as usize).enumerate() {
                source.read_at(offset + row as u64 * stride, dst)?;
            }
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

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        let _ = ome.add_original_metadata_annotations(meta, 0);
        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn encode(data: &[u8]) -> Vec<u8> {
        let mut writer = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        writer.write_all(data).unwrap();
        writer.finish().unwrap()
    }

    #[test]
    fn simfcs_compressed_dimension_can_coincide_with_legacy_size() {
        let size = 316 * 256 * 256 * 4;
        let (side, bytes) =
            dimensioned_frame(1175i32.to_le_bytes(), size, PixelType::Float32).unwrap();
        assert_eq!((side, (size - 4) / bytes), (1175, 15));
        // A smaller equivalent ambiguity exercises selection through set_id.
        let mut raw = vec![0; 4 * 256 * 256 * 4];
        raw[..4].copy_from_slice(&3i32.to_le_bytes());
        let path =
            std::env::temp_dir().join(format!("simfcs-ambiguous-{}.r64", std::process::id()));
        std::fs::write(&path, encode(&raw)).unwrap();
        let mut reader = SimfcsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            (reader.metadata().size_x, reader.metadata().image_count),
            (3, 29127)
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn simfcs_dimensioned_frames_keep_type_and_offset() {
        for (ext, ty, count) in [
            ("i64", PixelType::Float32, 1),
            ("r64", PixelType::Float32, 5),
            ("b64", PixelType::Int16, 2),
        ] {
            let path =
                std::env::temp_dir().join(format!("simfcs-dim-{}.{ext}", std::process::id()));
            let mut data = 3i32.to_le_bytes().to_vec();
            for index in 0..9 * count {
                if ext == "b64" {
                    data.extend_from_slice(&(-(index as i16)).to_le_bytes());
                } else {
                    data.extend_from_slice(&(index as f32 + 0.25).to_le_bytes());
                }
            }
            std::fs::write(
                &path,
                if ext == "b64" {
                    data.clone()
                } else {
                    encode(&data)
                },
            )
            .unwrap();
            let mut reader = SimfcsReader::new();
            reader.set_id(&path).unwrap();
            let meta = reader.metadata();
            assert_eq!(
                (meta.size_x, meta.size_y, meta.image_count, meta.pixel_type),
                (3, 3, count, ty)
            );
            let bps = ty.bytes_per_sample();
            for plane in (0..count).rev() {
                let start = 4 + plane as usize * 9 * bps;
                let frame = &data[start..start + 9 * bps];
                assert_eq!(reader.open_bytes(plane).unwrap(), frame);
                assert_eq!(
                    reader.open_bytes_region(plane, 1, 1, 1, 2).unwrap(),
                    [&frame[4 * bps..5 * bps], &frame[7 * bps..8 * bps]].concat()
                );
            }
            reader.close().unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn simfcs_stream_can_rewind_after_partial_reads() {
        let path = std::env::temp_dir().join(format!("simfcs-stream-{}.r64", std::process::id()));
        std::fs::write(&path, encode(b"abcdefghijklmnop")).unwrap();
        let mut source = ImageSource::Stream(ZlibDecoder::new(File::open(&path).unwrap()));
        let mut buf = [0; 4];
        source.read_at(8, &mut buf).unwrap();
        assert_eq!(&buf, b"ijkl");
        source.read_at(2, &mut buf).unwrap();
        assert_eq!(&buf, b"cdef");
        source.read_at(6, &mut buf).unwrap();
        assert_eq!(&buf, b"ghij");
        drop(source);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn simfcs_legacy_pixels_do_not_become_a_dimension() {
        let path = std::env::temp_dir().join(format!("simfcs-raw-{}.i64", std::process::id()));
        let mut pixels = vec![0; 256 * 256 * 4];
        pixels[..4].copy_from_slice(&1u32.to_le_bytes());
        let mut reader = SimfcsReader::new();
        for bytes in [pixels.clone(), encode(&pixels)] {
            std::fs::write(&path, bytes).unwrap();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().size_x, 256);
            assert_eq!(reader.metadata().pixel_type, PixelType::Int32);
            assert_eq!(reader.open_bytes(0).unwrap(), pixels);
            reader.close().unwrap();
        }
        std::fs::write(&path, encode(&[3, 0, 0, 0, 0, 0, 0, 0])).unwrap();
        assert!(reader.set_id(&path).is_err());
        assert_eq!(reader.series_count(), 0);
        std::fs::remove_file(path).unwrap();
    }
}
