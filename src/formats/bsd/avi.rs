//! AVI video format reader (RIFF container).
//!
//! Reads individual frames from AVI files as image planes.
//! Supports uncompressed RGB24 and grayscale AVI streams.
//!
//! RIFF structure:
//!   "RIFF" + size(u32 LE) + "AVI " + chunks...
//!   LIST "hdrl" > "avih" (AVIMAINHEADER) > LIST "strl" > "strh"/"strf"
//!   LIST "movi" > "00dc"/"00db" frame chunks

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::compressed::{
    mode_allowed, CompressedBytes, CompressedExtractionSupport, CompressedLevelInfo,
    CompressedTile, CompressedTileMode, JpegColorSpace, JpegSubsampling, LossyCodec,
};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, LookupTable, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;

fn r_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn r_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn r_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn fourcc(b: &[u8], off: usize) -> [u8; 4] {
    [b[off], b[off + 1], b[off + 2], b[off + 3]]
}

fn fourcc_to_string(cc: [u8; 4]) -> String {
    if cc == [0, 0, 0, 0] {
        return "BI_RGB".into();
    }
    String::from_utf8_lossy(&cc).trim_end().to_string()
}

fn chunk_end(payload: usize, size: u32, limit: usize) -> Result<usize> {
    payload
        .checked_add(size as usize)
        .filter(|&end| end <= limit)
        .ok_or_else(|| {
            BioFormatsError::Format("AVI chunk extends past containing RIFF list".into())
        })
}

fn padded_chunk_end(pos: usize, size: u32, limit: usize) -> Result<usize> {
    let payload = pos
        .checked_add(8)
        .ok_or_else(|| BioFormatsError::Format("AVI chunk offset overflow".into()))?;
    let end = chunk_end(payload, size, limit)?;
    end.checked_add((size as usize) & 1)
        .filter(|&padded| padded <= limit)
        .ok_or_else(|| {
            BioFormatsError::Format("AVI padded chunk extends past containing RIFF list".into())
        })
}

fn is_video_frame_chunk(cc: [u8; 4]) -> bool {
    cc[0].is_ascii_digit()
        && cc[1].is_ascii_digit()
        && cc[2] == b'd'
        && (cc[3] == b'b' || cc[3] == b'c')
}

fn is_raw_handler(handler: [u8; 4]) -> bool {
    handler == [0, 0, 0, 0]
        || handler == *b"DIB "
        || handler == *b"RGB "
        || handler == *b"RAW "
        || handler == *b"    "
}

fn avi_frame_layout(width: u32, height: u32, channels: usize) -> Result<(usize, usize, usize)> {
    if width == 0 || height == 0 {
        return Err(BioFormatsError::InvalidData(
            "AVI: width and height must be non-zero".into(),
        ));
    }
    let row_bytes = (width as usize).checked_mul(channels).ok_or_else(|| {
        BioFormatsError::InvalidData("AVI: decoded row byte count overflows".into())
    })?;
    // Java AVIReader: npad = bmpWidth % 4; if (npad > 0) npad = 4 - npad;
    // bmpScanLineSize = (bmpWidth + npad) * (bmpBitsPerPixel / 8)
    // i.e. the *pixel width* is padded to a multiple of 4, then multiplied by
    // bytes-per-pixel (here `channels`, since samples are 8-bit).
    let padded_width = {
        let npad = (4 - (width as usize) % 4) % 4;
        (width as usize)
            .checked_add(npad)
            .ok_or_else(|| BioFormatsError::InvalidData("AVI: padded row width overflows".into()))?
    };
    let stored_row = padded_width.checked_mul(channels).ok_or_else(|| {
        BioFormatsError::InvalidData("AVI: padded row byte count overflows".into())
    })?;
    let plane_bytes = row_bytes.checked_mul(height as usize).ok_or_else(|| {
        BioFormatsError::InvalidData("AVI: decoded frame byte count overflows".into())
    })?;
    let stored_bytes = stored_row.checked_mul(height as usize).ok_or_else(|| {
        BioFormatsError::InvalidData("AVI: stored frame byte count overflows".into())
    })?;
    Ok((row_bytes, stored_row, plane_bytes.max(stored_bytes)))
}

#[derive(Default)]
struct AviParse {
    width: u32,
    height: u32,
    /// Frame width from the AVI main header (avih dwWidth). Java seeds sizeX
    /// from this and only shrinks it to the strf scan-line width if smaller.
    avih_width: Option<u32>,
    /// Bitmap width from the strf BITMAPINFOHEADER (biWidth). This drives the
    /// stored scan-line stride (DIB rows are padded to a 4-byte boundary).
    bmp_width: u32,
    total_frames: u32,
    bit_count: u16,
    compression: [u8; 4],
    compression_int: u32,
    stream_handler: [u8; 4],
    is_rgb: bool,
    top_down: bool,
    movi_data_start: Option<usize>,
    movi_data_end: Option<usize>,
    frame_chunks: Vec<(u64, u32)>,
    idx1_frames: Vec<(u64, u32)>,
    odml_frames: Vec<(u64, u32)>,
    /// Color palette (BGR(A) per entry) from the BITMAPINFOHEADER, if present.
    palette: Option<LookupTable>,
    /// Named global metadata collected by the chunk parsers, mirroring the
    /// `addGlobalMeta(key, value)` calls in Java `AVIReader` (avih/strh/strf).
    series_metadata: HashMap<String, MetadataValue>,
}

impl AviParse {
    fn new() -> Self {
        Self::default()
    }
}

fn parse_avi(buf: &[u8]) -> Result<AviParse> {
    if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"AVI " {
        return Err(BioFormatsError::Format("Not an AVI RIFF file".into()));
    }
    let riff_end = (8usize)
        .checked_add(r_u32_le(buf, 4) as usize)
        .map(|end| end.min(buf.len()))
        .ok_or_else(|| BioFormatsError::Format("AVI RIFF size overflow".into()))?;
    let mut parsed = AviParse::new();
    parse_riff_chunks(buf, 12, riff_end, &mut parsed)?;
    Ok(parsed)
}

/// Mirror of Java `AVIReader.readTypeAndSize()`: read the chunk's 4-byte type
/// (FourCC) and its little-endian u32 size at `pos`. Java reads these off the
/// stream cursor; here we read them out of the in-memory buffer at `pos`.
fn read_type_and_size(buf: &[u8], pos: usize) -> ([u8; 4], u32) {
    let cc = fourcc(buf, pos);
    let size = r_u32_le(buf, pos + 4);
    (cc, size)
}

/// Mirror of Java `AVIReader.readChunkHeader()`: read the type and size, then
/// the following FourCC (`fcc`) that LIST/RIFF container chunks use to name
/// their list type. For non-container chunks the `fcc` is simply the first
/// FourCC of the payload and is ignored by the caller.
fn read_chunk_header(buf: &[u8], pos: usize) -> ([u8; 4], u32, [u8; 4]) {
    let (cc, size) = read_type_and_size(buf, pos);
    // The trailing FourCC is only meaningful for LIST/RIFF containers and is
    // only consumed by the caller after a bounds check; read [0;4] if it would
    // fall outside the buffer so this helper never reads out of bounds.
    let fcc = if pos + 12 <= buf.len() {
        fourcc(buf, pos + 8)
    } else {
        [0, 0, 0, 0]
    };
    (cc, size, fcc)
}

/// Mirror of Java `AVIReader.readChunk()`: parse a single RIFF chunk at `pos`,
/// dispatching on its type and recursing into LIST/RIFF containers. Returns the
/// position of the next chunk (padded to a 2-byte boundary), like Java advances
/// its stream cursor past the chunk.
fn read_chunk(buf: &[u8], pos: usize, limit: usize, parsed: &mut AviParse) -> Result<usize> {
    let (cc, size, fcc) = read_chunk_header(buf, pos);
    let payload = pos + 8;
    let data_end = chunk_end(payload, size, limit)?;

    match &cc {
        b"LIST" => {
            if payload + 4 <= data_end {
                let list_type = fcc;
                let list_data_start = payload + 4;
                if &list_type == b"movi" {
                    parsed.movi_data_start = Some(list_data_start);
                    parsed.movi_data_end = Some(data_end);
                }
                parse_riff_chunks(buf, list_data_start, data_end, parsed)?;
            }
        }
        b"RIFF" => {
            if payload + 4 <= data_end {
                parse_riff_chunks(buf, payload + 4, data_end, parsed)?;
            }
        }
        b"avih" => parse_avih(buf, payload, data_end, parsed),
        b"strh" => parse_strh(buf, payload, data_end, parsed),
        b"strf" => parse_strf(buf, payload, data_end, parsed),
        b"idx1" => parse_idx1(buf, payload, data_end, parsed)?,
        _ if cc[0] == b'i' && cc[1] == b'x' => {
            parse_odml_standard_index(buf, payload, data_end, parsed)?
        }
        _ if is_video_frame_chunk(cc) && size > 0 => {
            parsed.frame_chunks.push((payload as u64, size));
        }
        _ => {}
    }

    padded_chunk_end(pos, size, limit)
}

fn parse_riff_chunks(
    buf: &[u8],
    mut pos: usize,
    limit: usize,
    parsed: &mut AviParse,
) -> Result<()> {
    while pos + 8 <= limit {
        pos = read_chunk(buf, pos, limit, parsed)?;
    }
    Ok(())
}

fn parse_avih(buf: &[u8], payload: usize, data_end: usize, parsed: &mut AviParse) {
    if data_end.saturating_sub(payload) >= 40 {
        parsed.total_frames = r_u32_le(buf, payload + 16);
        // Java AVIReader seeds sizeX/sizeY from the avih dwWidth/dwHeight, then
        // reconciles sizeX against the strf scan-line width below. Keep the
        // avih width separate so strf doesn't clobber it.
        parsed.avih_width = Some(r_u32_le(buf, payload + 32));
        parsed.width = r_u32_le(buf, payload + 32);
        parsed.height = r_u32_le(buf, payload + 36);
    }
    // Mirror Java AVIReader: emit the avih (AVIMAINHEADER) global metadata at the
    // same field offsets it reads from the chunk cursor. Java reads these as
    // signed ints. Require the full 56-byte main header before the last field
    // (Length at offset 52) is read.
    if data_end.saturating_sub(payload) >= 56 {
        let m = &mut parsed.series_metadata;
        m.insert(
            "Microseconds per frame".into(),
            MetadataValue::Int(r_i32_le(buf, payload) as i64),
        );
        m.insert(
            "Max. bytes per second".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 4) as i64),
        );
        // skip 8 (offsets 8..16)
        m.insert(
            "Total frames".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 16) as i64),
        );
        m.insert(
            "Initial frames".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 20) as i64),
        );
        // skip 8 (offsets 24..32); offset 32 is dwWidth (sizeX)
        m.insert(
            "Frame height".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 36) as i64),
        );
        m.insert(
            "Scale factor".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 40) as i64),
        );
        m.insert(
            "Frame rate".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 44) as i64),
        );
        m.insert(
            "Start time".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 48) as i64),
        );
        m.insert(
            "Length".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 52) as i64),
        );
        // Java: addGlobalMeta("Frame width", getSizeX()) — the dwWidth read above.
        m.insert(
            "Frame width".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 32) as i64),
        );
    }
}

fn parse_strh(buf: &[u8], payload: usize, data_end: usize, parsed: &mut AviParse) {
    if data_end.saturating_sub(payload) >= 8 && &buf[payload..payload + 4] == b"vids" {
        parsed.stream_handler = fourcc(buf, payload + 4);
    }
    // Mirror Java AVIReader strh branch: skip 40 bytes of the AVISTREAMHEADER,
    // then read dwQuality and dwSampleSize as signed ints. Require the 48 bytes
    // these two fields span.
    if data_end.saturating_sub(payload) >= 48 {
        parsed.series_metadata.insert(
            "Stream quality".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 40) as i64),
        );
        parsed.series_metadata.insert(
            "Stream sample size".into(),
            MetadataValue::Int(r_i32_le(buf, payload + 44) as i64),
        );
    }
}

fn parse_strf(buf: &[u8], payload: usize, data_end: usize, parsed: &mut AviParse) {
    if data_end.saturating_sub(payload) >= 20 {
        let dib_height = r_i32_le(buf, payload + 8);
        parsed.bmp_width = r_u32_le(buf, payload + 4);
        parsed.width = parsed.bmp_width;
        parsed.height = dib_height.unsigned_abs();
        parsed.top_down = dib_height < 0;
        parsed.bit_count = r_u16_le(buf, payload + 14);
        parsed.compression = fourcc(buf, payload + 16);
        parsed.compression_int = r_u32_le(buf, payload + 16);
        parsed.is_rgb = parsed.bit_count == 24 || parsed.bit_count == 32;

        // Mirror Java AVIReader strf branch: emit the BITMAPINFOHEADER global
        // metadata at the same offsets. biXPelsPerMeter/biYPelsPerMeter are at
        // offsets 24/28; bmpCompression at 16; bmpColorsUsed (biClrUsed) at 32;
        // bmpBitsPerPixel (biBitCount, signed short) at 14. Require the full
        // 40-byte header.
        if data_end.saturating_sub(payload) >= 40 {
            let m = &mut parsed.series_metadata;
            m.insert(
                "Horizontal resolution".into(),
                MetadataValue::Int(r_i32_le(buf, payload + 24) as i64),
            );
            m.insert(
                "Vertical resolution".into(),
                MetadataValue::Int(r_i32_le(buf, payload + 28) as i64),
            );
            m.insert(
                "Bitmap compression value".into(),
                MetadataValue::Int(r_i32_le(buf, payload + 16) as i64),
            );
            m.insert(
                "Number of colors used".into(),
                MetadataValue::Int(r_i32_le(buf, payload + 32) as i64),
            );
            m.insert(
                "Bits per pixel".into(),
                MetadataValue::Int(
                    i16::from_le_bytes([buf[payload + 14], buf[payload + 15]]) as i64
                ),
            );
        }

        // Read the color palette (LUT) that follows the 40-byte header, for
        // <= 8-bit images. biClrUsed is at header offset 32.
        if parsed.bit_count <= 8 && data_end.saturating_sub(payload) >= 40 {
            let mut n_colors = r_u32_le(buf, payload + 32) as usize;
            if n_colors == 0 {
                n_colors = 1usize << parsed.bit_count;
            }
            let pal_start = payload + 40;
            if n_colors > 0 && n_colors <= 256 && pal_start + n_colors * 4 <= data_end {
                let mut red = vec![0u16; 256];
                let mut green = vec![0u16; 256];
                let mut blue = vec![0u16; 256];
                for i in 0..n_colors {
                    let off = pal_start + i * 4;
                    // stored B, G, R, reserved
                    blue[i] = buf[off] as u16;
                    green[i] = buf[off + 1] as u16;
                    red[i] = buf[off + 2] as u16;
                }
                parsed.palette = Some(LookupTable { red, green, blue });
            }
        }
    }
}

fn parse_idx1(buf: &[u8], payload: usize, data_end: usize, parsed: &mut AviParse) -> Result<()> {
    let mut pos = payload;
    while pos + 16 <= data_end {
        let chunk_id = fourcc(buf, pos);
        let offset = r_u32_le(buf, pos + 8) as u64;
        let size = r_u32_le(buf, pos + 12);
        if is_video_frame_chunk(chunk_id) && size > 0 {
            if let Some(frame) = resolve_indexed_frame(buf, parsed, offset, size, 0) {
                parsed.idx1_frames.push(frame);
            }
        }
        pos += 16;
    }
    Ok(())
}

fn parse_odml_standard_index(
    buf: &[u8],
    payload: usize,
    data_end: usize,
    parsed: &mut AviParse,
) -> Result<()> {
    if data_end.saturating_sub(payload) < 24 {
        return Ok(());
    }
    let longs_per_entry = r_u16_le(buf, payload) as usize;
    let index_type = buf[payload + 3];
    if longs_per_entry < 2 || index_type != 1 {
        return Ok(());
    }
    let entries = r_u32_le(buf, payload + 4) as usize;
    let chunk_id = fourcc(buf, payload + 8);
    if !is_video_frame_chunk(chunk_id) {
        return Ok(());
    }
    let base = u64::from_le_bytes([
        buf[payload + 12],
        buf[payload + 13],
        buf[payload + 14],
        buf[payload + 15],
        buf[payload + 16],
        buf[payload + 17],
        buf[payload + 18],
        buf[payload + 19],
    ]);
    let entry_size = longs_per_entry * 4;
    let mut pos = payload + 24;
    for _ in 0..entries {
        if pos + entry_size > data_end {
            break;
        }
        let offset = r_u32_le(buf, pos) as u64;
        let size = r_u32_le(buf, pos + 4) & 0x7fff_ffff;
        if size > 0 {
            if let Some(frame) = resolve_indexed_frame(buf, parsed, offset, size, base) {
                parsed.odml_frames.push(frame);
            }
        }
        pos += entry_size;
    }
    Ok(())
}

fn resolve_indexed_frame(
    buf: &[u8],
    parsed: &AviParse,
    offset: u64,
    size: u32,
    base: u64,
) -> Option<(u64, u32)> {
    let mut candidates = Vec::with_capacity(4);
    if let Some(movi_start) = parsed.movi_data_start {
        candidates.push(movi_start as u64 + offset);
    }
    candidates.push(base + offset);
    candidates.push(offset);
    if offset >= 8 {
        candidates.push(offset - 8);
    }

    for candidate in candidates {
        let chunk_start = candidate as usize;
        if chunk_start + 8 <= buf.len() && is_video_frame_chunk(fourcc(buf, chunk_start)) {
            let chunk_size = r_u32_le(buf, chunk_start + 4);
            if chunk_size > 0 {
                return Some((candidate + 8, chunk_size.min(size)));
            }
        }
        let data_start = chunk_start;
        if data_start >= 8 && data_start <= buf.len() {
            let header = data_start - 8;
            if is_video_frame_chunk(fourcc(buf, header)) {
                let chunk_size = r_u32_le(buf, header + 4);
                if chunk_size > 0 {
                    return Some((data_start as u64, chunk_size.min(size)));
                }
            }
        }
    }
    None
}

// AVI compression codec constants (from the Java AVIReader).
const AVI_MSRLE: u32 = 1;
const AVI_MS_VIDEO: u32 = 1296126531; // "CRAM"
/// Other fourccs for the same Microsoft Video 1 codec (FFmpeg's riff.c tags
/// for AV_CODEC_ID_MSVIDEO1; FFmpeg writes "MSVC"). Java AVIReader accepts only
/// "CRAM"; these are mapped onto AVI_MS_VIDEO when the strf header is read.
const AVI_MS_VIDEO_ALIASES: [&[u8; 4]; 5] = [b"MSVC", b"msvc", b"cram", b"WHAM", b"wham"];
const AVI_JPEG: u32 = 1196444237; // "MJPG"
const AVI_Y8: u32 = 538982489; // "Y800"
const AVI_CINEPAK: u32 = 1684633187; // "cvid"

/// Fixed Huffman table for Motion-JPEG ("AVI1") streams. MJPEG omits the DHT
/// marker; Java AVIReader splices this table into the stream at offset 20.
/// Byte-for-byte copy of `MJPEG_HUFFMAN_TABLE` in AVIReader.java.
const MJPEG_HUFFMAN_TABLE: [u8; 420] = [
    0xff, 0xc4, 1, 0xa2, 0, 0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7,
    8, 9, 10, 11, 1, 0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9,
    10, 11, 0x10, 0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D, 1, 2, 3, 0, 4, 0x11, 5, 0x12,
    0x21, 0x31, 0x41, 6, 0x13, 0x51, 0x61, 7, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 8, 0x23,
    0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 9, 10, 0x16, 0x17,
    0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A,
    0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a,
    0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
    0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
    0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7,
    0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5,
    0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1,
    0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0x11, 0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4,
    0, 1, 2, 0x77, 0, 1, 2, 3, 0x11, 4, 5, 0x21, 0x31, 6, 0x12, 0x41, 0x51, 7, 0x61, 0x71, 0x13,
    0x22, 0x32, 0x81, 8, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 9, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62,
    0x72, 0xd1, 10, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a,
    0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a,
    0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3,
    0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// Decode one JPEG/Motion-JPEG frame's raw chunk bytes.
///
/// Mirrors `AVIReader.uncompress()` for the JPEG case: detects the
/// Motion-JPEG ("AVI1") variant (bytes 6..10), splices in the fixed Huffman
/// table that MJPEG omits, decodes, then converts the YCbCr output back to RGB.
fn decode_jpeg_frame(raw: &[u8]) -> Result<Vec<u8>> {
    // Motion-JPEG ("AVI1") detection: Java AVIReader.uncompress() checks
    // bytes 6..10 == "AVI1". MJPEG omits the DHT (Huffman table) marker,
    // so we splice the fixed MJPEG_HUFFMAN_TABLE into the stream after
    // the first 20 bytes before decoding.
    // Java checks length >= 10 for detection, but the splice copies the
    // first 20 bytes, so require >= 20 to avoid slicing past the buffer.
    let motion_jpeg = raw.len() >= 20 && &raw[6..10] == b"AVI1";

    let decoded = if motion_jpeg {
        let mut fixed = Vec::with_capacity(raw.len() + MJPEG_HUFFMAN_TABLE.len());
        fixed.extend_from_slice(&raw[..20]);
        fixed.extend_from_slice(&MJPEG_HUFFMAN_TABLE);
        fixed.extend_from_slice(&raw[20..]);
        crate::common::codec::decompress_jpeg(&fixed)?
    } else {
        crate::common::codec::decompress_jpeg(raw)?
    };

    if motion_jpeg {
        // Decoded MJPEG output is YCbCr; convert to RGB.
        // See AVIReader.uncompress() (and Wikipedia YCbCr JPEG conversion).
        let mut buf = decoded;
        let mut i = 0;
        while i + 2 < buf.len() {
            let y = buf[i] as f64;
            let cb = buf[i + 1] as f64 - 128.0;
            let cr = buf[i + 2] as f64 - 128.0;

            let red = (y + 1.402 * cr) as i32;
            let green = (y - 0.34414 * cb - 0.71414 * cr) as i32;
            let blue = (y + 1.772 * cb) as i32;

            buf[i] = red.clamp(0, 255) as u8;
            buf[i + 1] = green.clamp(0, 255) as u8;
            buf[i + 2] = blue.clamp(0, 255) as u8;
            i += 3;
        }
        return Ok(buf);
    }

    Ok(decoded)
}

pub struct AviReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    frame_offsets: Vec<(u64, u32)>, // (offset, size) per frame
    bytes_per_pixel: usize,
    /// Stored DIB scan-line stride in bytes (from the strf biWidth padded to a
    /// 4-byte boundary), used to step over per-row padding when the display
    /// width is narrower than the stored scan line.
    stored_row: usize,
    top_down: bool,
    compression: u32,
    bit_count: u16,
    /// Last decoded Cinepak frame (for inter-coded strips) and its index.
    last_cinepak: Option<(u32, Vec<u8>)>,
    /// Java AVIReader `lastImage` / `lastImageNo`: the last decoded MS Video 1
    /// frame (decoder output layout) and its plane index (-1 = none).
    last_image: Option<Vec<u8>>,
    last_image_no: i64,
}

impl AviReader {
    pub fn new() -> Self {
        AviReader {
            path: None,
            meta: None,
            frame_offsets: Vec::new(),
            bytes_per_pixel: 3,
            stored_row: 0,
            top_down: false,
            compression: 0,
            bit_count: 24,
            last_cinepak: None,
            last_image: None,
            last_image_no: -1,
        }
    }
}

impl Default for AviReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for AviReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("avi"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"AVI "
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(BioFormatsError::Io)?;
        let parsed = parse_avi(&buf)?;

        let compression = if AVI_MS_VIDEO_ALIASES.contains(&&parsed.compression) {
            AVI_MS_VIDEO
        } else {
            parsed.compression_int
        };
        // Supported codecs: uncompressed (0), MSRLE, MS_VIDEO, JPEG/MotionJPEG, Y8.
        let supported = matches!(
            compression,
            0 | AVI_MSRLE | AVI_MS_VIDEO | AVI_JPEG | AVI_Y8 | AVI_CINEPAK
        );
        if !supported {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "AVI compressed video stream {} is not supported",
                fourcc_to_string(parsed.compression)
            )));
        }
        // For uncompressed/Y8 we also require a known stream handler.
        if (compression == 0) && !is_raw_handler(parsed.stream_handler) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "AVI compressed video stream {} is not supported",
                fourcc_to_string(parsed.stream_handler)
            )));
        }

        let height = parsed.height;
        let bit_count = parsed.bit_count;
        // Reconcile the display width with Java AVIReader. sizeX is seeded from
        // the avih dwWidth; the strf BITMAPINFOHEADER biWidth drives the stored
        // DIB scan-line stride (rows are padded to a 4-byte boundary). Java then
        // computes effectiveWidth = bmpScanLineSize / (bits/8) and shrinks sizeX
        // to it only if smaller. When there is no avih, sizeX falls back to the
        // bitmap width. The stored scan-line stride is always derived from
        // biWidth so we read the right number of bytes per row.
        let bmp_width = if parsed.bmp_width > 0 {
            parsed.bmp_width
        } else {
            parsed.avih_width.unwrap_or(0)
        };
        let mut width = match parsed.avih_width {
            Some(w) if w > 0 => w,
            _ => bmp_width,
        };
        if bit_count != 0 && bmp_width != 0 {
            // bmpScanLineSize = (bmpWidth + npad) * (bits/8); effective scan-line
            // pixel width = bmpScanLineSize / (bits/8) = bmpWidth + npad.
            let npad = (4 - (bmp_width as usize) % 4) % 4;
            let effective_width = (bmp_width as usize + npad) as u32;
            if effective_width != 0 && effective_width < width {
                width = effective_width;
            }
        }
        if width == 0 || height == 0 {
            return Err(BioFormatsError::InvalidData(
                "AVI: missing or invalid video dimensions".into(),
            ));
        }
        if bit_count == 0 {
            return Err(BioFormatsError::InvalidData(
                "AVI: missing or invalid bit depth".into(),
            ));
        }
        // For uncompressed data only the listed bit depths are supported.
        // Java AVIReader supports 4/8/16/24/32 (see AVIReader.java:717-719).
        if compression == 0 && !matches!(bit_count, 4 | 8 | 16 | 24 | 32) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "AVI uncompressed bit depth {bit_count} is not supported"
            )));
        }
        let frame_offsets = if !parsed.idx1_frames.is_empty() {
            parsed.idx1_frames
        } else if !parsed.odml_frames.is_empty() {
            parsed.odml_frames
        } else {
            parsed.frame_chunks
        };
        if frame_offsets.is_empty() {
            return Err(BioFormatsError::Format(
                "AVI: no uncompressed video frame chunks found".into(),
            ));
        }
        let n_frames = frame_offsets.len() as u32;

        // Output channel count and pixel type.
        // JPEG decodes to 24-bit RGB. MSRLE/MSVideo decode to an 8-bit index
        // plane; with a palette they are indexed single-channel, otherwise the
        // grayscale index is broadcast to RGB (per the Java rgb derivation).
        // Y8 decodes to single-channel 8-bit. 16-bit is UINT16 RGB (BGR swap).
        let palette = parsed.palette.clone();
        // Move the named global metadata out so it can be folded into meta_map
        // below (parsed is immutable and its frame vectors are moved out later).
        let chunk_metadata = parsed.series_metadata;
        let (size_c, pixel_type, out_is_rgb, is_indexed) = if compression == AVI_JPEG {
            // Motion-JPEG. We deliberately do NOT decode frame 0 here to derive
            // sizeC (Java does, but that makes set_id fail on corrupt pixel data
            // and pay a JPEG decode at init). The reader is lazy: metadata is
            // accepted as 3-channel RGB and any decode error surfaces at
            // open_bytes. (Trade-off: grayscale MJPEG is reported as 3-channel.)
            (3u32, PixelType::Uint8, true, false)
        } else if compression == AVI_CINEPAK {
            // Cinepak decodes to 8-bit grayscale or 24-bit RGB.
            if bit_count == 8 {
                (1u32, PixelType::Uint8, false, false)
            } else {
                (3u32, PixelType::Uint8, true, false)
            }
        } else if compression == AVI_MS_VIDEO && bit_count == 16 {
            // MS Video 1 16-bit RGB555 decodes to planar (not interleaved) RGB.
            (3u32, PixelType::Uint8, true, false)
        } else if compression == AVI_MSRLE || compression == AVI_MS_VIDEO {
            if palette.is_some() {
                (1u32, PixelType::Uint8, false, true)
            } else {
                (3u32, PixelType::Uint8, true, false)
            }
        } else if compression == AVI_Y8 {
            (1u32, PixelType::Uint8, false, false)
        } else {
            // Uncompressed.
            match bit_count {
                24 => (3u32, PixelType::Uint8, true, false),
                32 => (4u32, PixelType::Uint8, true, false),
                16 => (3u32, PixelType::Uint16, true, false),
                // <= 8-bit indexed (4-bit and 8-bit) decode to a single-channel
                // UINT8 index plane when a palette is present.
                4 | 8 if palette.is_some() => (1u32, PixelType::Uint8, false, true),
                _ => (1u32, PixelType::Uint8, false, false),
            }
        };

        // Only validate stored frame sizes for raw uncompressed data, where we
        // know the exact expected layout. Sub-byte (4-bit) packing has its own
        // layout, validated in the open_bytes 4-bit path.
        if compression == 0 && bit_count != 16 && bit_count >= 8 {
            let channels = size_c as usize;
            let (_row_bytes, _stored_row, expected_stored) =
                avi_frame_layout(width, height, channels)?;
            for &(offset, stored_size) in &frame_offsets {
                if (stored_size as usize) < expected_stored {
                    return Err(BioFormatsError::InvalidData(format!(
                        "AVI: uncompressed frame chunk is too short: got {stored_size}, expected at least {expected_stored}"
                    )));
                }
                let end = offset.checked_add(expected_stored as u64).ok_or_else(|| {
                    BioFormatsError::InvalidData("AVI: frame offset overflows".into())
                })?;
                if end > buf.len() as u64 {
                    return Err(BioFormatsError::InvalidData(
                        "AVI: uncompressed frame chunk extends past end of file".into(),
                    ));
                }
            }
        }

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        meta_map.insert("format".into(), MetadataValue::String("AVI".into()));
        meta_map.insert(
            "Compression".into(),
            MetadataValue::String(fourcc_to_string(parsed.compression)),
        );
        // Named global metadata gathered by the avih/strh/strf chunk parsers,
        // mirroring Java AVIReader's addGlobalMeta calls.
        for (k, v) in chunk_metadata {
            meta_map.insert(k, v);
        }

        // Java AVIReader places frames on the T axis (sizeT = imageCount,
        // sizeZ = 1) with dimension order XYTCZ.
        self.meta = Some(ImageMetadata {
            size_x: width,
            size_y: height,
            size_z: 1,
            size_c,
            size_t: n_frames,
            pixel_type,
            // Java AVIReader sets bitsPerPixel = bmpBitsPerPixel for <= 8-bit
            // (so 4-bit reports 4); 16/24/32-bit map to 16/8 here.
            bits_per_pixel: if pixel_type == PixelType::Uint16 {
                16
            } else if compression == 0 && bit_count == 4 {
                4
            } else {
                8
            },
            image_count: n_frames,
            dimension_order: DimensionOrder::XYTCZ,
            is_rgb: out_is_rgb,
            // Java AVIReader sets ms0.interleaved = bmpBitsPerPixel != 16
            // before deriving RGB/channel count, so indexed/grayscale AVI can
            // still report interleaved=true.
            is_interleaved: bit_count != 16,
            is_indexed,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata: meta_map,
            lookup_table: if is_indexed { palette } else { None },
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.frame_offsets = frame_offsets;
        self.bytes_per_pixel = size_c as usize;
        // Stored DIB scan-line stride: biWidth padded to a 4-byte boundary,
        // times bytes-per-pixel (bit_count / 8). For sub-byte (4-bit) data this
        // is unused (its own packed layout is handled separately).
        self.stored_row = if compression == 0 && bit_count == 16 && bmp_width != 0 {
            // 16-bit DIB rows are padded to a 4-byte boundary. Java's
            // (bmpWidth + npad) * 2 pads the pixel count instead, which
            // overstates the stride whenever bmpWidth % 4 == 2.
            (bmp_width as usize * 2).div_ceil(4) * 4
        } else if bit_count >= 8 && bmp_width != 0 {
            let npad = (4 - (bmp_width as usize) % 4) % 4;
            (bmp_width as usize + npad) * (bit_count as usize / 8)
        } else {
            0
        };
        self.top_down = parsed.top_down;
        self.compression = compression;
        self.bit_count = bit_count;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.frame_offsets.clear();
        self.top_down = false;
        self.last_cinepak = None;
        self.last_image = None;
        self.last_image_no = -1;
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
                reason: format!("AVI resolution level {level} is not available"),
            });
        }
        if self.compression != AVI_JPEG {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!(
                    "AVI codec {} is not exposed by the compressed extraction API",
                    fourcc_to_string(self.compression.to_le_bytes())
                ),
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
                    color_space: JpegColorSpace::Unknown,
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
                "AVI compressed extraction exposes one frame-sized tile at level 0".into(),
            ));
        }
        if self.compression != AVI_JPEG {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "AVI codec {} is not exposed by the compressed extraction API",
                fourcc_to_string(self.compression.to_le_bytes())
            )));
        }
        if !mode_allowed(preferred_modes, CompressedTileMode::OriginalBytes) {
            return Err(BioFormatsError::UnsupportedFormat(
                "AVI Motion-JPEG frames are available only as original bytes".into(),
            ));
        }
        let (offset, length) = self
            .frame_offsets
            .get(plane_index as usize)
            .copied()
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
                color_space: JpegColorSpace::Unknown,
                subsampling: Some(JpegSubsampling::Other {
                    horizontal: 0,
                    vertical: 0,
                }),
            },
            mode: CompressedTileMode::OriginalBytes,
            bytes: CompressedBytes::FileRange {
                path: self
                    .path
                    .as_ref()
                    .ok_or(BioFormatsError::NotInitialized)?
                    .clone(),
                offset,
                length: length as u64,
            },
        })
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        // Java AVIReader names the single image after the source file.
        if let (Some(img), Some(path)) = (ome.images.first_mut(), self.path.as_ref()) {
            if img.name.is_none() {
                img.name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string);
            }
        }
        Some(ome)
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let width = meta.size_x;
        let height = meta.size_y;
        let channels = meta.size_c as usize;
        let pixel_type = meta.pixel_type;
        let is_rgb = meta.is_rgb;
        let compression = self.compression;
        let bit_count = self.bit_count;
        let top_down = self.top_down;

        // Locate the raw chunk for this frame.
        let (offset, stored_size) = self
            .frame_offsets
            .get(plane_index as usize)
            .copied()
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(BioFormatsError::Io)?;

        // --- compressed codecs ---
        if compression == AVI_CINEPAK {
            let mut raw = vec![0u8; stored_size as usize];
            f.read_exact(&mut raw).map_err(BioFormatsError::Io)?;
            // Inter-coded strips reference the previous decoded frame.
            let prev = match &self.last_cinepak {
                Some((idx, plane)) if *idx + 1 == plane_index => plane.clone(),
                _ => Vec::new(),
            };
            let plane = crate::common::codec::decompress_cinepak(
                &raw,
                width,
                height,
                bit_count as u32,
                &prev,
            )?;
            self.last_cinepak = Some((plane_index, plane.clone()));
            return Ok(plane);
        }

        if compression == AVI_MS_VIDEO {
            // AVIReader.uncompress: reuse/cache the last decoded frame and feed
            // it to the codec as options.previousImage, decoding the frames in
            // between sequentially when it is not the immediate predecessor.
            let no = plane_index as i64;
            let plane = if self.last_image_no == no {
                self.last_image.clone().unwrap_or_default()
            } else {
                let mut previous_image = if self.last_image_no == no - 1 {
                    self.last_image.take()
                } else {
                    None
                };
                if previous_image.is_none() {
                    // Java only walks forward from lastImageNo + 1; a backward
                    // seek would reuse a later frame as the reference, so
                    // restart from frame 0 instead.
                    if self.last_image_no >= no {
                        self.last_image = None;
                        self.last_image_no = -1;
                    }
                    while self.last_image_no < no - 1 {
                        self.open_bytes((self.last_image_no + 1) as u32)?;
                    }
                    previous_image = self.last_image.take();
                }
                let mut raw = vec![0u8; stored_size as usize];
                f.read_exact(&mut raw).map_err(BioFormatsError::Io)?;
                let buf = crate::common::codec::decompress_msvideo(
                    &raw,
                    width,
                    height,
                    bit_count as u32,
                    previous_image.as_deref(),
                )?;
                self.last_image = Some(buf.clone());
                self.last_image_no = no;
                buf
            };
            if bit_count == 16 {
                // 16-bit RGB555: decoder returns planar R,G,B (not interleaved).
                return Ok(plane);
            }
            // 8-bit palettized: decoder returns an index plane.
            if channels == 1 {
                // indexed single-channel
                return Ok(plane);
            }
            // broadcast index/grayscale to interleaved RGB
            let mut out = vec![0u8; plane.len() * 3];
            for (i, &v) in plane.iter().enumerate() {
                out[i * 3] = v;
                out[i * 3 + 1] = v;
                out[i * 3 + 2] = v;
            }
            return Ok(out);
        }

        if compression == AVI_MSRLE {
            let mut raw = vec![0u8; stored_size as usize];
            f.read_exact(&mut raw).map_err(BioFormatsError::Io)?;
            let plane = crate::common::codec::decompress_msrle(&raw, width, height)?;
            if channels == 1 {
                // indexed single-channel
                return Ok(plane);
            }
            // broadcast grayscale to interleaved RGB
            let mut out = vec![0u8; plane.len() * 3];
            for (i, &v) in plane.iter().enumerate() {
                out[i * 3] = v;
                out[i * 3 + 1] = v;
                out[i * 3 + 2] = v;
            }
            return Ok(out);
        }

        if compression == AVI_JPEG {
            let mut raw = vec![0u8; stored_size as usize];
            f.read_exact(&mut raw).map_err(BioFormatsError::Io)?;
            return decode_jpeg_frame(&raw);
        }

        // --- 4-bit uncompressed (sub-byte packed indices) ---
        // Mirrors AVIReader.java:214-231: nibbles are read MSB-first, two per
        // byte, into a single-channel UINT8 index plane. There is no 4-byte row
        // padding here (Java's effectiveWidth == sizeX and bmpScanLineSize == 0
        // for 4-bit), and DIB rows are stored bottom-up.
        if compression == 0 && bit_count == 4 {
            // len = bytes per stored row = sizeX / 2 (Java truncates for odd X).
            let len = width as usize / 2;
            let raw_size = len * height as usize;
            if (stored_size as usize) < raw_size {
                return Err(BioFormatsError::InvalidData(format!(
                    "AVI: 4-bit frame chunk is too short: got {stored_size}, expected at least {raw_size}"
                )));
            }
            let mut raw = vec![0u8; raw_size];
            f.read_exact(&mut raw).map_err(BioFormatsError::Io)?;

            // Output is a single-channel index plane (size_x * size_y), top-down.
            // For odd widths only `len*2` pixels per row are decoded (matching
            // Java's truncation); the trailing pixel stays 0.
            let out_width = width as usize;
            let decoded_per_row = len * 2;
            let mut out = vec![0u8; out_width * height as usize];
            for stored_row in 0..height as usize {
                // DIB rows are bottom-up: stored row 0 is the bottom image row.
                let dst_row = height as usize - 1 - stored_row;
                let src = &raw[stored_row * len..stored_row * len + len];
                let dst = &mut out[dst_row * out_width..dst_row * out_width + decoded_per_row];
                for (i, &byte) in src.iter().enumerate() {
                    // High nibble first (MSB-first readBits), then low nibble.
                    dst[i * 2] = byte >> 4;
                    dst[i * 2 + 1] = byte & 0x0f;
                }
            }
            return Ok(out);
        }

        // --- uncompressed / Y8 ---
        let bytes_per_sample = pixel_type.bytes_per_sample();
        let row_bytes = width as usize * channels * bytes_per_sample;
        // Java AVIReader: npad = bmpWidth % 4; if (npad > 0) npad = 4 - npad;
        // bmpScanLineSize = (bmpWidth + npad) * (bmpBitsPerPixel / 8). The stride
        // is derived from the stored bitmap width (biWidth), which may exceed the
        // display width (sizeX) — the extra columns are row padding we skip.
        // `self.stored_row` carries this stride; fall back to the padded display
        // width if it was not computed (e.g. synthetic single-strf files).
        let stored_bytes_per_pixel = (bit_count as usize) / 8;
        let stored_row = if self.stored_row > 0 {
            self.stored_row
        } else {
            let padded_width = width as usize + (4 - (width as usize) % 4) % 4;
            padded_width * stored_bytes_per_pixel
        };
        let plane_bytes = row_bytes * height as usize;

        let required_size = stored_row * height as usize;
        if (stored_size as usize) < required_size {
            return Err(BioFormatsError::InvalidData(format!(
                "AVI: uncompressed frame chunk is too short: got {stored_size}, expected at least {required_size}"
            )));
        }
        let mut buf = vec![0u8; required_size];
        f.read_exact(&mut buf).map_err(BioFormatsError::Io)?;

        let y8 = compression == AVI_Y8;
        let mut out = vec![0u8; plane_bytes];

        if bit_count == 16 {
            // 16-bit BI_RGB: each stored pixel is one little-endian RGB555
            // value (bit 15 unused). Java AVIReader reports this as UINT16,
            // sizeC = 3, RGB, not interleaved (interleaved = bmpBitsPerPixel
            // != 16) and intends R,G,B order (bgrToRgb), but copies the packed
            // shorts unsplit and misaligned. Here the data matches that
            // metadata: three planar R,G,B UINT16 planes, each 5-bit component
            // scaled to 0..65535.
            let plane = width as usize * height as usize;
            for y in 0..height as usize {
                let src_y = if top_down { y } else { height as usize - 1 - y };
                for xpix in 0..width as usize {
                    let s = src_y * stored_row + xpix * 2;
                    if s + 1 >= buf.len() {
                        break;
                    }
                    let v = u16::from_le_bytes([buf[s], buf[s + 1]]);
                    let r = ((v >> 10) & 0x1f) as u32 * 65535 / 31;
                    let g = ((v >> 5) & 0x1f) as u32 * 65535 / 31;
                    let b = (v & 0x1f) as u32 * 65535 / 31;
                    let p = y * width as usize + xpix;
                    for (c, value) in [r, g, b].into_iter().enumerate() {
                        let dst = (c * plane + p) * 2;
                        out[dst..dst + 2].copy_from_slice(&(value as u16).to_le_bytes());
                    }
                }
            }
            return Ok(out);
        }

        for y in 0..height as usize {
            // Y8 frames are stored top-down; other DIB frames bottom-up.
            let src_y = if top_down || y8 {
                y
            } else {
                height as usize - 1 - y
            };
            let src = src_y * stored_row;
            let dst = y * row_bytes;
            let end = src + row_bytes;
            if end > buf.len() {
                break;
            }
            out[dst..dst + row_bytes].copy_from_slice(&buf[src..end]);
            if is_rgb && channels >= 3 {
                for px in out[dst..dst + row_bytes].chunks_mut(channels) {
                    px.swap(0, 2);
                }
            }
        }
        Ok(out)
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
        let meta = self.meta.as_ref().unwrap();
        let spp = meta.size_c as usize;
        if !meta.is_interleaved && spp > 1 {
            // Planar (16-bit MS Video 1 / uncompressed RGB555): crop each
            // channel plane.
            let plane = full.len() / spp;
            let mut out = Vec::new();
            for c in 0..spp {
                out.extend(crop_full_plane(
                    "AVI",
                    &full[c * plane..(c + 1) * plane],
                    meta,
                    1,
                    x,
                    y,
                    w,
                    h,
                )?);
            }
            return Ok(out);
        }
        crop_full_plane("AVI", &full, meta, spp, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// AVI Writer — uncompressed RGB24 or grayscale
// ═══════════════════════════════════════════════════════════════════════════════

/// AVI writer for exporting image stacks as uncompressed AVI video.
///
/// Supports 8-bit grayscale and 24-bit RGB. Each plane becomes one frame.
pub struct AviWriter {
    meta: Option<ImageMetadata>,
    /// Open output; the header is written in `set_id` and frames are
    /// streamed in `save_bytes`, as Java AVIWriter does.
    out: Option<BufWriter<File>>,
    layout: Option<AviWriterLayout>,
    frames_written: usize,
    fps: u32,
}

impl AviWriter {
    pub fn new() -> Self {
        AviWriter {
            meta: None,
            out: None,
            layout: None,
            frames_written: 0,
            fps: 10,
        }
    }

    /// Set frames per second (default: 10).
    pub fn with_fps(mut self, fps: u32) -> Self {
        self.fps = fps;
        self
    }
}

impl Default for AviWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn write_fourcc(w: &mut impl Write, cc: &[u8; 4]) -> std::io::Result<()> {
    w.write_all(cc)
}
fn write_u32_le(w: &mut impl Write, v: u32) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_u16_le(w: &mut impl Write, v: u16) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

#[derive(Debug)]
struct AviWriterLayout {
    width: u32,
    height: u32,
    row_bytes: usize,
    padded_row: usize,
    padded_frame: u32,
    n_frames: u32,
    strf_size: u32,
    strl_size: u32,
    hdrl_size: u32,
    movi_list_size: u32,
    riff_size: u32,
}

fn avi_u32_size(name: &str, value: u64) -> Result<u32> {
    u32::try_from(value).map_err(|_| {
        BioFormatsError::InvalidData(format!("AVI: {name} exceeds 32-bit RIFF size limit"))
    })
}

fn avi_writer_layout(
    meta: &ImageMetadata,
    is_rgb: bool,
    plane_count: usize,
) -> Result<AviWriterLayout> {
    if meta.size_x > i32::MAX as u32 || meta.size_y > i32::MAX as u32 {
        return Err(BioFormatsError::InvalidData(
            "AVI: width and height must fit signed 32-bit DIB fields".into(),
        ));
    }

    let channels = if is_rgb { 3 } else { 1 };
    let (row_bytes, padded_row, _) = avi_frame_layout(meta.size_x, meta.size_y, channels)?;
    let padded_frame = padded_row
        .checked_mul(meta.size_y as usize)
        .ok_or_else(|| {
            BioFormatsError::InvalidData("AVI: stored frame byte count overflows".into())
        })?;
    let padded_frame = avi_u32_size("stored frame byte count", padded_frame as u64)?;
    let n_frames = avi_u32_size("frame count", plane_count as u64)?;

    let strf_size = if is_rgb { 40u32 } else { 40 + 256 * 4 };
    let strl_size = avi_u32_size("strl LIST size", 4u64 + (8 + 56) + (8 + strf_size as u64))?;
    let hdrl_size = avi_u32_size("hdrl LIST size", 4u64 + (8 + 56) + (8 + strl_size as u64))?;
    let movi_data_size = avi_u32_size(
        "movi data size",
        n_frames as u64 * (8 + padded_frame as u64),
    )?;
    let movi_list_size = avi_u32_size("movi LIST size", 4u64 + movi_data_size as u64)?;
    let riff_size = avi_u32_size(
        "RIFF size",
        4u64 + (8 + hdrl_size as u64) + (8 + movi_list_size as u64),
    )?;

    Ok(AviWriterLayout {
        width: meta.size_x,
        height: meta.size_y,
        row_bytes,
        padded_row,
        padded_frame,
        n_frames,
        strf_size,
        strl_size,
        hdrl_size,
        movi_list_size,
        riff_size,
    })
}

fn validate_avi_writer_metadata(meta: &ImageMetadata) -> Result<bool> {
    if meta.pixel_type != PixelType::Uint8 {
        return Err(BioFormatsError::UnsupportedFormat(
            "AVI writer supports only 8-bit pixel data".into(),
        ));
    }

    let is_rgb = meta.is_rgb;
    if is_rgb {
        if meta.size_c != 3 {
            return Err(BioFormatsError::UnsupportedFormat(
                "AVI writer supports only RGB Uint8 data with 3 channels".into(),
            ));
        }
    } else if meta.size_c.max(1) != 1 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "AVI writer supports grayscale or RGB Uint8 data, got {} non-RGB channels",
            meta.size_c
        )));
    }

    crate::formats::stack_writer::expected_plane_count("AVI", meta)?;
    Ok(is_rgb)
}

impl crate::common::writer::FormatWriter for AviWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("avi"))
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        validate_avi_writer_metadata(meta)?;
        self.meta = Some(meta.clone());
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::expected_plane_len("AVI", meta)?;
        let is_rgb = validate_avi_writer_metadata(meta)?;
        let bpp: u16 = if is_rgb { 24 } else { 8 };
        let expected_planes = crate::formats::stack_writer::expected_plane_count("AVI", meta)?;
        let layout = avi_writer_layout(meta, is_rgb, expected_planes as usize)?;
        let padded_frame = layout.padded_frame;
        let n_frames = layout.n_frames;
        let fps = self.fps;
        let usec_per_frame = if fps > 0 { 1_000_000 / fps } else { 100_000 };

        let f = File::create(path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        let strf_size = layout.strf_size;
        let strl_size = layout.strl_size;
        let hdrl_size = layout.hdrl_size;
        let movi_list_size = layout.movi_list_size;
        let riff_size = layout.riff_size;

        // RIFF header
        write_fourcc(&mut w, b"RIFF").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, riff_size).map_err(BioFormatsError::Io)?;
        write_fourcc(&mut w, b"AVI ").map_err(BioFormatsError::Io)?;

        // LIST hdrl
        write_fourcc(&mut w, b"LIST").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, hdrl_size).map_err(BioFormatsError::Io)?;
        write_fourcc(&mut w, b"hdrl").map_err(BioFormatsError::Io)?;

        // avih (AVIMAINHEADER, 56 bytes)
        write_fourcc(&mut w, b"avih").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, 56).map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, usec_per_frame).map_err(BioFormatsError::Io)?; // dwMicroSecPerFrame
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwMaxBytesPerSec
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwPaddingGranularity
        write_u32_le(&mut w, 0x10).map_err(BioFormatsError::Io)?; // dwFlags (AVIF_HASINDEX)
        write_u32_le(&mut w, n_frames).map_err(BioFormatsError::Io)?; // dwTotalFrames
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwInitialFrames
        write_u32_le(&mut w, 1).map_err(BioFormatsError::Io)?; // dwStreams
        write_u32_le(&mut w, padded_frame).map_err(BioFormatsError::Io)?; // dwSuggestedBufferSize
        write_u32_le(&mut w, layout.width).map_err(BioFormatsError::Io)?; // dwWidth
        write_u32_le(&mut w, layout.height).map_err(BioFormatsError::Io)?; // dwHeight
        w.write_all(&[0u8; 16]).map_err(BioFormatsError::Io)?; // dwReserved[4]

        // LIST strl
        write_fourcc(&mut w, b"LIST").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, strl_size).map_err(BioFormatsError::Io)?;
        write_fourcc(&mut w, b"strl").map_err(BioFormatsError::Io)?;

        // strh (AVISTREAMHEADER, 56 bytes)
        write_fourcc(&mut w, b"strh").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, 56).map_err(BioFormatsError::Io)?;
        write_fourcc(&mut w, b"vids").map_err(BioFormatsError::Io)?; // fccType
        write_fourcc(&mut w, b"DIB ").map_err(BioFormatsError::Io)?; // fccHandler (uncompressed)
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwFlags
        write_u16_le(&mut w, 0).map_err(BioFormatsError::Io)?; // wPriority
        write_u16_le(&mut w, 0).map_err(BioFormatsError::Io)?; // wLanguage
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwInitialFrames
        write_u32_le(&mut w, 1).map_err(BioFormatsError::Io)?; // dwScale
        write_u32_le(&mut w, fps).map_err(BioFormatsError::Io)?; // dwRate
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwStart
        write_u32_le(&mut w, n_frames).map_err(BioFormatsError::Io)?; // dwLength
        write_u32_le(&mut w, padded_frame).map_err(BioFormatsError::Io)?; // dwSuggestedBufferSize
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwQuality
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // dwSampleSize
        w.write_all(&[0u8; 8]).map_err(BioFormatsError::Io)?; // rcFrame

        // strf (BITMAPINFOHEADER, 40 bytes + optional palette)
        write_fourcc(&mut w, b"strf").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, strf_size).map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, 40).map_err(BioFormatsError::Io)?; // biSize
        write_u32_le(&mut w, layout.width).map_err(BioFormatsError::Io)?; // biWidth
        write_u32_le(&mut w, layout.height).map_err(BioFormatsError::Io)?; // biHeight (positive = bottom-up)
        write_u16_le(&mut w, 1).map_err(BioFormatsError::Io)?; // biPlanes
        write_u16_le(&mut w, bpp).map_err(BioFormatsError::Io)?; // biBitCount
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // biCompression = BI_RGB
        write_u32_le(&mut w, padded_frame).map_err(BioFormatsError::Io)?; // biSizeImage
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // biXPelsPerMeter
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // biYPelsPerMeter
        write_u32_le(&mut w, if is_rgb { 0 } else { 256 }).map_err(BioFormatsError::Io)?; // biClrUsed
        write_u32_le(&mut w, 0).map_err(BioFormatsError::Io)?; // biClrImportant
                                                               // Grayscale palette
        if !is_rgb {
            for i in 0u16..256 {
                let b = i as u8;
                w.write_all(&[b, b, b, 0]).map_err(BioFormatsError::Io)?; // BGRA
            }
        }

        // LIST movi
        write_fourcc(&mut w, b"LIST").map_err(BioFormatsError::Io)?;
        write_u32_le(&mut w, movi_list_size).map_err(BioFormatsError::Io)?;
        write_fourcc(&mut w, b"movi").map_err(BioFormatsError::Io)?;

        self.out = Some(w);
        self.layout = Some(layout);
        self.frames_written = 0;
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "AVI",
            meta,
            self.frames_written,
            plane_index,
            data.len(),
        )?;
        let layout = self.layout.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let w = self.out.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let is_rgb = meta.is_rgb;
        let height = meta.size_y;
        let row_bytes = layout.row_bytes;
        let padded_row = layout.padded_row;
        let padded_frame = layout.padded_frame;
        let pad_bytes = padded_row - row_bytes;
        let pad = vec![0u8; pad_bytes];
        let plane: std::borrow::Cow<'_, [u8]> = if is_rgb {
            crate::common::writer::to_interleaved_samples(meta, data)?.into()
        } else {
            data.into()
        };
        write_fourcc(w, b"00db").map_err(BioFormatsError::Io)?; // uncompressed frame
        write_u32_le(w, padded_frame).map_err(BioFormatsError::Io)?;
        // AVI stores rows bottom-up
        for y in (0..height as usize).rev() {
            let offset = y * row_bytes;
            let end = (offset + row_bytes).min(plane.len());
            if is_rgb {
                let mut row = vec![0u8; row_bytes];
                if offset < plane.len() {
                    row[..end - offset].copy_from_slice(&plane[offset..end]);
                }
                for px in row.chunks_mut(3) {
                    px.swap(0, 2);
                }
                w.write_all(&row).map_err(BioFormatsError::Io)?;
            } else if offset < plane.len() {
                w.write_all(&plane[offset..end])
                    .map_err(BioFormatsError::Io)?;
                if end - offset < row_bytes {
                    w.write_all(&vec![0u8; row_bytes - (end - offset)])
                        .map_err(BioFormatsError::Io)?;
                }
            } else {
                w.write_all(&vec![0u8; row_bytes])
                    .map_err(BioFormatsError::Io)?;
            }
            if pad_bytes > 0 {
                w.write_all(&pad).map_err(BioFormatsError::Io)?;
            }
        }
        self.frames_written += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let w = self.out.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("AVI", meta, self.frames_written)?;
        w.flush().map_err(BioFormatsError::Io)?;
        self.meta = None;
        self.out = None;
        self.layout = None;
        self.frames_written = 0;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gray_meta(width: u32, height: u32) -> ImageMetadata {
        ImageMetadata {
            size_x: width,
            size_y: height,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            ..ImageMetadata::default()
        }
    }

    /// Build a minimal RIFF/AVI buffer with an avih main header, a vids strh
    /// stream header, and a strf BITMAPINFOHEADER, so the chunk parsers run and
    /// populate the named global metadata. Sizes are RIFF/LIST aware.
    fn synthetic_avi() -> Vec<u8> {
        fn chunk(cc: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(cc);
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(body);
            if body.len() % 2 == 1 {
                v.push(0);
            }
            v
        }
        fn list(fcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut inner = Vec::new();
            inner.extend_from_slice(fcc);
            inner.extend_from_slice(body);
            chunk(b"LIST", &inner)
        }

        // avih (AVIMAINHEADER), 56 bytes.
        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&41666i32.to_le_bytes()); // Microseconds per frame
        avih[4..8].copy_from_slice(&1_000_000i32.to_le_bytes()); // Max bytes/sec
        avih[16..20].copy_from_slice(&7i32.to_le_bytes()); // Total frames
        avih[20..24].copy_from_slice(&3i32.to_le_bytes()); // Initial frames
        avih[32..36].copy_from_slice(&320i32.to_le_bytes()); // dwWidth -> Frame width
        avih[36..40].copy_from_slice(&240i32.to_le_bytes()); // dwHeight -> Frame height
        avih[40..44].copy_from_slice(&1i32.to_le_bytes()); // Scale factor
        avih[44..48].copy_from_slice(&30i32.to_le_bytes()); // Frame rate
        avih[48..52].copy_from_slice(&0i32.to_le_bytes()); // Start time
        avih[52..56].copy_from_slice(&7i32.to_le_bytes()); // Length

        // strh (AVISTREAMHEADER), 56 bytes, vids stream.
        let mut strh = vec![0u8; 56];
        strh[0..4].copy_from_slice(b"vids");
        strh[4..8].copy_from_slice(b"DIB ");
        strh[40..44].copy_from_slice(&5000i32.to_le_bytes()); // Stream quality
        strh[44..48].copy_from_slice(&12345i32.to_le_bytes()); // Stream sample size

        // strf (BITMAPINFOHEADER), 40 bytes, 24-bit uncompressed.
        let mut strf = vec![0u8; 40];
        strf[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
        strf[4..8].copy_from_slice(&320i32.to_le_bytes()); // biWidth
        strf[8..12].copy_from_slice(&240i32.to_le_bytes()); // biHeight
        strf[14..16].copy_from_slice(&24i16.to_le_bytes()); // biBitCount -> Bits per pixel
        strf[16..20].copy_from_slice(&0u32.to_le_bytes()); // biCompression
        strf[24..28].copy_from_slice(&2835i32.to_le_bytes()); // biXPelsPerMeter -> Horizontal resolution
        strf[28..32].copy_from_slice(&2836i32.to_le_bytes()); // biYPelsPerMeter -> Vertical resolution
        strf[32..36].copy_from_slice(&0i32.to_le_bytes()); // biClrUsed -> Number of colors used

        let mut strl_body = Vec::new();
        strl_body.extend_from_slice(&chunk(b"strh", &strh));
        strl_body.extend_from_slice(&chunk(b"strf", &strf));

        let mut hdrl_body = Vec::new();
        hdrl_body.extend_from_slice(&chunk(b"avih", &avih));
        hdrl_body.extend_from_slice(&list(b"strl", &strl_body));

        let hdrl = list(b"hdrl", &hdrl_body);

        let mut riff_body = Vec::new();
        riff_body.extend_from_slice(b"AVI ");
        riff_body.extend_from_slice(&hdrl);

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_body.len() as u32).to_le_bytes());
        out.extend_from_slice(&riff_body);
        out
    }

    #[test]
    fn avi_parses_avih_strh_strf_global_metadata() {
        let buf = synthetic_avi();
        let parsed = parse_avi(&buf).expect("synthetic AVI should parse");
        let m = &parsed.series_metadata;

        let get = |k: &str| match m.get(k) {
            Some(MetadataValue::Int(v)) => *v,
            other => panic!("missing or non-int key {k:?}: {other:?}"),
        };

        // avih (Java avih branch)
        assert_eq!(get("Microseconds per frame"), 41666);
        assert_eq!(get("Max. bytes per second"), 1_000_000);
        assert_eq!(get("Total frames"), 7);
        assert_eq!(get("Initial frames"), 3);
        assert_eq!(get("Frame width"), 320);
        assert_eq!(get("Frame height"), 240);
        assert_eq!(get("Scale factor"), 1);
        assert_eq!(get("Frame rate"), 30);
        assert_eq!(get("Start time"), 0);
        assert_eq!(get("Length"), 7);

        // strh (Java strh branch)
        assert_eq!(get("Stream quality"), 5000);
        assert_eq!(get("Stream sample size"), 12345);

        // strf / BITMAPINFOHEADER (Java strf branch)
        assert_eq!(get("Horizontal resolution"), 2835);
        assert_eq!(get("Vertical resolution"), 2836);
        assert_eq!(get("Bitmap compression value"), 0);
        assert_eq!(get("Number of colors used"), 0);
        assert_eq!(get("Bits per pixel"), 24);
    }

    #[test]
    fn avi_writer_layout_rejects_dimensions_outside_dib_i32() {
        let err = avi_writer_layout(&gray_meta(i32::MAX as u32 + 1, 1), false, 1)
            .expect_err("oversized DIB dimensions must be rejected");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("signed 32-bit DIB")
        ));
    }

    #[test]
    fn avi_writer_layout_rejects_frame_larger_than_riff_chunk() {
        let err = avi_writer_layout(&gray_meta(i32::MAX as u32, 3), false, 1)
            .expect_err("frame chunk larger than RIFF u32 must be rejected");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("stored frame byte count")
        ));
    }

    #[test]
    fn avi_writer_layout_rejects_movi_list_larger_than_riff_chunk() {
        let err = avi_writer_layout(&gray_meta(1, 1), false, u32::MAX as usize)
            .expect_err("movi LIST larger than RIFF u32 must be rejected");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("movi data size")
        ));
    }
}
