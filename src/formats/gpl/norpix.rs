//! Norpix StreamPix SEQ, Image-Pro Sequence (SEQ), and IPLab format readers.

use crate::common::io::InputFile as File;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::compressed::{
    mode_allowed, CompressedBytes, CompressedExtractionSupport, CompressedLevelInfo,
    CompressedTile, CompressedTileMode, JpegColorSpace, JpegSubsampling, LossyCodec,
};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;

fn r_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn r_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn r_i32_be(b: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn positive_i32_dim(value: i32, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "IPLab {label} is non-positive ({value})"
        )));
    }
    Ok(value as u32)
}

fn positive_u32_seq_dim(value: u32, label: &str) -> Result<u32> {
    if value == 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "Norpix SEQ {label} is non-positive"
        )));
    }
    Ok(value)
}

/// Read a StreamPix per-frame timestamp at `off`: u32 seconds since the Unix
/// epoch followed by u16 milliseconds and u16 microseconds. Returns seconds as
/// f64, or 0.0 if the timestamp lies past EOF.
fn read_seq_timestamp(f: &mut File, off: u64, file_len: u64, len: usize) -> f64 {
    if off + len as u64 > file_len {
        return 0.0;
    }
    if f.seek(SeekFrom::Start(off)).is_err() {
        return 0.0;
    }
    let mut buf = [0u8; 8];
    if f.read_exact(&mut buf[..len]).is_err() {
        return 0.0;
    }
    let secs = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f64;
    let millis = u16::from_le_bytes([buf[4], buf[5]]) as f64;
    let micros = u16::from_le_bytes([buf[6], buf[7]]) as f64;
    secs + millis / 1_000.0 + micros / 1_000_000.0
}

fn printable_ascii(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn crop_planar_full_plane(
    format_name: &str,
    full: &[u8],
    meta: &ImageMetadata,
    samples_per_pixel: usize,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> Result<Vec<u8>> {
    crate::common::region::validate_region(format_name, meta.size_x, meta.size_y, x, y, w, h)?;

    let bps = meta.pixel_type.bytes_per_sample();
    let channel_plane_bytes = (meta.size_x as usize)
        .checked_mul(meta.size_y as usize)
        .and_then(|v| v.checked_mul(bps))
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} plane size overflows")))?;
    let expected_len = channel_plane_bytes
        .checked_mul(samples_per_pixel)
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} plane size overflows")))?;
    if full.len() < expected_len {
        return Err(BioFormatsError::InvalidData(format!(
            "{format_name} plane buffer is too short: got {}, expected at least {expected_len}",
            full.len()
        )));
    }

    let row_bytes = (meta.size_x as usize)
        .checked_mul(bps)
        .ok_or_else(|| BioFormatsError::Format(format!("{format_name} row size overflows")))?;
    let out_row = (w as usize).checked_mul(bps).ok_or_else(|| {
        BioFormatsError::Format(format!("{format_name} output row size overflows"))
    })?;
    let mut out = Vec::with_capacity(
        samples_per_pixel
            .checked_mul(h as usize)
            .and_then(|v| v.checked_mul(out_row))
            .ok_or_else(|| {
                BioFormatsError::Format(format!("{format_name} output size overflows"))
            })?,
    );
    let x_bytes = (x as usize).checked_mul(bps).ok_or_else(|| {
        BioFormatsError::Format(format!("{format_name} region x offset overflows"))
    })?;
    for channel in 0..samples_per_pixel {
        let channel_start = channel.checked_mul(channel_plane_bytes).ok_or_else(|| {
            BioFormatsError::Format(format!("{format_name} channel offset overflows"))
        })?;
        for row in 0..h as usize {
            let src_row = channel_start
                .checked_add((y as usize + row).checked_mul(row_bytes).ok_or_else(|| {
                    BioFormatsError::Format(format!("{format_name} row offset overflows"))
                })?)
                .ok_or_else(|| {
                    BioFormatsError::Format(format!("{format_name} row offset overflows"))
                })?;
            let start = src_row.checked_add(x_bytes).ok_or_else(|| {
                BioFormatsError::Format(format!("{format_name} region offset overflows"))
            })?;
            let end = start.checked_add(out_row).ok_or_else(|| {
                BioFormatsError::Format(format!("{format_name} region end overflows"))
            })?;
            out.extend_from_slice(&full[start..end]);
        }
    }
    Ok(out)
}

// ─── Norpix StreamPix SEQ ─────────────────────────────────────────────────────
//
/// A StreamPix header starts with 0xFEED, a 24-byte UTF-16LE name,
/// version, header length, and 512-byte description. Retain the old ASCII
/// layout as a distinct variant. Image-Pro SEQ uses TIFF instead.
pub struct NorpixReader {
    file: Option<File>,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    frame_size: usize,
    data_start: u64,
    /// True when frames are JPEG-compressed (description format 100/102).
    compressed: bool,
    /// Per-frame absolute byte offsets of the image payload (excludes the
    /// trailing 8/10-byte timestamp). Empty for the uncompressed fast path.
    frame_offsets: Vec<u64>,
    /// Per-frame compressed payload lengths. Empty for uncompressed data.
    frame_lengths: Vec<usize>,
    /// Per-frame timestamps in seconds since the Unix epoch.
    timestamps: Vec<f64>,
    decoded_frame: Option<(u32, Vec<u8>)>,
}

impl NorpixReader {
    pub fn new() -> Self {
        NorpixReader {
            file: None,
            path: None,
            meta: None,
            frame_size: 0,
            data_start: 0,
            compressed: false,
            frame_offsets: Vec::new(),
            frame_lengths: Vec::new(),
            timestamps: Vec::new(),
            decoded_frame: None,
        }
    }
}
impl Default for NorpixReader {
    fn default() -> Self {
        Self::new()
    }
}

fn seq_utf16(bytes: &[u8]) -> String {
    let words = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .take_while(|&v| v != 0);
    char::decode_utf16(words)
        .map(|v| v.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

impl FormatReader for NorpixReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("seq"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(&0xfeedu32.to_le_bytes())
            || header
                .get(..10)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"Norpix seq"))
            || header
                .get(..20)
                .is_some_and(|s| seq_utf16(s).eq_ignore_ascii_case("Norpix seq"))
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut hdr = vec![0u8; 1024];
        f.read_exact(&mut hdr).map_err(BioFormatsError::Io)?;

        if !self.is_this_type_by_bytes(&hdr) {
            return Err(BioFormatsError::UnsupportedFormat(
                "Missing Norpix SEQ signature".into(),
            ));
        }
        let standard = hdr.starts_with(&0xfeedu32.to_le_bytes());
        let version = if standard {
            i64::from(r_i32_le(&hdr, 28))
        } else {
            i64::from_le_bytes(hdr[24..32].try_into().unwrap())
        };
        let header_size = r_i32_le(&hdr, 32);
        let data_start = if standard && version >= 5 {
            8192u64
        } else {
            1024u64
        };
        let field = |normal, old| r_u32_le(&hdr, if standard { normal } else { old });
        let allocated_frames = field(572, 548);
        let true_image_size = field(580, 572);
        let desc_fmt = r_u32_le(&hdr, 592);
        let width = positive_u32_seq_dim(field(548, 596), "width")?;
        let height = positive_u32_seq_dim(field(552, 600), "height")?;
        let compression = field(620, 612);
        // In the FEED layout format 100 means raw monochrome. The old
        // ASCII variant uses its description format to signal JPEG.
        let compressed = !standard && matches!(desc_fmt, 100 | 102);
        if !compressed && compression != 0 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Norpix SEQ unsupported compression code {compression} for description format {desc_fmt}"
            )));
        }

        let (pixel_type, bpp, channels): (PixelType, u8, u32) = if standard {
            let storage = r_u32_le(&hdr, 556);
            let format = r_u32_le(&hdr, 568);
            let pt = match (format, storage) {
                (100, 8) => PixelType::Uint8,
                (100, 16) => PixelType::Uint16,
                (100, 32) => PixelType::Uint32,
                _ => {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "Norpix SEQ image format {format} with {storage} bits"
                    )))
                }
            };
            let valid = r_u32_le(&hdr, 560);
            (
                pt,
                if valid > 0 && valid <= storage {
                    valid
                } else {
                    storage
                } as u8,
                1,
            )
        } else {
            match desc_fmt {
                0 | 100 => (PixelType::Uint8, 8, 1), // mono 8-bit (raw / JPEG)
                1 => (PixelType::Uint16, 16, 1),     // mono 16-bit
                2 | 102 => (PixelType::Uint8, 8, 3), // color BGR24 (raw / JPEG)
                101 => (PixelType::Uint16, 16, 1),   // mono 16-bit alt
                _ => {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "Norpix SEQ unsupported description format {desc_fmt}"
                    )))
                }
            }
        };

        let bps = pixel_type.bytes_per_sample();
        // Uncompressed (raw) plane payload in bytes.
        let plane_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|v| v.checked_mul(bps))
            .and_then(|v| v.checked_mul(channels as usize))
            .ok_or_else(|| BioFormatsError::Format("Norpix SEQ plane size overflows".into()))?;
        // trueImageSize is the padded per-frame stride (image payload + trailing
        // timestamp + alignment) for uncompressed data.
        let frame_size = if !compressed && true_image_size as usize >= plane_bytes {
            true_image_size as usize
        } else {
            plane_bytes
        };
        let is_rgb = channels == 3;

        // Build the per-frame offset table and read timestamps. For uncompressed
        // data frames are at fixed stride; for JPEG data each frame is stored as
        // a 4-byte little-endian size followed by the JPEG codestream.
        let file_len = f.len()?;
        let n_frames = if standard {
            let bytes = file_len.saturating_sub(data_start);
            if bytes == 0 || !bytes.is_multiple_of(frame_size as u64) {
                return Err(BioFormatsError::Format(
                    "Missing or incomplete StreamPix frame".into(),
                ));
            }
            u32::try_from(bytes / frame_size as u64)
                .map_err(|_| BioFormatsError::Format("StreamPix frame count exceeds u32".into()))?
        } else {
            positive_u32_seq_dim(allocated_frames, "frame count")?
        };
        let mut frame_offsets = Vec::new();
        let mut frame_lengths = Vec::new();
        let mut timestamps = Vec::new();
        if compressed {
            let mut pos = data_start;
            for i in 0..n_frames {
                if pos + 4 > file_len {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "Norpix SEQ compressed frame {i} is missing its size prefix"
                    )));
                }
                f.seek(SeekFrom::Start(pos)).map_err(BioFormatsError::Io)?;
                let mut size_buf = [0u8; 4];
                f.read_exact(&mut size_buf).map_err(BioFormatsError::Io)?;
                let jpeg_size = u32::from_le_bytes(size_buf) as u64;
                if jpeg_size == 0 {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "Norpix SEQ compressed frame {i} has zero JPEG payload length"
                    )));
                }
                let img_off = pos + 4;
                if img_off + jpeg_size > file_len {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "Norpix SEQ compressed frame {i} payload is shorter than declared: need {} bytes, found {file_len}",
                        img_off + jpeg_size
                    )));
                }
                frame_offsets.push(img_off);
                frame_lengths.push(jpeg_size as usize);
                // Timestamp follows the JPEG payload.
                if file_len - (img_off + jpeg_size) >= 8 {
                    timestamps.push(read_seq_timestamp(&mut f, img_off + jpeg_size, file_len, 8));
                }
                pos = img_off + jpeg_size;
                // Some writers pad/align; advance past the 8-byte timestamp too.
                pos += 8;
            }
        } else {
            let required_len = data_start
                .checked_add(
                    (n_frames as u64 - 1)
                        .checked_mul(frame_size as u64)
                        .and_then(|v| v.checked_add(plane_bytes as u64))
                        .ok_or_else(|| {
                            BioFormatsError::Format("Norpix SEQ payload size overflows".into())
                        })?,
                )
                .ok_or_else(|| {
                    BioFormatsError::Format("Norpix SEQ payload offset overflows".into())
                })?;
            if file_len < required_len {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "Norpix SEQ pixel payload is shorter than declared: need {required_len} bytes, found {file_len}"
                )));
            }
            let stamp_len = if standard && version < 5 { 6 } else { 8 };
            let payload = if standard {
                (r_u32_le(&hdr, 564) as usize).max(plane_bytes)
            } else {
                plane_bytes
            };
            if payload > frame_size {
                return Err(BioFormatsError::Format(
                    "Norpix frame stride shorter than image payload".into(),
                ));
            }
            if frame_size - payload >= stamp_len {
                for i in 0..n_frames as u64 {
                    let img_off = data_start + i * frame_size as u64;
                    if file_len - img_off - (payload as u64) < stamp_len as u64 {
                        break;
                    }
                    timestamps.push(read_seq_timestamp(
                        &mut f,
                        img_off + payload as u64,
                        file_len,
                        stamp_len,
                    ));
                }
            }
        }

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        meta_map.insert(
            "format".into(),
            MetadataValue::String("Norpix StreamPix SEQ".into()),
        );
        let desc = if standard {
            if desc_fmt == 1 {
                seq_utf16(&hdr[36..548])
            } else {
                printable_ascii(&hdr[36..548])
            }
        } else if hdr[1] == 0 {
            seq_utf16(&hdr[..24])
        } else {
            printable_ascii(&hdr[..24])
        };
        if !desc.is_empty() {
            meta_map.insert("norpix.description".into(), MetadataValue::String(desc));
        }
        meta_map.insert("norpix.version".into(), MetadataValue::Int(version));
        meta_map.insert(
            "norpix.header_size".into(),
            MetadataValue::Int(header_size as i64),
        );
        meta_map.insert(
            "norpix.allocated_frames".into(),
            MetadataValue::Int(allocated_frames as i64),
        );
        meta_map.insert(
            "norpix.true_image_size".into(),
            MetadataValue::Int(true_image_size as i64),
        );
        meta_map.insert(
            "norpix.description_format".into(),
            MetadataValue::Int(desc_fmt as i64),
        );
        meta_map.insert(
            "norpix.compression".into(),
            MetadataValue::Int(compression as i64),
        );
        meta_map.insert("norpix.compressed".into(), MetadataValue::Bool(compressed));
        if timestamps.iter().any(|&t| t != 0.0) {
            use std::fmt::Write;
            let mut list = String::new();
            for (i, t) in timestamps.iter().enumerate() {
                if i > 0 {
                    list.push(',');
                }
                write!(list, "{t}").unwrap();
            }
            meta_map.insert(
                "norpix.timestamps_unix_seconds".into(),
                MetadataValue::String(list),
            );
        }

        self.meta = Some(ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: n_frames,
            size_c: channels,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (bpp).into(),
            image_count: n_frames,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb,
            is_interleaved: true,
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
        self.file = Some(f);
        self.data_start = data_start;
        self.frame_size = frame_size;
        self.compressed = compressed;
        self.frame_offsets = frame_offsets;
        self.frame_lengths = frame_lengths;
        self.timestamps = timestamps;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.file = None;
        self.path = None;
        self.meta = None;
        self.compressed = false;
        self.frame_offsets.clear();
        self.frame_lengths.clear();
        self.timestamps.clear();
        self.decoded_frame = None;
        Ok(())
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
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

    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if level != 0 {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!("Norpix SEQ resolution level {level} is not available"),
            });
        }
        if !self.compressed {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "Norpix SEQ frames are not JPEG-compressed".into(),
            });
        }
        Ok(CompressedExtractionSupport::Supported(
            CompressedLevelInfo {
                plane_index,
                level,
                width: meta.size_x as u64,
                height: meta.size_y as u64,
                tile_width: meta.size_x,
                tile_height: meta.size_y,
                tiles_across: 1,
                tiles_down: 1,
                codec: LossyCodec::Jpeg {
                    color_space: if meta.size_c == 1 {
                        JpegColorSpace::Gray
                    } else {
                        JpegColorSpace::Unknown
                    },
                    subsampling: Some(JpegSubsampling::Other {
                        horizontal: 0,
                        vertical: 0,
                    }),
                },
                modes: vec![CompressedTileMode::OriginalBytes],
                constraints: Vec::new(),
            },
        ))
    }

    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if level != 0 || col != 0 || row != 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "Norpix SEQ compressed extraction exposes one frame-sized tile at level 0".into(),
            ));
        }
        if !self.compressed {
            return Err(BioFormatsError::UnsupportedFormat(
                "Norpix SEQ frames are not JPEG-compressed".into(),
            ));
        }
        if !mode_allowed(preferred_modes, CompressedTileMode::OriginalBytes) {
            return Err(BioFormatsError::UnsupportedFormat(
                "Norpix SEQ JPEG frames are available only as original bytes".into(),
            ));
        }
        let offset = *self
            .frame_offsets
            .get(plane_index as usize)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        let length = *self
            .frame_lengths
            .get(plane_index as usize)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        Ok(CompressedTile {
            plane_index,
            level,
            col,
            row,
            origin_x: 0,
            origin_y: 0,
            width: meta.size_x,
            height: meta.size_y,
            nominal_tile_width: meta.size_x,
            nominal_tile_height: meta.size_y,
            codec: LossyCodec::Jpeg {
                color_space: if meta.size_c == 1 {
                    JpegColorSpace::Gray
                } else {
                    JpegColorSpace::Unknown
                },
                subsampling: Some(JpegSubsampling::Other {
                    horizontal: 0,
                    vertical: 0,
                }),
            },
            mode: CompressedTileMode::OriginalBytes,
            bytes: CompressedBytes::from_open_input_range(
                self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?,
                self.path
                    .as_deref()
                    .ok_or(BioFormatsError::NotInitialized)?,
                offset,
                length as u64,
            )?,
        })
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let bps = meta.pixel_type.bytes_per_sample();
        let plane_bytes = meta.size_x as usize * meta.size_y as usize * meta.size_c as usize * bps;
        let f = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        if self.compressed {
            // Decode exactly the length declared by the frame's size prefix.
            let start = *self
                .frame_offsets
                .get(plane_index as usize)
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
            let len = *self
                .frame_lengths
                .get(plane_index as usize)
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
            f.seek(SeekFrom::Start(start))
                .map_err(BioFormatsError::Io)?;
            let mut jpeg = vec![0u8; len];
            f.read_exact(&mut jpeg).map_err(BioFormatsError::Io)?;
            let info = crate::common::codec::jpeg_info(&jpeg)?;
            if u32::from(info.width) != meta.size_x
                || u32::from(info.height) != meta.size_y
                || usize::from(info.components) * usize::from(info.precision).div_ceil(8)
                    != meta.size_c as usize * bps
            {
                return Err(BioFormatsError::InvalidData(
                    "Norpix JPEG frame layout differs from SEQ header".into(),
                ));
            }
            let decoded = crate::common::codec::decompress_jpeg(&jpeg)?;
            // The JPEG codec returns interleaved samples in the natural order; for
            // BGR24 frames StreamPix stores blue-first, but the JPEG codec yields
            // RGB, so return as-is (matching the channel order of the decoder).
            return Ok(decoded);
        }

        let offset = self.data_start + plane_index as u64 * self.frame_size as u64;
        f.seek(SeekFrom::Start(offset))
            .map_err(BioFormatsError::Io)?;
        let mut buf = vec![0u8; plane_bytes];
        f.read_exact(&mut buf).map_err(BioFormatsError::Io)?;
        if meta.is_rgb {
            for pixel in buf.as_chunks_mut::<3>().0 {
                pixel.swap(0, 2);
            }
        }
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
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        crate::common::region::validate_region("Norpix SEQ", meta.size_x, meta.size_y, x, y, w, h)?;
        let spp = meta.size_c as usize;
        if self.compressed {
            if let Some((_, frame)) = self
                .decoded_frame
                .as_ref()
                .filter(|(p, _)| *p == plane_index)
            {
                return crop_full_plane("Norpix SEQ", frame, meta, spp, x, y, w, h);
            }
            let full = self.open_bytes(plane_index)?;
            let out = crop_full_plane("Norpix SEQ", &full, self.metadata(), spp, x, y, w, h)?;
            if full.len() <= 16 * 1024 * 1024 {
                self.decoded_frame = Some((plane_index, full));
            }
            return Ok(out);
        }
        let bpp = meta.pixel_type.bytes_per_sample() * spp;
        let width = u64::from(meta.size_x);
        let start = self.data_start
            + u64::from(plane_index) * self.frame_size as u64
            + (u64::from(y) * width + u64::from(x)) * bpp as u64;
        let row = w as usize * bpp;
        let mut out = vec![0; row * h as usize];
        let f = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        crate::common::io::read_raw_rows(f, start, width * bpp as u64, row, &mut out)?;
        if meta.is_rgb {
            for pixel in out.as_chunks_mut::<3>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeMetadata, OmePlane};
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let _ = ome.add_original_metadata_annotations(meta, 0);
        if !self.timestamps.is_empty() {
            // Expose per-frame DeltaT relative to the first frame's timestamp.
            let base = self.timestamps[0];
            let img = &mut ome.images[0];
            img.planes = (0..meta.image_count)
                .map(|i| {
                    let z = i % meta.size_z;
                    OmePlane {
                        the_z: z,
                        the_c: 0,
                        the_t: 0,
                        delta_t: self.timestamps.get(i as usize).map(|t| t - base),
                        ..Default::default()
                    }
                })
                .collect();
        }
        Some(ome)
    }
}

// ─── IPLab ────────────────────────────────────────────────────────────────────
//
// IPLab (.ipl) is a format from Scanalytics used for multi-dimensional images.
//
// Header layout (little-endian):
//   Offset  0: magic — "ipl bina" (8 bytes) for binary data files
//   Offset  8: version (i32)
//   Offset 12: width (i32)
//   Offset 16: height (i32)
//   Offset 20: depth (i32) — number of z planes
//   Offset 24: n_channels (i32)
//   Offset 28: n_frames (i32) — time points
//   Offset 32: data_type (i32): 0=int8, 1=uint16, 2=int16, 3=float32, 4=uint8, 5=RGB, ...
//   Offset 36: color_mode (i32)
//   Pixel data starts at offset 96.

pub struct IplabReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
    plane_samples: usize,
    pixel_size: Option<f64>,
    time_increment: Option<f64>,
    timepoints: Vec<f64>,
    description: Option<String>,
    roi: Option<(f64, f64, f64, f64)>,
}

impl IplabReader {
    pub fn new() -> Self {
        IplabReader {
            path: None,
            meta: None,
            data_offset: 96,
            plane_samples: 1,
            pixel_size: None,
            time_increment: None,
            timepoints: Vec::new(),
            description: None,
            roi: None,
        }
    }
}
impl Default for IplabReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Values IPLabReader.parseTags() puts into the MetadataStore.
#[derive(Default)]
struct IplabTags {
    meta: HashMap<String, MetadataValue>,
    /// `pixelSize` (from the first "unit" entry), micrometres.
    pixel_size: Option<f64>,
    /// `timeIncrement` (the second timepoint of the timestamp tag), seconds.
    time_increment: Option<f64>,
    /// Timestamp tag: one DeltaT (seconds) per timepoint.
    timepoints: Vec<f64>,
    /// "note" tag notes -> Image description.
    description: Option<String>,
    /// "roi " tag rectangle (x, y, width, height).
    roi: Option<(f64, f64, f64, f64)>,
}

/// Port of IPLabReader.parseTags(): tag-specific reads follow Java, so each
/// branch consumes what Java consumes, not necessarily the declared size.
fn read_iplab_tags(
    path: &Path,
    offset: u64,
    little_endian: bool,
    size_c: u32,
    size_t: u32,
) -> Result<IplabTags> {
    let mut out = IplabTags::default();
    let f = File::open(path).map_err(BioFormatsError::Io)?;
    let length = f.len()?;
    let mut f = std::io::BufReader::new(f);
    if offset + 4 > length {
        return Ok(out);
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(BioFormatsError::Io)?;
    let mut pos = offset;
    macro_rules! read_n {
        ($n:expr) => {{
            let mut b = [0u8; $n];
            f.read_exact(&mut b).map_err(BioFormatsError::Io)?;
            pos += $n;
            b
        }};
    }
    macro_rules! read_int {
        () => {{
            let b = read_n!(4);
            if little_endian {
                i32::from_le_bytes(b)
            } else {
                i32::from_be_bytes(b)
            }
        }};
    }
    macro_rules! read_float {
        () => {
            f32::from_bits(read_int!() as u32)
        };
    }
    macro_rules! read_double {
        () => {{
            let b = read_n!(8);
            if little_endian {
                f64::from_le_bytes(b)
            } else {
                f64::from_be_bytes(b)
            }
        }};
    }
    macro_rules! skip {
        ($n:expr) => {{
            pos = pos.saturating_add($n as u64);
            f.seek(SeekFrom::Start(pos)).map_err(BioFormatsError::Io)?;
        }};
    }
    let mut list_counts: HashMap<&'static str, usize> = HashMap::new();
    let mut add_list =
        |meta: &mut HashMap<String, MetadataValue>, key: &'static str, v: MetadataValue| {
            // FormatReader.addGlobalMetaList: "key #n" numbering.
            let n = list_counts.entry(key).or_insert(0);
            *n += 1;
            meta.insert(format!("{key} #{n}"), v);
        };

    let mut tag_bytes = read_n!(4);
    while &tag_bytes != b"fini" && pos < length - 4 {
        let size = read_int!();
        let tag_name = printable_ascii(&tag_bytes);
        out.meta.insert(
            format!("iplab.tag.{tag_name}.size"),
            MetadataValue::Int(size as i64),
        );
        let data_start = pos;
        if &tag_bytes == b"clut" {
            if size == 8 {
                skip!(4);
                let kind = read_int!();
                let types = [
                    "monochrome",
                    "reverse monochrome",
                    "BGR",
                    "classify",
                    "rainbow",
                    "red",
                    "green",
                    "blue",
                    "cyan",
                    "magenta",
                    "yellow",
                    "saturated pixels",
                ];
                let clut_type = usize::try_from(kind)
                    .ok()
                    .and_then(|k| types.get(k))
                    .copied()
                    .unwrap_or("unknown");
                out.meta
                    .insert("LUT type".into(), MetadataValue::String(clut_type.into()));
            } else {
                skip!(772);
            }
        } else if &tag_bytes == b"norm" {
            if i64::from(size) != 44 * i64::from(size_c) {
                return Err(BioFormatsError::Format("Bad normalization settings".into()));
            }
            let types = [
                "user",
                "plane",
                "sequence",
                "saturated plane",
                "saturated sequence",
                "ROI",
            ];
            for _ in 0..size_c {
                let source = read_int!();
                let source_type = usize::try_from(source)
                    .ok()
                    .and_then(|k| types.get(k))
                    .copied()
                    .unwrap_or("user");
                add_list(
                    &mut out.meta,
                    "NormalizationSource",
                    MetadataValue::String(source_type.into()),
                );
                let min = read_double!();
                let max = read_double!();
                let gamma = read_double!();
                let black = read_double!();
                let white = read_double!();
                add_list(&mut out.meta, "NormalizationMin", MetadataValue::Float(min));
                add_list(&mut out.meta, "NormalizationMax", MetadataValue::Float(max));
                add_list(
                    &mut out.meta,
                    "NormalizationGamma",
                    MetadataValue::Float(gamma),
                );
                add_list(
                    &mut out.meta,
                    "NormalizationBlack",
                    MetadataValue::Float(black),
                );
                add_list(
                    &mut out.meta,
                    "NormalizationWhite",
                    MetadataValue::Float(white),
                );
            }
        } else if &tag_bytes == b"head" {
            for _ in 0..(size / 22).max(0) {
                let b = read_n!(2);
                let num = if little_endian {
                    i16::from_le_bytes(b)
                } else {
                    i16::from_be_bytes(b)
                };
                let text = read_n!(20);
                out.meta.insert(
                    format!("Header{num}"),
                    MetadataValue::String(printable_ascii(&text)),
                );
            }
        } else if &tag_bytes == b"roi " {
            skip!(4);
            let roi_left = read_int!();
            let roi_top = read_int!();
            let roi_right = read_int!();
            let roi_bottom = read_int!();
            let num_roi_pts = read_int!();
            out.roi = Some((
                f64::from(roi_left),
                f64::from(roi_top),
                f64::from(roi_right) - f64::from(roi_left),
                f64::from(roi_bottom) - f64::from(roi_top),
            ));
            skip!(8 * i64::from(num_roi_pts).max(0));
        } else if &tag_bytes == b"unit" {
            for i in 0..4 {
                let x_res_style = read_int!();
                let mut units_per_pixel = read_float!();
                let x_unit_name = read_int!();
                add_list(
                    &mut out.meta,
                    "ResolutionStyle",
                    MetadataValue::Int(x_res_style.into()),
                );
                add_list(
                    &mut out.meta,
                    "UnitsPerPixel",
                    MetadataValue::Float(units_per_pixel.into()),
                );
                match x_unit_name {
                    2 => units_per_pixel *= 1000.0,
                    3 => units_per_pixel *= 10000.0,
                    4 => units_per_pixel *= 1000000.0,
                    5 => units_per_pixel *= 3937.0,
                    6 => units_per_pixel *= 47244.0,
                    _ => {}
                }
                if i == 0 {
                    out.pixel_size = Some(f64::from(units_per_pixel));
                }
                add_list(
                    &mut out.meta,
                    "UnitName",
                    MetadataValue::Int(x_unit_name.into()),
                );
            }
        } else if &tag_bytes == b"note" {
            let descriptor = read_n!(64);
            let notes = read_n!(512);
            out.meta.insert(
                "Descriptor".into(),
                MetadataValue::String(printable_ascii(&descriptor)),
            );
            let notes = printable_ascii(&notes);
            out.meta
                .insert("Notes".into(), MetadataValue::String(notes.clone()));
            out.description = Some(notes);
        } else if tag_bytes == [0x1a, 0xd9, 0x8b, 0xef] {
            let units = read_int!();
            for i in 0..size_t {
                let mut timepoint = read_float!();
                match units {
                    0 => timepoint /= 1000.0,
                    2 => timepoint *= 60.0,
                    3 => timepoint *= 60.0 * 60.0,
                    _ => {}
                }
                add_list(
                    &mut out.meta,
                    "Timestamp",
                    MetadataValue::Float(timepoint.into()),
                );
                out.timepoints.push(f64::from(timepoint));
                if i == 1 {
                    out.time_increment = Some(f64::from(timepoint));
                }
            }
        } else {
            // clut/mmrc/mask/view/plot and unknown tags: in.skipBytes(size)
            skip!(i64::from(size).max(0));
        }
        let _ = data_start;

        if pos + 4 <= length {
            tag_bytes = read_n!(4);
        } else {
            tag_bytes = *b"fini";
        }
        if pos >= length && &tag_bytes != b"fini" {
            tag_bytes = *b"fini";
        }
    }
    Ok(out)
}

impl FormatReader for IplabReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ipl"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.len() >= 8 && &header[..8] == b"ipl bina" {
            return true;
        }
        if header.len() < 12 {
            return false;
        }
        let little = &header[..4] == b"iiii";
        let big = &header[..4] == b"mmmm";
        if !little && !big {
            return false;
        }
        let size = if little {
            r_i32_le(header, 4)
        } else {
            r_i32_be(header, 4)
        };
        let version = if little {
            r_i32_le(header, 8)
        } else {
            r_i32_be(header, 8)
        };
        size == 4 && version >= 0x100e
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut hdr = vec![0u8; 96];
        let n = f.read(&mut hdr).map_err(BioFormatsError::Io)?;
        if n < 12 {
            return Err(BioFormatsError::UnsupportedFormat(
                "IPLab header is truncated".into(),
            ));
        }

        let is_java_iplab = (&hdr[..4] == b"iiii" || &hdr[..4] == b"mmmm") && {
            let little = &hdr[..4] == b"iiii";
            let block_size = if little {
                r_i32_le(&hdr, 4)
            } else {
                r_i32_be(&hdr, 4)
            };
            let version = if little {
                r_i32_le(&hdr, 8)
            } else {
                r_i32_be(&hdr, 8)
            };
            block_size == 4 && version >= 0x100e
        };

        let (
            width,
            height,
            depth,
            n_channels,
            n_frames,
            data_type,
            pixel_type,
            bpp,
            spp,
            is_little_endian,
            data_offset,
            tag_offset,
            dimension_order,
            image_count,
            plane_samples,
            is_rgb,
            is_interleaved,
        ) = if is_java_iplab {
            let little = &hdr[..4] == b"iiii";
            let read_i32 = |off: usize| {
                if little {
                    r_i32_le(&hdr, off)
                } else {
                    r_i32_be(&hdr, off)
                }
            };
            let data_size = read_i32(16) - 28;
            if data_size < 0 {
                return Err(BioFormatsError::Format(format!(
                    "IPLab data block size is negative ({data_size})"
                )));
            }
            let width = positive_i32_dim(read_i32(20), "width")?;
            let height = positive_i32_dim(read_i32(24), "height")?;
            let n_channels = positive_i32_dim(read_i32(28), "channel count")?;
            let depth = positive_i32_dim(read_i32(32), "depth")?;
            let n_frames = positive_i32_dim(read_i32(36), "frame count")?;
            let data_type = read_i32(40);
            let (pixel_type, bpp, spp): (PixelType, u8, u32) = match data_type {
                0 => (PixelType::Uint8, 8, 1),
                1 => (PixelType::Int16, 16, 1),
                2 => (PixelType::Uint16, 16, 1),
                3 => (PixelType::Int32, 32, 1),
                4 => (PixelType::Float32, 32, 1),
                5 => (PixelType::Uint32, 32, 1),
                6 => (PixelType::Uint16, 16, 1),
                10 => (PixelType::Float64, 64, 1),
                _ => (PixelType::Int8, 8, 1),
            };
            let image_count = depth
                .checked_mul(n_frames)
                .ok_or_else(|| BioFormatsError::Format("IPLab image count overflows".into()))?;
            (
                width,
                height,
                depth,
                n_channels,
                n_frames,
                data_type,
                pixel_type,
                bpp,
                spp,
                little,
                44u64,
                Some(44u64 + data_size as u64),
                if n_channels > 1 {
                    DimensionOrder::XYCZT
                } else {
                    DimensionOrder::XYZTC
                },
                image_count,
                (n_channels * spp) as usize,
                n_channels > 1,
                false,
            )
        } else {
            if n < 40 {
                return Err(BioFormatsError::UnsupportedFormat(
                    "IPLab binary header is truncated".into(),
                ));
            }
            let width = positive_i32_dim(r_i32_le(&hdr, 12), "width")?;
            let height = positive_i32_dim(r_i32_le(&hdr, 16), "height")?;
            let depth = positive_i32_dim(r_i32_le(&hdr, 20), "depth")?;
            let n_channels = positive_i32_dim(r_i32_le(&hdr, 24), "channel count")?;
            let n_frames = positive_i32_dim(r_i32_le(&hdr, 28), "frame count")?;
            let data_type = r_i32_le(&hdr, 32);

            let (pixel_type, bpp, spp): (PixelType, u8, u32) = match data_type {
                0 => (PixelType::Uint8, 8, 1), // int8 → report as uint8
                1 => (PixelType::Uint16, 16, 1),
                2 => (PixelType::Int16, 16, 1),
                3 => (PixelType::Float32, 32, 1),
                4 => (PixelType::Uint8, 8, 1),
                5 => (PixelType::Uint8, 8, 3), // RGB
                _ => {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "IPLab unsupported data type {data_type}"
                    )))
                }
            };
            let image_count = depth
                .checked_mul(n_channels)
                .and_then(|v| v.checked_mul(n_frames))
                .ok_or_else(|| BioFormatsError::Format("IPLab image count overflows".into()))?;
            (
                width,
                height,
                depth,
                n_channels,
                n_frames,
                data_type,
                pixel_type,
                bpp,
                spp,
                true,
                96u64,
                None,
                if n_channels * spp > 1 {
                    DimensionOrder::XYCZT
                } else {
                    DimensionOrder::XYZTC
                },
                image_count,
                spp as usize,
                spp == 3,
                spp == 3,
            )
        };

        let plane_bytes = (width as u64)
            .checked_mul(height as u64)
            .and_then(|v| v.checked_mul(plane_samples as u64))
            .and_then(|v| v.checked_mul(bpp as u64 / 8))
            .ok_or_else(|| BioFormatsError::Format("IPLab plane byte count overflows".into()))?;
        let pixel_bytes = plane_bytes
            .checked_mul(image_count as u64)
            .ok_or_else(|| BioFormatsError::Format("IPLab pixel byte count overflows".into()))?;
        let file_len = f.len()?;
        let required_len = data_offset
            .checked_add(pixel_bytes)
            .ok_or_else(|| BioFormatsError::Format("IPLab payload offset overflows".into()))?;
        if file_len < required_len {
            return Err(BioFormatsError::Format(format!(
                "IPLab pixel payload is truncated: need {required_len} bytes, found {file_len}"
            )));
        }

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        meta_map.insert("format".into(), MetadataValue::String("IPLab".into()));
        if is_java_iplab {
            let version = if is_little_endian {
                r_i32_le(&hdr, 8)
            } else {
                r_i32_be(&hdr, 8)
            };
            meta_map.insert("iplab.version".into(), MetadataValue::Int(version as i64));
        } else {
            meta_map.insert(
                "iplab.version".into(),
                MetadataValue::Int(r_i32_le(&hdr, 8) as i64),
            );
            meta_map.insert(
                "iplab.color_mode".into(),
                MetadataValue::Int(r_i32_le(&hdr, 36) as i64),
            );
        }
        meta_map.insert(
            "iplab.data_type".into(),
            MetadataValue::Int(data_type as i64),
        );
        let post_pixel_tags = tag_offset.unwrap_or(data_offset + pixel_bytes);
        let tags = read_iplab_tags(
            path,
            post_pixel_tags,
            is_little_endian,
            n_channels,
            n_frames,
        )
        .unwrap_or_default();
        meta_map.extend(tags.meta);
        self.pixel_size = tags.pixel_size;
        self.time_increment = tags.time_increment;
        self.timepoints = tags.timepoints;
        self.description = tags.description;
        self.roi = tags.roi;

        self.data_offset = data_offset;
        self.plane_samples = plane_samples;

        self.meta = Some(ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: depth,
            size_c: n_channels * spp,
            size_t: n_frames,
            pixel_type,
            bits_per_pixel: (bpp).into(),
            image_count,
            dimension_order,
            is_rgb,
            is_interleaved,
            is_indexed: false,
            is_little_endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.data_offset = 96;
        self.plane_samples = 1;
        self.pixel_size = None;
        self.time_increment = None;
        self.timepoints.clear();
        self.description = None;
        self.roi = None;
        Ok(())
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeMetadata, OmePlane, OmeROI, OmeShape};
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let img = ome.images.first_mut()?;
        if let Some(notes) = &self.description {
            img.description = Some(notes.clone());
        }
        // FormatTools.getPhysicalSizeX/Y(pixelSize): only finite positive values.
        if let Some(size) = self.pixel_size.filter(|v| v.is_finite() && *v > 0.0) {
            img.physical_size_x = Some(size);
            img.physical_size_y = Some(size);
        }
        if self.time_increment.is_some() {
            img.time_increment = self.time_increment;
        }
        if !self.timepoints.is_empty() {
            // populatePixels(store, this, true) plus setPlaneDeltaT for every
            // (z, c, t); the effective channel count is 1 (RGB when sizeC > 1),
            // so both XYZTC and XYCZT index planes as z + sizeZ * t.
            let size_z = meta.size_z.max(1);
            img.planes = (0..meta.image_count)
                .map(|i| OmePlane {
                    the_z: i % size_z,
                    the_c: 0,
                    the_t: i / size_z,
                    delta_t: self.timepoints.get((i / size_z) as usize).copied(),
                    ..Default::default()
                })
                .collect();
        }
        if let Some((x, y, width, height)) = self.roi {
            let roi_id = "ROI:0:0".to_string();
            img.roi_refs = vec![roi_id.clone()];
            ome.rois = vec![OmeROI {
                id: Some(roi_id),
                name: None,
                shapes: vec![OmeShape::Rectangle {
                    x,
                    y,
                    width,
                    height,
                    the_z: None,
                    the_t: None,
                    the_c: None,
                }],
            }];
        }
        Some(ome)
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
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
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let bps = meta.pixel_type.bytes_per_sample();
        let spp = self.plane_samples;
        let plane_bytes = (meta.size_x * meta.size_y) as usize * spp * bps;
        let offset = self.data_offset + plane_index as u64 * plane_bytes as u64;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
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
        let full = self.open_bytes(plane_index)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let spp = self.plane_samples;
        if meta.is_interleaved || spp == 1 {
            crop_full_plane("IPLab", &full, meta, spp, x, y, w, h)
        } else {
            crop_planar_full_plane("IPLab", &full, meta, spp, x, y, w, h)
        }
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }
}

// ─── Image-Pro Sequence (SEQ) ─────────────────────────────────────────────────
//
// SEQReader (Java `loci.formats.in.SEQReader`) reads Image-Pro Sequence files
// (`.seq`/`.ips`). Unlike Norpix StreamPix `.seq` (a raw frame stream, handled by
// `NorpixReader` above), Image-Pro SEQ files are *TIFF* containers that carry a
// set of private "Image-Pro" tags. Pixel and standard TIFF metadata work is
// delegated to `crate::tiff::TiffReader`; the custom tags drive the Z/T counts,
// frame rate and dimension order, mirroring `BaseTiffReader` + SEQReader.

/// An array of shorts (length 12) with identical values in all of Bio-Formats'
/// samples; assumed to be some sort of format identifier.
const IMAGE_PRO_TAG_1: u16 = 50288;

/// Frame rate.
const IMAGE_PRO_TAG_2: u16 = 40105;

const IMAGE_PRO_TAG_3: u16 = 40100;

/// Image-Pro Sequence reader (`.seq`/`.ips`), TIFF-based.
pub struct SeqReader {
    inner: crate::tiff::TiffReader,
    ips_files: Option<Vec<PathBuf>>,
    /// IPS channel names (store.setChannelName for every position).
    ips_channel_names: Vec<String>,
}

impl SeqReader {
    /// Constructs a new Image-Pro SEQ reader.
    pub fn new() -> Self {
        SeqReader {
            inner: crate::tiff::TiffReader::new(),
            ips_files: None,
            ips_channel_names: Vec::new(),
        }
    }

    /// Mirror Java `SEQReader.isThisType(RandomAccessInputStream)`: parse the
    /// first IFD and require IMAGE_PRO_TAG_1 (stored as a `short[]`) or
    /// IMAGE_PRO_TAG_3 (stored as an `int[]`, i.e. TIFF LONG). Operates on
    /// whatever header bytes are available; if the tags lie beyond the supplied
    /// window the parse fails gracefully and detection returns `false`. This
    /// keeps the TIFF-based Image-Pro reader from colliding with the raw
    /// `NorpixReader` (not a TIFF) or with generic TIFFs (which lack these tags).
    fn is_this_type_from_bytes(header: &[u8]) -> bool {
        let cursor = std::io::Cursor::new(header);
        let mut parser = match crate::tiff::parser::TiffParser::new(cursor) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let offset = parser.first_ifd_offset;
        let ifd = match parser.read_ifd(offset) {
            Ok((ifd, _)) => ifd,
            Err(_) => return false,
        };
        let tag1_short = matches!(
            ifd.get(IMAGE_PRO_TAG_1),
            Some(crate::tiff::ifd::IfdValue::Short(_))
        );
        // Java checks for `int[]`, which corresponds to TIFF LONG values.
        let tag3_int = matches!(
            ifd.get(IMAGE_PRO_TAG_3),
            Some(crate::tiff::ifd::IfdValue::Long(_))
        );
        tag1_short || tag3_int
    }

    /// Compute the OME dimension order string from the dominant axis, mirroring
    /// the tail of Java `SEQReader.initStandardMetadata` (lines 291-316).
    fn compute_dimension_order(size_z: u32, size_c: u32, size_t: u32) -> DimensionOrder {
        let mut order = String::from("XY");
        let dims = [size_z, size_c, size_t];
        let axes = ['Z', 'C', 'T'];

        let mut max_ndx = 0usize;
        let mut max = 0u32;
        for (i, &d) in dims.iter().enumerate() {
            if d > max {
                max = d;
                max_ndx = i;
            }
        }

        order.push(axes[max_ndx]);

        if max_ndx != 1 {
            if size_c > 1 {
                order.push('C');
                order.push(if max_ndx == 0 { axes[2] } else { axes[0] });
            } else {
                order.push(if max_ndx == 0 { axes[2] } else { axes[0] });
                order.push('C');
            }
        } else if size_z > size_t {
            order.push_str("ZT");
        } else {
            order.push_str("TZ");
        }

        match order.as_str() {
            "XYCTZ" => DimensionOrder::XYCTZ,
            "XYCZT" => DimensionOrder::XYCZT,
            "XYTCZ" => DimensionOrder::XYTCZ,
            "XYTZC" => DimensionOrder::XYTZC,
            "XYZCT" => DimensionOrder::XYZCT,
            "XYZTC" => DimensionOrder::XYZTC,
            _ => DimensionOrder::XYZTC,
        }
    }

    /// Mirror Java `SEQReader.initStandardMetadata`: after the standard TIFF
    /// metadata is built, derive Z/T from the Image-Pro tags and the first IFD's
    /// comment, then recompute the dimension order and plane count.
    fn init_standard_metadata(&mut self) {
        // super.initStandardMetadata() already ran inside TiffReader::set_id.
        let ifd_count = self.inner.ifd_count();

        // Read the per-IFD values we need before mutating the series metadata.
        let mut size_z: u32 = 0;
        let mut frame_rate: Option<i64> = None;
        let mut seq_id: Option<String> = None;
        for i in 0..ifd_count {
            let Some(ifd) = self.inner.ifd(i) else {
                continue;
            };
            if i == 0 {
                if let Some(crate::tiff::ifd::IfdValue::Short(vals)) = ifd.get(IMAGE_PRO_TAG_1) {
                    let mut id = String::new();
                    for v in vals {
                        id.push_str(&v.to_string());
                    }
                    seq_id = Some(id);
                }
            }
            // IMAGE_PRO_TAG_2 is read from the *first* IFD in Java
            // (ifds.get(0)) on every loop iteration; one image plane per IFD.
            if let Some(rate) = self
                .inner
                .ifd(0)
                .and_then(|f| f.get(IMAGE_PRO_TAG_2))
                .and_then(|v| v.as_u32())
            {
                size_z += 1;
                frame_rate = Some(rate as i64);
            }
        }

        let mut size_t: u32 = 0;

        if size_z == 0 {
            size_z = 1;
        }
        if size_t == 0 {
            size_t = 1;
        }
        if size_z == 1 && size_t == 1 {
            size_z = ifd_count as u32;
        }

        // Parse the description (first IFD comment) for channels/slices/frames.
        let comment = self
            .inner
            .ifd(0)
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
            .map(str::to_owned);

        // Pull the current series metadata to read sizeC and write results back.
        let series = self.inner.series_list_mut();
        let Some(s0) = series.first_mut() else {
            return;
        };
        let m = &mut s0.metadata;
        let mut size_c = m.size_c;
        let is_rgb = m.is_rgb;

        if let Some(id) = seq_id {
            m.series_metadata
                .insert("Image-Pro SEQ ID".into(), MetadataValue::String(id));
        }
        if let Some(rate) = frame_rate {
            m.series_metadata
                .insert("Frame Rate".into(), MetadataValue::Int(rate));
        }
        m.series_metadata
            .insert("Number of images".into(), MetadataValue::Int(size_z as i64));
        m.series_metadata
            .insert("frames".into(), MetadataValue::Int(size_z as i64));
        m.series_metadata
            .insert("channels".into(), MetadataValue::Int(size_c as i64));
        m.series_metadata
            .insert("slices".into(), MetadataValue::Int(size_t as i64));

        if let Some(descr) = comment {
            m.series_metadata.remove("Comment");
            for token in descr.split('\n') {
                let token = token.trim();
                let eq = token.find('=').or_else(|| token.find(':'));
                if let Some(eq) = eq {
                    let label = &token[..eq];
                    let data = &token[eq + 1..];
                    m.series_metadata
                        .insert(label.to_string(), MetadataValue::String(data.to_string()));
                    if label == "channels" {
                        if let Ok(v) = data.trim().parse::<u32>() {
                            size_c = v;
                        }
                    } else if label == "frames" {
                        if let Ok(v) = data.trim().parse::<u32>() {
                            size_t = v;
                        }
                    } else if label == "slices" {
                        if let Ok(v) = data.trim().parse::<u32>() {
                            size_z = v;
                        }
                    }
                }
            }
        }

        if is_rgb && size_c != 3 {
            size_c *= 3;
        }

        let dimension_order = Self::compute_dimension_order(size_z, size_c, size_t);

        m.size_z = size_z;
        m.size_c = size_c;
        m.size_t = size_t;
        m.dimension_order = dimension_order;
        // imageCount mirrors getImageCount() = sizeZ * effectiveSizeC * sizeT;
        // for RGB data the samples share one plane, so use the IFD count when it
        // matches, otherwise recompute from the planar dimensions.
        let effective_c = if is_rgb { 1 } else { size_c };
        m.image_count = size_z.saturating_mul(effective_c).saturating_mul(size_t);
    }

    fn is_ips_path(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ips"))
            .unwrap_or(false)
    }

    fn read_ips_u32(file: &mut File, label: &str) -> Result<u32> {
        let mut buf = [0u8; 4];
        file.read_exact(&mut buf).map_err(|e| {
            BioFormatsError::Io(std::io::Error::new(
                e.kind(),
                format!("Image-Pro IPS missing {label}: {e}"),
            ))
        })?;
        Ok(u32::from_le_bytes(buf))
    }

    fn read_ips_len_string(file: &mut File, label: &str) -> Result<String> {
        let mut len = [0u8; 1];
        file.read_exact(&mut len).map_err(|e| {
            BioFormatsError::Io(std::io::Error::new(
                e.kind(),
                format!("Image-Pro IPS missing {label} length: {e}"),
            ))
        })?;
        let mut bytes = vec![0u8; len[0] as usize];
        file.read_exact(&mut bytes).map_err(|e| {
            BioFormatsError::Io(std::io::Error::new(
                e.kind(),
                format!("Image-Pro IPS missing {label} bytes: {e}"),
            ))
        })?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn effective_size_c(meta: &ImageMetadata) -> u32 {
        if meta.is_rgb {
            (meta.size_c / 3).max(1)
        } else {
            meta.size_c.max(1)
        }
    }

    fn ips_plane_file_index(&self, plane_index: u32) -> Result<usize> {
        let meta = self.metadata();
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let size_z = meta.size_z.max(1);
        let effective_c = Self::effective_size_c(meta);
        let size_t = meta.size_t.max(1);
        let series_count = self.series_count().max(1);
        let z = plane_index % size_z;
        let c = (plane_index / size_z) % effective_c;
        let t = plane_index / size_z / effective_c;
        let index = z as usize
            + size_z as usize
                * (c as usize + effective_c as usize * (self.series() + series_count * t as usize));
        let max_index = size_z as usize * effective_c as usize * series_count * size_t as usize;
        if index >= max_index {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        Ok(index)
    }

    fn init_ips_file(&mut self, path: &Path) -> Result<()> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(27))?;

        let channel_count = Self::read_ips_u32(&mut file, "channel count")?;
        let mut channel_names = Vec::with_capacity(channel_count as usize);
        for c in 0..channel_count {
            channel_names.push(Self::read_ips_len_string(
                &mut file,
                &format!("channel name {c}"),
            )?);
        }

        let file_count = Self::read_ips_u32(&mut file, "file count")?;
        if file_count == 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "Image-Pro IPS file list is empty".into(),
            ));
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut pixel_files = Vec::with_capacity(file_count as usize);
        for f in 0..file_count {
            let name = Self::read_ips_len_string(&mut file, &format!("pixel file {f}"))?;
            pixel_files.push(parent.join(name));
        }

        let t_count = Self::read_ips_u32(&mut file, "T count")?.max(1);
        let pos_count = Self::read_ips_u32(&mut file, "position count")?.max(1);
        let _unknown_count = Self::read_ips_u32(&mut file, "unknown count")?;
        let z_count = Self::read_ips_u32(&mut file, "Z count")?.max(1);

        self.inner.set_id(&pixel_files[0])?;
        self.init_standard_metadata();

        let Some(base_series) = self.inner.series_list().first().cloned() else {
            return Err(BioFormatsError::NotInitialized);
        };
        let mut series = Vec::with_capacity(pos_count as usize);
        for _ in 0..pos_count {
            let mut s = base_series.clone();
            let m = &mut s.metadata;
            m.size_t = t_count;
            m.size_z = z_count;
            m.size_c = m.size_c.saturating_mul(channel_count.max(1));
            m.image_count = m
                .image_count
                .saturating_mul(z_count)
                .saturating_mul(t_count)
                .saturating_mul(channel_count.max(1));
            for (c, name) in channel_names.iter().enumerate() {
                m.series_metadata.insert(
                    format!("Channel {} Name", c + 1),
                    MetadataValue::String(name.clone()),
                );
            }
            series.push(s);
        }
        self.inner.replace_series(series);
        self.ips_files = Some(pixel_files);
        self.ips_channel_names = channel_names;
        Ok(())
    }
}

impl Default for SeqReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for SeqReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        // Java: checkSuffix(name, "ips") => true; otherwise suffixSufficient is
        // false, so a plain ".seq" name alone is not sufficient (it is shared
        // with Norpix). The byte check disambiguates ".seq".
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ips"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        Self::is_this_type_from_bytes(header)
    }

    fn set_metadata_options(&mut self, options: crate::common::metadata::MetadataOptions) {
        self.inner.set_metadata_options(options);
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.close()?;
        self.ips_files = None;
        self.ips_channel_names.clear();
        if Self::is_ips_path(path) {
            self.init_ips_file(path)?;
        } else {
            // Java: SEQReader extends BaseTiffReader.
            self.inner.set_base_tiff_metadata(true);
            self.inner.set_id(path)?;
            self.init_standard_metadata();
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.ips_files = None;
        self.ips_channel_names.clear();
        self.inner.close()
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        // SEQReader extends BaseTiffReader: keep its MetadataStore content
        // (AcquisitionDate, physical sizes, Experimenter, ...).
        let mut ome = self.inner.ome_metadata()?;
        for image in &mut ome.images {
            for (c, name) in self.ips_channel_names.iter().enumerate() {
                if let Some(channel) = image.channels.get_mut(c) {
                    channel.name = Some(name.clone());
                }
            }
        }
        Some(ome)
    }
    fn series_count(&self) -> usize {
        self.inner.series_count()
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        self.inner.set_series(s)
    }
    fn series(&self) -> usize {
        self.inner.series()
    }
    fn metadata(&self) -> &ImageMetadata {
        self.inner.metadata()
    }
    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if self.ips_files.is_some() {
            let (w, h) = {
                let m = self.metadata();
                (m.size_x, m.size_y)
            };
            return self.open_bytes_region(plane_index, 0, 0, w, h);
        }
        self.inner.open_bytes(plane_index)
    }
    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if let Some(files) = self.ips_files.as_ref() {
            let index = self.ips_plane_file_index(plane_index)?;
            let path = files.get(index).ok_or_else(|| {
                BioFormatsError::UnsupportedFormat(format!(
                    "Image-Pro IPS references plane file {index}, but only {} files were listed",
                    files.len()
                ))
            })?;
            let mut reader = crate::tiff::TiffReader::new();
            reader.set_id(path)?;
            return reader.open_bytes_region(0, x, y, w, h);
        }
        self.inner.open_bytes_region(plane_index, x, y, w, h)
    }
    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if let Some(files) = self.ips_files.as_ref() {
            let index = self.ips_plane_file_index(plane_index)?;
            let path = files.get(index).ok_or_else(|| {
                BioFormatsError::UnsupportedFormat(format!(
                    "Image-Pro IPS references plane file {index}, but only {} files were listed",
                    files.len()
                ))
            })?;
            let mut reader = crate::tiff::TiffReader::new();
            reader.set_id(path)?;
            return reader.open_thumb_bytes(0);
        }
        self.inner.open_thumb_bytes(plane_index)
    }
    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
}

#[cfg(test)]
mod seq_tests {
    use super::*;

    /// Build a minimal little-endian classic TIFF carrying the given extra IFD
    /// entries (tag, type, count, inline-value-or-offset bytes are computed by the
    /// caller via the `entries` list of (tag, field_type, count, value_u32)). For
    /// our purposes every custom tag value fits inline (<= 4 bytes) or is laid out
    /// after the IFD. To keep things simple we only emit tags whose data is laid
    /// out after the IFD, with the offset pointing at appended payload.
    ///
    /// Layout:
    ///   [0..8)   header: "II", 42, first-IFD-offset = 8
    ///   [8..)    IFD: entry count, entries (12 bytes each), next-IFD = 0
    ///   then     out-of-line payloads (strip pixels + tag arrays)
    fn build_tiff(extra: &[(u16, u16, u32, Vec<u8>)]) -> Vec<u8> {
        build_tiff_with_pixels(extra, vec![0, 1, 2, 3])
    }

    fn build_tiff_with_pixels(extra: &[(u16, u16, u32, Vec<u8>)], pixels: Vec<u8>) -> Vec<u8> {
        // Minimal 2x2 8-bit grayscale, single strip.
        let width = 2u32;
        let height = 2u32;

        // Base structural tags (tag, type, count, inline-or-offset value).
        // type: 3 = SHORT, 4 = LONG.
        // We will place pixels and any out-of-line arrays after the IFD.
        // Placeholder for StripOffsets — filled once layout is known.
        let mut entries: Vec<(u16, u16, u32, Vec<u8>)> = vec![
            (256, 4, 1, width.to_le_bytes().to_vec()),  // ImageWidth
            (257, 4, 1, height.to_le_bytes().to_vec()), // ImageLength
            (258, 3, 1, vec![8, 0, 0, 0]),              // BitsPerSample = 8
            (259, 3, 1, vec![1, 0, 0, 0]),              // Compression = none
            (262, 3, 1, vec![1, 0, 0, 0]),              // Photometric = BlackIsZero
            (273, 4, 1, vec![0, 0, 0, 0]),              // StripOffsets (fixup later)
            (277, 3, 1, vec![1, 0, 0, 0]),              // SamplesPerPixel = 1
            (278, 4, 1, height.to_le_bytes().to_vec()), // RowsPerStrip
            (279, 4, 1, (pixels.len() as u32).to_le_bytes().to_vec()), // StripByteCounts
        ];

        for e in extra {
            entries.push(e.clone());
        }
        // Sort by tag id (TIFF requires ascending tag order).
        entries.sort_by_key(|e| e.0);

        let n = entries.len();
        let ifd_start = 8usize;
        let ifd_len = 2 + n * 12 + 4; // count + entries + next-ifd ptr
        let mut out_of_line_start = ifd_start + ifd_len;

        // Compute out-of-line offsets: each entry whose payload > 4 bytes is
        // appended; the 4-byte value field then stores its offset.
        let mut payloads: Vec<u8> = Vec::new();
        let mut entry_values: Vec<[u8; 4]> = Vec::with_capacity(n);
        // First, reserve space for the pixel strip right after the IFD so we know
        // its offset; StripOffsets is fixed up afterwards.
        let strip_offset = out_of_line_start as u32;
        payloads.extend_from_slice(&pixels);
        out_of_line_start += pixels.len();

        for e in &entries {
            let (_tag, _ty, _count, value) = e;
            if value.len() <= 4 {
                let mut v = [0u8; 4];
                v[..value.len()].copy_from_slice(value);
                entry_values.push(v);
            } else {
                let off = out_of_line_start as u32;
                payloads.extend_from_slice(value);
                out_of_line_start += value.len();
                entry_values.push(off.to_le_bytes());
            }
        }

        // Fix up StripOffsets (tag 273) inline value to the strip offset.
        for (i, e) in entries.iter().enumerate() {
            if e.0 == 273 {
                entry_values[i] = strip_offset.to_le_bytes();
            }
        }

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&(ifd_start as u32).to_le_bytes());

        tiff.extend_from_slice(&(n as u16).to_le_bytes());
        for (i, e) in entries.iter().enumerate() {
            tiff.extend_from_slice(&e.0.to_le_bytes()); // tag
            tiff.extend_from_slice(&e.1.to_le_bytes()); // type
            tiff.extend_from_slice(&e.2.to_le_bytes()); // count
            tiff.extend_from_slice(&entry_values[i]); // value/offset
        }
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

        tiff.extend_from_slice(&payloads);
        tiff
    }

    fn build_ips(
        channel_names: &[&str],
        pixel_files: &[&str],
        t: u32,
        pos: u32,
        z: u32,
    ) -> Vec<u8> {
        let mut ips = vec![0u8; 27];
        ips.extend_from_slice(&(channel_names.len() as u32).to_le_bytes());
        for name in channel_names {
            ips.push(name.len() as u8);
            ips.extend_from_slice(name.as_bytes());
        }
        ips.extend_from_slice(&(pixel_files.len() as u32).to_le_bytes());
        for file in pixel_files {
            ips.push(file.len() as u8);
            ips.extend_from_slice(file.as_bytes());
        }
        ips.extend_from_slice(&t.to_le_bytes());
        ips.extend_from_slice(&pos.to_le_bytes());
        ips.extend_from_slice(&0u32.to_le_bytes());
        ips.extend_from_slice(&z.to_le_bytes());
        ips
    }

    fn image_pro_tags() -> Vec<(u16, u16, u32, Vec<u8>)> {
        // IMAGE_PRO_TAG_1 (50288): SHORT[12] identical values.
        let mut tag1 = Vec::new();
        for _ in 0..12 {
            tag1.extend_from_slice(&7u16.to_le_bytes());
        }
        // IMAGE_PRO_TAG_2 (40105): SHORT frame rate = 30 (inline).
        // IMAGE_PRO_TAG_3 (40100): LONG (int[]) marker = 1 (inline).
        vec![
            (IMAGE_PRO_TAG_1, 3, 12, tag1),
            (IMAGE_PRO_TAG_2, 3, 1, 30u16.to_le_bytes().to_vec()),
            (IMAGE_PRO_TAG_3, 4, 1, 1u32.to_le_bytes().to_vec()),
        ]
    }

    #[test]
    fn detects_image_pro_tiff_via_tag1_and_tag3() {
        let tiff = build_tiff(&image_pro_tags());
        assert!(
            SeqReader::is_this_type_from_bytes(&tiff),
            "Image-Pro TIFF (tag1 short[] + tag3 int[]) should be detected"
        );
    }

    #[test]
    fn detects_image_pro_tiff_via_long_tag3_without_tag1() {
        let tiff = build_tiff(&[(IMAGE_PRO_TAG_3, 4, 1, 1u32.to_le_bytes().to_vec())]);
        assert!(
            SeqReader::is_this_type_from_bytes(&tiff),
            "Java SEQReader accepts IMAGE_PRO_TAG_3 only when it is an int[]/LONG"
        );
    }

    #[test]
    fn rejects_short_tag3_without_tag1_like_java() {
        let tiff = build_tiff(&[(IMAGE_PRO_TAG_3, 3, 1, 1u16.to_le_bytes().to_vec())]);
        assert!(
            !SeqReader::is_this_type_from_bytes(&tiff),
            "Java SEQReader requires IMAGE_PRO_TAG_3 to materialize as int[], not short[]"
        );
    }

    #[test]
    fn rejects_plain_tiff() {
        let tiff = build_tiff(&[]);
        assert!(
            !SeqReader::is_this_type_from_bytes(&tiff),
            "generic TIFF without Image-Pro tags must not be claimed"
        );
    }

    #[test]
    fn norpix_jpeg_validates_geometry_and_caches_repeated_crops() {
        let path = std::env::temp_dir().join(format!("bf-norpix-jpeg-{}.seq", std::process::id()));
        let mut bytes = vec![0; 1024];
        bytes[..10].copy_from_slice(b"Norpix seq");
        for (off, v) in [(548, 2u32), (592, 100), (596, 2), (600, 1)] {
            bytes[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (w, h) in [(2, 1), (1, 2)] {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
                .encode_image(&image::GrayImage::from_raw(w, h, vec![42; 2]).unwrap())
                .unwrap();
            bytes.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
            bytes.extend(jpeg);
            if w == 2 {
                bytes.extend_from_slice(&100u64.to_le_bytes());
            }
        }
        std::fs::write(&path, bytes).unwrap();
        let mut r = NorpixReader::new();
        r.set_id(&path).unwrap();
        let full = r.open_bytes(0).unwrap();
        assert_eq!(r.open_bytes_region(0, 0, 0, 1, 1).unwrap(), full[..1]);
        assert!(r.decoded_frame.is_some());
        assert_eq!(r.open_bytes_region(0, 1, 0, 1, 1).unwrap(), full[1..]);
        assert!(r.open_bytes(1).is_err());
        assert_eq!(r.ome_metadata().unwrap().images[0].planes[1].delta_t, None);
        r.close().unwrap();
        assert!(r.decoded_frame.is_none());
        use std::io::Write;
        let wrapped = path.with_extension("seq.gz");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let data = std::fs::read(&path).unwrap();
        gz.write_all(&data).unwrap();
        std::fs::write(&wrapped, gz.finish().unwrap()).unwrap();
        r.set_id(&wrapped).unwrap();
        r.file.as_mut().unwrap().rewind().unwrap();
        let tile = r.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
        let start = r.frame_offsets[0] as usize;
        let end = start + r.frame_lengths[0];
        assert_eq!(
            tile.bytes,
            CompressedBytes::Owned(data[start..end].to_vec())
        );
        assert_eq!(
            r.file.as_mut().unwrap().stream_position().unwrap(),
            end as u64
        );
        r.close().unwrap();
        std::fs::remove_file(wrapped).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn streampix_standard_header_and_padded_frames_route_by_signature() {
        for (version, offset) in [(4u32, 1024), (5, 8192)] {
            let path = std::env::temp_dir()
                .join(format!("bf-streampix-{}-{version}.seq", std::process::id()));
            let mut bytes = vec![0; offset];
            for (at, value) in [
                (0, 0xfeed),
                (28, version),
                (32, 1024),
                (548, 2),
                (552, 1),
                (556, 16),
                (560, 12),
                (564, 4),
                (568, 100),
                (572, 100),
                (580, 12),
                (592, 1),
            ] {
                bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
            for (at, text) in [(4, "Norpix seq"), (36, "µ-scan")] {
                for (i, c) in text.encode_utf16().enumerate() {
                    bytes[at + i * 2..at + i * 2 + 2].copy_from_slice(&c.to_le_bytes());
                }
            }
            bytes.extend_from_slice(&[
                1, 2, 3, 4, 10, 0, 0, 0, 0, 0, 0, 0, 5, 6, 7, 8, 11, 0, 0, 0, 0, 0, 0, 0,
            ]);
            std::fs::write(&path, bytes).unwrap();
            let mut r = crate::ImageReader::open(&path).unwrap();
            assert_eq!(r.metadata().bits_per_pixel, 12);
            assert_eq!(r.metadata().image_count, 2);
            assert!(
                matches!(r.metadata().series_metadata.get("norpix.description"), Some(MetadataValue::String(s)) if s == "µ-scan")
            );
            assert_eq!(r.open_bytes(1).unwrap(), [5, 6, 7, 8]);
            assert_eq!(r.open_bytes_region(1, 1, 0, 1, 1).unwrap(), [7, 8]);
            drop(r);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn rejects_norpix_streampix_seq() {
        // A raw Norpix StreamPix header is not a TIFF at all.
        let mut hdr = vec![0u8; 1024];
        hdr[..10].copy_from_slice(b"Norpix seq");
        assert!(
            !SeqReader::is_this_type_from_bytes(&hdr),
            "raw Norpix StreamPix .seq must not be claimed by the TIFF-based reader"
        );
        // And NorpixReader must still claim it.
        let norpix = NorpixReader::new();
        assert!(norpix.is_this_type_by_bytes(&hdr));
    }

    #[test]
    fn parses_dimensions_from_image_pro_tags() {
        let dir = std::env::temp_dir();
        let path = dir.join("imagepro_seq_test.seq");
        let tiff = build_tiff(&image_pro_tags());
        std::fs::write(&path, &tiff).unwrap();

        let mut routed = crate::ImageReader::open(&path).unwrap();
        assert_eq!(routed.open_bytes(0).unwrap(), [0, 1, 2, 3]);
        assert!(routed
            .metadata()
            .series_metadata
            .contains_key("Image-Pro SEQ ID"));
        drop(routed);
        let mut reader = SeqReader::new();
        reader.set_id(&path).unwrap();
        let m = reader.metadata();
        assert_eq!(m.size_x, 2);
        assert_eq!(m.size_y, 2);
        // One IFD with IMAGE_PRO_TAG_2 present => sizeZ counted to 1, then the
        // (sizeZ==1 && sizeT==1) rule sets sizeZ = ifds.size() = 1.
        assert_eq!(m.size_z, 1, "single-plane Image-Pro SEQ => sizeZ = 1");
        assert_eq!(m.size_t, 1);
        // Frame Rate and SEQ ID recorded as global metadata.
        assert!(matches!(
            m.series_metadata.get("Frame Rate"),
            Some(MetadataValue::Int(30))
        ));
        assert!(matches!(
            m.series_metadata.get("Image-Pro SEQ ID"),
            Some(MetadataValue::String(_))
        ));

        // Pixel readback round-trips through the inner TIFF reader.
        let plane = reader.open_bytes(0).unwrap();
        assert_eq!(plane, vec![0, 1, 2, 3]);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn ips_metadata_file_groups_seq_tiffs_like_java() {
        let dir = std::env::temp_dir().join(format!("bioformats_seq_ips_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let names = [
            "z0c0p0t0.seq",
            "z1c0p0t0.seq",
            "z0c0p1t0.seq",
            "z1c0p1t0.seq",
        ];
        for (i, name) in names.iter().enumerate() {
            let pixels = vec![i as u8, i as u8 + 10, i as u8 + 20, i as u8 + 30];
            std::fs::write(
                dir.join(name),
                build_tiff_with_pixels(&image_pro_tags(), pixels),
            )
            .unwrap();
        }
        let ips_path = dir.join("group.ips");
        std::fs::write(&ips_path, build_ips(&["DAPI"], &names, 1, 2, 2)).unwrap();

        let mut reader = SeqReader::new();
        assert!(reader.is_this_type_by_name(&ips_path));
        reader.set_id(&ips_path).unwrap();
        assert_eq!(reader.series_count(), 2);
        let m = reader.metadata();
        assert_eq!(m.size_z, 2);
        assert_eq!(m.size_c, 1);
        assert_eq!(m.size_t, 1);
        assert_eq!(m.image_count, 2);
        assert!(matches!(
            m.series_metadata.get("Channel 1 Name"),
            Some(MetadataValue::String(name)) if name == "DAPI"
        ));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0, 10, 20, 30]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![1, 11, 21, 31]);
        // store.setChannelName(channelNames[c], i, c) reaches the OME model.
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].channels[0].name.as_deref(), Some("DAPI"));

        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![2, 12, 22, 32]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 13, 23, 33]);
        assert_eq!(reader.open_thumb_bytes(1).unwrap(), vec![3, 13, 23, 33]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn seq_name_alone_is_not_sufficient_but_ips_is() {
        let reader = SeqReader::new();
        assert!(!reader.is_this_type_by_name(Path::new("image.seq")));
        assert!(reader.is_this_type_by_name(Path::new("image.ips")));
    }

    #[test]
    fn iplab_name_detection_matches_java_registered_suffix() {
        let reader = IplabReader::new();
        assert!(reader.is_this_type_by_name(Path::new("image.ipl")));
        assert!(reader.is_this_type_by_name(Path::new("image.IPL")));
        assert!(!reader.is_this_type_by_name(Path::new("image.ipm")));

        let mut header = Vec::new();
        header.extend_from_slice(b"iiii");
        header.extend_from_slice(&4i32.to_le_bytes());
        header.extend_from_slice(&0x100ei32.to_le_bytes());
        assert!(reader.is_this_type_by_bytes(&header));
    }

    #[test]
    fn dimension_order_picks_dominant_axis() {
        // Z dominant, C=1 => "XY" + "Z" + "TC" = XYZTC.
        assert_eq!(
            SeqReader::compute_dimension_order(5, 1, 2),
            DimensionOrder::XYZTC
        );
        // C dominant => "XY" + "C" + (Z>T? "ZT":"TZ").
        assert_eq!(
            SeqReader::compute_dimension_order(3, 9, 2),
            DimensionOrder::XYCZT
        );
        // T dominant, C>1 => "XY" + "T" + "C" + "Z" = XYTCZ.
        assert_eq!(
            SeqReader::compute_dimension_order(2, 3, 9),
            DimensionOrder::XYTCZ
        );
    }
}

#[cfg(test)]
mod iplab_tests {
    use super::*;
    use crate::common::ome_metadata::OmeShape;

    #[test]
    fn iplab_unit_timestamp_note_and_roi_tags_reach_ome_like_java() {
        let path =
            std::env::temp_dir().join(format!("bioformats_iplab_tags_{}.ipl", std::process::id()));
        let mut d = vec![0u8; 44];
        d[..4].copy_from_slice(b"iiii");
        let w =
            |d: &mut Vec<u8>, off: usize, v: i32| d[off..off + 4].copy_from_slice(&v.to_le_bytes());
        w(&mut d, 4, 4);
        w(&mut d, 8, 0x100e);
        w(&mut d, 16, 28 + 4); // dataSize = 4 pixel bytes
        w(&mut d, 20, 2);
        w(&mut d, 24, 1);
        w(&mut d, 28, 1);
        w(&mut d, 32, 1);
        w(&mut d, 36, 2);
        w(&mut d, 40, 0);
        d.extend_from_slice(&[1, 2, 3, 4]);
        // unit: 4 x (style, unitsPerPixel, unitName); first is 0.5 mm.
        d.extend_from_slice(b"unit");
        d.extend_from_slice(&48i32.to_le_bytes());
        for i in 0..4 {
            d.extend_from_slice(&1i32.to_le_bytes());
            d.extend_from_slice(&(if i == 0 { 0.0005f32 } else { 1.0 }).to_le_bytes());
            d.extend_from_slice(&(if i == 0 { 2i32 } else { 0 }).to_le_bytes());
        }
        // timestamp tag: units = 0 (ms), two timepoints.
        d.extend_from_slice(&[0x1a, 0xd9, 0x8b, 0xef]);
        d.extend_from_slice(&12i32.to_le_bytes());
        d.extend_from_slice(&0i32.to_le_bytes());
        d.extend_from_slice(&0f32.to_le_bytes());
        d.extend_from_slice(&1500f32.to_le_bytes());
        // roi
        d.extend_from_slice(b"roi ");
        d.extend_from_slice(&24i32.to_le_bytes());
        for v in [0i32, 1, 0, 2, 1, 0] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        // note
        d.extend_from_slice(b"note");
        d.extend_from_slice(&576i32.to_le_bytes());
        let mut note = vec![0u8; 576];
        note[64..69].copy_from_slice(b"hello");
        d.extend_from_slice(&note);
        d.extend_from_slice(b"fini");
        std::fs::write(&path, &d).unwrap();

        let mut r = IplabReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.open_bytes(1).unwrap(), vec![3, 4]);
        let ome = r.ome_metadata().unwrap();
        let img = &ome.images[0];
        assert!((img.physical_size_x.unwrap() - 0.5).abs() < 1e-6);
        assert!((img.physical_size_y.unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(img.time_increment, Some(1.5));
        assert_eq!(img.planes.len(), 2);
        assert_eq!(img.planes[1].the_t, 1);
        assert_eq!(img.planes[1].delta_t, Some(1.5));
        assert_eq!(img.description.as_deref(), Some("hello"));
        assert_eq!(img.roi_refs, vec!["ROI:0:0".to_string()]);
        assert!(matches!(
            ome.rois[0].shapes[0],
            OmeShape::Rectangle { x, y, width, height, .. }
                if (x, y, width, height) == (1.0, 0.0, 1.0, 1.0)
        ));
        let _ = std::fs::remove_file(path);
    }
}
