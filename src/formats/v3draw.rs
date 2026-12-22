//! Vaa3D `.v3draw` raw-image-stack writer.
//!
//! Ported from the upstream Java `V3DrawWriter`. The `.v3draw` format is a
//! 24-byte "raw_image_stack_by_hpeng" signature, a 1-byte endian flag, a 2-byte
//! datatype-size code, and the X/Y/Z/C dimensions, followed by the raw pixel
//! block in XYZC order.

use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata};
use crate::common::writer::FormatWriter;

/// The 24-byte format signature written at the start of every `.v3draw` file.
const FORMAT_KEY: &[u8] = b"raw_image_stack_by_hpeng";

/// The pixel block always begins at this byte offset in the file:
/// 24 (signature) + 1 (endian flag) + 2 (datatype size) + 4 * 4 (XYZC dims).
const PIXEL_OFFSET: u64 = 43;
const SAMPLE_CHUNK_BYTES: usize = 64 * 1024;

/// Decompose a plane index into (z, c, t) for the given dimension order.
/// Mirrors `loci.formats.FormatTools.getZCTCoords`.
fn get_zct_coords(
    order: DimensionOrder,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    index: u32,
) -> (u32, u32, u32) {
    let (s0, s1) = match order {
        DimensionOrder::XYZCT => (size_z, size_c),
        DimensionOrder::XYZTC => (size_z, size_t),
        DimensionOrder::XYCZT => (size_c, size_z),
        DimensionOrder::XYCTZ => (size_c, size_t),
        DimensionOrder::XYTZC => (size_t, size_z),
        DimensionOrder::XYTCZ => (size_t, size_c),
    };
    let s0 = s0.max(1);
    let s1 = s1.max(1);
    let v0 = index % s0;
    let v1 = (index / s0) % s1;
    let v2 = index / (s0 * s1);
    match order {
        DimensionOrder::XYZCT => (v0, v1, v2),
        DimensionOrder::XYZTC => (v0, v2, v1),
        DimensionOrder::XYCZT => (v1, v0, v2),
        DimensionOrder::XYCTZ => (v2, v0, v1),
        DimensionOrder::XYTZC => (v1, v2, v0),
        DimensionOrder::XYTCZ => (v2, v1, v0),
    }
}

/// Stage out-of-order planes in the destination directory. Publish only a
/// complete volume. Deinterleave RGB in bounded chunks reused across planes.
pub struct V3DrawWriter {
    meta: Option<VolumeLayout>,
    pending: Option<Volume>,
}

// Keep only the fields used for layout. Acquisition histories, palettes
// and per-plane metadata can be much larger than an individual plane.
struct VolumeLayout {
    size_x: u32,
    size_y: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    image_count: u32,
    dimension_order: DimensionOrder,
    is_interleaved: bool,
    is_little_endian: bool,
    sample_bytes: usize,
    samples: u32,
}

impl From<&ImageMetadata> for VolumeLayout {
    fn from(meta: &ImageMetadata) -> Self {
        Self {
            size_x: meta.size_x,
            size_y: meta.size_y,
            size_z: meta.size_z,
            size_c: meta.size_c,
            size_t: meta.size_t,
            image_count: meta.image_count,
            dimension_order: meta.dimension_order,
            is_interleaved: meta.is_interleaved,
            is_little_endian: meta.is_little_endian,
            sample_bytes: meta.pixel_type.bytes_per_sample(),
            samples: crate::common::ome_metadata::rgb_channel_count(meta),
        }
    }
}

impl VolumeLayout {
    // All callers must agree on logical plane count and bytes per sample plane.
    fn checked_layout(&self) -> Result<(u32, usize)> {
        let invalid =
            || BioFormatsError::Format("V3Draw: invalid dimensions or plane count".into());
        let samples = self.samples;
        if self.size_c == 0 || !self.size_c.is_multiple_of(samples) {
            return Err(invalid());
        }
        let layers = self.size_z.checked_mul(self.size_t).ok_or_else(invalid)?;
        let dims = [self.size_x, self.size_y, layers, self.size_c];
        if dims.iter().any(|&v| v == 0 || v > i32::MAX as u32) {
            return Err(invalid());
        }
        let count = layers
            .checked_mul(self.size_c / samples)
            .ok_or_else(invalid)?;
        if self.image_count > 1 && count != self.image_count {
            return Err(invalid());
        }
        let unit = self.sample_bytes;
        let plane_bytes = (self.size_x as usize)
            .checked_mul(self.size_y as usize)
            .and_then(|n| n.checked_mul(unit))
            .ok_or_else(invalid)?;
        let input_bytes = plane_bytes
            .checked_mul(samples as usize)
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(invalid)?;
        (input_bytes as u64)
            .checked_mul(count.into())
            .and_then(|n| n.checked_add(PIXEL_OFFSET))
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or_else(invalid)?;

        Ok((count, plane_bytes))
    }
}

pub(crate) fn input_layout(meta: &ImageMetadata) -> Result<(u32, usize)> {
    let layout = VolumeLayout::from(meta);
    let (planes, bytes) = layout.checked_layout()?;
    Ok((planes, bytes * layout.samples as usize))
}

struct Volume {
    file: BufWriter<tempfile::NamedTempFile>,
    // Logical end of buffered data. A failed write invalidates this position.
    next_offset: Option<u64>,
    path: PathBuf,
    // Sparse groups of 64 flags avoid one hash entry per tiny plane
    // without allocating a dense bitmap for a large declared volume.
    written: std::collections::HashMap<u32, u64>,
    complete: u32,
    count: u32,
    plane_bytes: usize,
    scratch: Vec<u8>,
}

impl V3DrawWriter {
    pub fn new() -> Self {
        Self {
            meta: None,
            pending: None,
        }
    }
}

impl Default for V3DrawWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatWriter for V3DrawWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("v3draw"))
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        use crate::common::pixel_type::PixelType;
        if self.pending.is_some() {
            return Err(BioFormatsError::Format(
                "V3Draw: close the current volume first".into(),
            ));
        }
        if !matches!(
            meta.pixel_type,
            PixelType::Uint8 | PixelType::Uint16 | PixelType::Float32
        ) {
            return Err(BioFormatsError::UnsupportedFormat(
                "V3Draw stores only unsigned 8/16-bit integers and 32-bit floats".into(),
            ));
        }
        self.meta = Some(VolumeLayout::from(meta));
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        let m = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if self.pending.is_some() {
            return Err(BioFormatsError::Format(
                "V3Draw: volume already open".into(),
            ));
        }
        let (count, plane_bytes) = m.checked_layout()?;
        let dims = [m.size_x, m.size_y, m.size_z * m.size_t, m.size_c];
        let unit = m.sample_bytes;
        let temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
        let mut file = BufWriter::with_capacity(SAMPLE_CHUNK_BYTES, temp);
        let mut header = Vec::with_capacity(PIXEL_OFFSET as usize);
        header.extend_from_slice(FORMAT_KEY);
        header.push(if m.is_little_endian { b'L' } else { b'B' });
        let unit = unit as u16;
        header.extend(if m.is_little_endian {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
        for dim in dims {
            header.extend(if m.is_little_endian {
                dim.to_le_bytes()
            } else {
                dim.to_be_bytes()
            });
        }
        file.write_all(&header)?;
        self.pending = Some(Volume {
            file,
            next_offset: Some(PIXEL_OFFSET),
            path: path.to_owned(),
            written: Default::default(),
            complete: 0,
            count,
            plane_bytes,
            scratch: Vec::new(),
        });
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let m = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let v = self
            .pending
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= v.count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let expected = v.plane_bytes * m.samples as usize;
        if data.len() != expected {
            return Err(BioFormatsError::Format(format!(
                "V3Draw: plane {plane_index} has {} bytes, expected {expected}",
                data.len()
            )));
        }
        let (z, c, t) = get_zct_coords(
            m.dimension_order,
            m.size_z,
            m.size_c / m.samples,
            m.size_t,
            plane_index,
        );
        let bps = m.sample_bytes;
        let interleaved = m.is_interleaved && m.samples > 1;
        if interleaved {
            v.scratch.resize(v.plane_bytes.min(SAMPLE_CHUNK_BYTES), 0);
        }
        // An interrupted replacement must not leave this plane marked complete.
        let group = v.written.entry(plane_index / 64).or_default();
        let flag = 1u64 << (plane_index % 64);
        if *group & flag != 0 {
            *group &= !flag;
            v.complete -= 1;
        }
        for sample in 0..m.samples {
            // Vaa3D stores all Z*T layers of one sample before the next sample.
            let channel = c * m.samples + sample;
            let index = u64::from(z)
                + u64::from(m.size_z) * (u64::from(t) + u64::from(m.size_t) * u64::from(channel));
            let target = PIXEL_OFFSET + index * v.plane_bytes as u64;
            // Seek flushes BufWriter, even when the file is already at target.
            if v.next_offset.take() != Some(target) {
                v.file.seek(SeekFrom::Start(target))?;
            }
            if interleaved {
                let start = sample as usize * bps;
                let stride = bps * m.samples as usize;
                for chunk in data.chunks(v.scratch.len() * m.samples as usize) {
                    let output = &mut v.scratch[..chunk.len() / m.samples as usize];
                    for (src, dst) in chunk.chunks_exact(stride).zip(output.chunks_exact_mut(bps)) {
                        dst.copy_from_slice(&src[start..start + bps]);
                    }
                    v.file.write_all(output)?;
                }
            } else {
                let start = sample as usize * v.plane_bytes;
                v.file.write_all(&data[start..start + v.plane_bytes])?;
            }
            v.next_offset = Some(target + v.plane_bytes as u64);
        }
        *group |= flag;
        v.complete += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if let Some(v) = self.pending.as_mut() {
            if v.complete != v.count {
                return Err(BioFormatsError::Format(format!(
                    "V3Draw: wrote {} of {} planes",
                    v.complete, v.count
                )));
            }
            v.file.flush()?;
        }
        if let Some(mut v) = self.pending.take() {
            // The explicit flush above keeps a failed close resumable.
            let (file, _) = v.file.into_parts();
            if let Err(e) = file.persist(&v.path) {
                v.file = BufWriter::with_capacity(SAMPLE_CHUNK_BYTES, e.file);
                self.pending = Some(v);
                return Err(e.error.into());
            }
        }
        self.meta = None;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::pixel_type::PixelType;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_rs_{name}_{nonce}.v3draw"))
    }

    fn base_meta() -> ImageMetadata {
        ImageMetadata {
            size_x: 2,
            size_y: 3,
            size_z: 2,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 2,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: Default::default(),
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        }
    }

    fn read_i32_le(d: &[u8], off: usize) -> i32 {
        i32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]])
    }
    fn read_u16_le(d: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([d[off], d[off + 1]])
    }

    #[test]
    fn v3draw_round_trip_header_and_pixels() {
        let meta = base_meta();
        let path = temp_path("round_trip");

        let plane0: Vec<u8> = vec![10, 11, 12, 13, 14, 15]; // 2*3 uint8
        let plane1: Vec<u8> = vec![20, 21, 22, 23, 24, 25];

        let mut w = V3DrawWriter::new();
        w.set_metadata(&meta).unwrap();
        w.set_id(&path).unwrap();
        w.save_bytes(0, &plane0).unwrap();
        w.save_bytes(1, &plane1).unwrap();
        w.close().unwrap();

        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).ok();

        // Signature
        assert_eq!(&bytes[0..24], FORMAT_KEY);
        // Endian flag
        assert_eq!(bytes[24], b'L');
        // Datatype size (1 byte per sample)
        assert_eq!(read_u16_le(&bytes, 25), 1);
        // Dimensions X, Y, Z(=Z*T), C(=C*rgb)
        assert_eq!(read_i32_le(&bytes, 27), 2);
        assert_eq!(read_i32_le(&bytes, 31), 3);
        assert_eq!(read_i32_le(&bytes, 35), 2);
        assert_eq!(read_i32_le(&bytes, 39), 1);
        // Pixel block in XYZC order
        assert_eq!(&bytes[43..49], &plane0[..]);
        assert_eq!(&bytes[49..55], &plane1[..]);
    }

    #[test]
    fn v3draw_uint16_datatype_and_endian() {
        let mut meta = base_meta();
        meta.pixel_type = PixelType::Uint16;
        meta.bits_per_pixel = 16;
        meta.size_z = 1;
        meta.image_count = 1;
        let path = temp_path("uint16");

        // 2*3 uint16 little-endian samples
        let plane: Vec<u8> = (0u16..6).flat_map(|v| v.to_le_bytes()).collect();

        let mut w = V3DrawWriter::new();
        w.set_metadata(&meta).unwrap();
        w.set_id(&path).unwrap();
        w.save_bytes(0, &plane).unwrap();
        w.close().unwrap();

        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).ok();

        assert_eq!(&bytes[0..24], FORMAT_KEY);
        assert_eq!(bytes[24], b'L');
        assert_eq!(read_u16_le(&bytes, 25), 2); // 2 bytes per sample
        assert_eq!(read_i32_le(&bytes, 35), 1); // Z*T
        assert_eq!(&bytes[43..43 + plane.len()], &plane[..]);
    }

    #[test]
    fn v3draw_reorders_input_planes_to_xyzct() {
        // Input order XYCZT with Z=2, C=2: input plane index must be remapped
        // into the XYZCT output layout before being written.
        let mut meta = base_meta();
        meta.size_z = 2;
        meta.size_c = 2;
        meta.image_count = 4;
        meta.dimension_order = DimensionOrder::XYCZT;
        let path = temp_path("reorder");

        // Tag each plane by its (z,c) so we can verify placement.
        // Input XYCZT order: index = c + z*C  -> (c,z): 0:(0,0) 1:(1,0) 2:(0,1) 3:(1,1)
        let planes: Vec<Vec<u8>> = (0u8..4).map(|i| vec![i; 6]).collect();

        let mut w = V3DrawWriter::new();
        w.set_metadata(&meta).unwrap();
        w.set_id(&path).unwrap();
        for (i, p) in planes.iter().enumerate() {
            w.save_bytes(i as u32, p).unwrap();
        }
        w.close().unwrap();

        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).ok();

        // Output XYZCT order: index = z + c*Z. Verify each output slot holds the
        // plane whose (z,c) maps there.
        let z_size = 2u32;
        let plane_bytes = 6usize;
        let get_input_index = |c: u32, z: u32| (c + z * 2) as u8; // XYCZT
        for c in 0..2u32 {
            for z in 0..2u32 {
                let out = (z + c * z_size) as usize;
                let off = 43 + out * plane_bytes;
                let expected = get_input_index(c, z);
                assert_eq!(
                    bytes[off], expected,
                    "output slot z={z} c={c} should hold input plane {expected}"
                );
            }
        }
    }

    #[test]
    fn all_dimension_orders_fold_time_inside_each_channel() {
        use DimensionOrder::*;
        let path = temp_path("orders");
        // Distinct axis lengths expose swapped divisors. Write planes in
        // reverse destination order to exercise the seek and replacement path.
        for order in [XYZCT, XYZTC, XYCZT, XYCTZ, XYTZC, XYTCZ] {
            let mut meta = base_meta();
            meta.size_x = 1;
            meta.size_y = 1;
            meta.size_z = 2;
            meta.size_c = 3;
            meta.size_t = 4;
            meta.image_count = 24;
            meta.dimension_order = order;
            let mut writer = V3DrawWriter::new();
            writer.set_metadata(&meta).unwrap();
            writer.set_id(&path).unwrap();
            for c in (0..3).rev() {
                for t in (0..4).rev() {
                    for z in (0..2).rev() {
                        let input = match order {
                            XYZCT => z + 2 * (c + 3 * t),
                            XYZTC => z + 2 * (t + 4 * c),
                            XYCZT => c + 3 * (z + 2 * t),
                            XYCTZ => c + 3 * (t + 4 * z),
                            XYTZC => t + 4 * (z + 2 * c),
                            XYTCZ => t + 4 * (c + 3 * z),
                        };
                        writer
                            .save_bytes(input, &[(8 * c + 2 * t + z) as u8])
                            .unwrap();
                    }
                }
            }
            writer.close().unwrap();
            let bytes = fs::read(&path).unwrap();
            assert_eq!(bytes[43..], (0u8..24).collect::<Vec<_>>(), "{order:?}");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn v3draw_time_and_rgb_are_channel_major() {
        for interleaved in [true, false] {
            let path = temp_path("rgb");
            let mut m = base_meta();
            m.size_y = 1;
            m.size_c = 3;
            m.is_rgb = true;
            m.is_interleaved = interleaved;
            m.size_t = 2;
            m.image_count = 4;
            m.dimension_order = DimensionOrder::XYTZC;
            m.pixel_type = PixelType::Uint16;
            m.is_little_endian = false;
            let mut writer = V3DrawWriter::new();
            writer.set_metadata(&m).unwrap();
            writer.set_id(&path).unwrap();
            for i in [3u32, 1, 0, 2] {
                let indices = if interleaved {
                    [0, 2, 4, 1, 3, 5]
                } else {
                    [0, 1, 2, 3, 4, 5]
                };
                let data: Vec<_> = indices
                    .iter()
                    .flat_map(|&v| (256 + i as u16 * 10 + v).to_be_bytes())
                    .collect();
                writer.save_bytes(i, &data).unwrap();
            }
            writer.close().unwrap();
            let bytes = fs::read(&path).unwrap();
            assert_eq!(bytes[24], b'B');
            assert_eq!(&bytes[35..43], &[0, 0, 0, 4, 0, 0, 0, 3]);
            let mut expected = Vec::new();
            for channel in 0..3u16 {
                for input in [0, 2, 1, 3] {
                    for pixel in 0..2 {
                        expected.extend((256 + channel * 2 + 10 * input + pixel).to_be_bytes());
                    }
                }
            }
            assert_eq!(bytes[43..], expected);
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn v3draw_interleaved_float32_spans_partial_chunks_and_multiple_rgb_channels() {
        let path = temp_path("chunked");
        let mut m = base_meta();
        m.size_x = (SAMPLE_CHUNK_BYTES / 4 + 3) as u32;
        m.size_y = 1;
        m.size_z = 1;
        m.size_c = 6;
        m.is_rgb = true;
        m.is_interleaved = true;
        m.pixel_type = PixelType::Float32;
        m.bits_per_pixel = 32;
        let mut writer = V3DrawWriter::new();
        writer.set_metadata(&m).unwrap();
        writer.set_id(&path).unwrap();
        let value = |channel: u32, x: u32| ((channel * m.size_x + x) as f32).to_le_bytes();
        for plane in [1, 0] {
            let mut input = Vec::new();
            for x in 0..m.size_x {
                for sample in 0..3 {
                    input.extend(value(plane * 3 + sample, x));
                }
            }
            writer.save_bytes(plane, &input).unwrap();
            assert_eq!(
                writer.pending.as_ref().unwrap().scratch.len(),
                SAMPLE_CHUNK_BYTES
            );
        }
        writer.close().unwrap();
        let bytes = fs::read(&path).unwrap();
        let expected: Vec<_> = (0..m.size_c)
            .flat_map(|c| (0..m.size_x).flat_map(move |x| value(c, x)))
            .collect();
        assert_eq!(&bytes[PIXEL_OFFSET as usize..], expected);
        fs::remove_file(path).ok();
    }

    #[test]
    fn v3draw_retains_explicit_samples_with_default_plane_count() {
        let path = temp_path("samples");
        let mut m = base_meta();
        m.size_x = 1;
        m.size_y = 1;
        m.size_z = 1;
        m.size_c = 6;
        m.image_count = 1;
        m.is_rgb = true;
        m.is_interleaved = true;
        m.series_metadata.insert(
            "rgb_channel_count".into(),
            crate::common::metadata::MetadataValue::Int(3),
        );
        let mut writer = V3DrawWriter::new();
        writer.set_metadata(&m).unwrap();
        drop(m);
        writer.set_id(&path).unwrap();
        writer.save_bytes(1, &[4, 5, 6]).unwrap();
        writer.save_bytes(0, &[1, 2, 3]).unwrap();
        writer.close().unwrap();
        assert_eq!(fs::read(&path).unwrap()[43..], [1, 2, 3, 4, 5, 6]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn v3draw_rejects_impossible_metadata_before_binding_destination() {
        let mut writer = V3DrawWriter::new();
        let mut m = base_meta();
        m.size_x = i32::MAX as u32;
        m.size_y = i32::MAX as u32;
        m.pixel_type = PixelType::Float32;
        let path = temp_path("oversized");
        writer.set_metadata(&m).unwrap();
        assert!(writer.set_id(&path).is_err());
        assert!(writer.pending.is_none());
        let mut inconsistent = base_meta();
        inconsistent.image_count = 3;
        writer.set_metadata(&inconsistent).unwrap();
        assert!(writer.set_id(&path).is_err());
        assert!(writer.pending.is_none());
        writer.set_metadata(&base_meta()).unwrap();
    }

    #[test]
    fn v3draw_batches_sequential_planes_and_flushes_before_replacement() {
        let path = temp_path("batch");
        let mut m = base_meta();
        m.size_z = 65;
        m.image_count = 65;
        let mut writer = V3DrawWriter::new();
        writer.set_metadata(&m).unwrap();
        writer.set_id(&path).unwrap();
        for index in 0..65 {
            writer.save_bytes(index, &[index as u8; 6]).unwrap();
        }
        let pending = writer.pending.as_ref().unwrap();
        assert_eq!(pending.file.buffer().len(), PIXEL_OFFSET as usize + 65 * 6);
        assert_eq!(pending.written.len(), 2);
        writer.save_bytes(1, &[9; 6]).unwrap();
        writer.close().unwrap();
        let data = fs::read(&path).unwrap();
        assert_eq!(data[43..67], [[0; 6], [9; 6], [2; 6], [3; 6]].concat());
        assert_eq!(data[43 + 64 * 6..], [64; 6]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_publish_allows_buffered_replacements_before_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.v3draw");
        let mut writer = V3DrawWriter::new();
        writer.set_metadata(&base_meta()).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(1, &[2; 6]).unwrap();
        writer.save_bytes(0, &[1; 6]).unwrap();
        // Force persist to fail after flushing, then replace the next
        // sequential plane using the recovered buffer and file offset.
        fs::create_dir(&path).unwrap();
        assert!(writer.close().is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        writer.save_bytes(1, &[3; 6]).unwrap();
        writer.close().unwrap();
        assert_eq!(fs::read(path).unwrap()[43..], [[1; 6], [3; 6]].concat());
    }

    #[test]
    fn v3draw_incomplete_volume_preserves_destination_and_can_resume() {
        let path = temp_path("partial");
        fs::write(&path, b"existing").unwrap();
        let mut m = base_meta();
        let mut writer = V3DrawWriter::new();
        for kind in [PixelType::Uint32, PixelType::Int16, PixelType::Float64] {
            m.pixel_type = kind;
            assert!(writer.set_metadata(&m).is_err());
        }
        writer.set_metadata(&base_meta()).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(1, &[3; 6]).unwrap();
        writer.save_bytes(1, &[4; 6]).unwrap();
        assert!(writer.close().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        writer.save_bytes(0, &[2; 6]).unwrap();
        writer.close().unwrap();
        assert_eq!(
            &fs::read(&path).unwrap()[43..],
            &[2, 2, 2, 2, 2, 2, 4, 4, 4, 4, 4, 4]
        );
        fs::remove_file(path).unwrap();
    }
}
