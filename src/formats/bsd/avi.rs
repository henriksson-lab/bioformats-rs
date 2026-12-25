//! AVI video format reader (RIFF container).
//!
//! Reads individual frames from AVI files as image planes.
//! Supports uncompressed RGB24 and grayscale AVI streams.
//!
//! RIFF structure:
//!   "RIFF" + size(u32 LE) + "AVI " + chunks...
//!   LIST "hdrl" > "avih" (AVIMAINHEADER) > LIST "strl" > "strh"/"strf"
//!   LIST "movi" > "00dc"/"00db" frame chunks

use crate::common::io::InputFile;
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
    // DIB rows align the byte count to a DWORD, including for 24-bit RGB.
    let stored_row = row_bytes.checked_next_multiple_of(4).ok_or_else(|| {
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
    must_use_index: bool,
    bit_count: u16,
    compression: [u8; 4],
    compression_int: u32,
    stream_handler: [u8; 4],
    stream_count: usize,
    multiple_video_streams: bool,
    video_stream: Option<usize>,
    // Cumulative physical, idx1 and OpenDML frame counts per RIFF.
    segments: Vec<[usize; 3]>,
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

    fn is_video_frame(&self, cc: [u8; 4]) -> bool {
        cc[0].is_ascii_digit()
            && cc[1].is_ascii_digit()
            && cc[2] == b'd'
            && matches!(cc[3], b'b' | b'c')
            && self
                .video_stream
                .is_none_or(|stream| stream == usize::from((cc[0] - b'0') * 10 + (cc[1] - b'0')))
    }

    fn take_frames(&mut self) -> Vec<(u64, u32)> {
        // A legacy index may include repeated frames, so its length alone
        // cannot tell us whether it covers an AVIX continuation.
        let mut frames = Vec::new();
        let mut start = [0; 3];
        for mut end in self.segments.iter().copied() {
            let count = end[0] - start[0];
            // An ix## chunk in a later AVIX can index earlier RIFF data.
            // Consume those entries with the segment containing the pixels
            // so its physical frames are not emitted a second time.
            end[2] = end[2].max(start[2]);
            if count > 0 {
                let last = self.frame_chunks[end[0] - 1].0;
                while let Some(&(offset, _)) = self.odml_frames.get(end[2]) {
                    if offset == 0 || offset > last {
                        break;
                    }
                    end[2] += 1;
                }
            }
            // Edited movies can deliberately omit stored frames. A
            // validated shorter index is authoritative if marked mandatory
            // or if it gives the frame count declared for the first RIFF.
            let covers = |n: usize| {
                n > 0
                    && (n >= count
                        || self.must_use_index
                        || (start[0] == 0 && n == self.total_frames as usize))
            };
            let select = if covers(end[1] - start[1]) {
                1
            } else if covers(end[2] - start[2]) {
                2
            } else {
                0
            };
            let source = match select {
                1 => &mut self.idx1_frames,
                2 => &mut self.odml_frames,
                _ => &mut self.frame_chunks,
            };
            if self.segments.len() == 1 {
                return std::mem::take(source);
            }
            frames.extend_from_slice(&source[start[select]..end[select]]);
            start = end;
        }
        frames
    }
}

#[cfg(test)]
fn parse_avi(buf: &[u8]) -> Result<AviParse> {
    parse_avi_stream(&mut std::io::Cursor::new(buf), buf.len() as u64)
}

fn parse_avi_stream(file: &mut (impl Read + Seek), len: u64) -> Result<AviParse> {
    let mut header = [0; 12];
    if len < 12 {
        return Err(BioFormatsError::Format("Not an AVI RIFF file".into()));
    }
    file.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"AVI " {
        return Err(BioFormatsError::Format("Not an AVI RIFF file".into()));
    }
    let mut parsed = AviParse::new();
    let mut pos = 0u64;
    loop {
        // OpenDML splits long movies across a first AVI RIFF followed by
        // AVIX RIFFs. The legacy idx1 usually describes only the first.
        let size = u64::from(r_u32_le(&header, 4));
        let end = pos.saturating_add(8 + size).min(len);
        let checked = |offset| {
            usize::try_from(offset)
                .map_err(|_| BioFormatsError::Format("AVI RIFF size overflow".into()))
        };
        parse_riff_chunks(file, checked(pos + 12)?, checked(end)?, &mut parsed)?;
        parsed.segments.push([
            parsed.frame_chunks.len(),
            parsed.idx1_frames.len(),
            parsed.odml_frames.len(),
        ]);
        pos = end.saturating_add(size & 1);
        if len.saturating_sub(pos) < 12 {
            break;
        }
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut header)?;
        if &header[..4] != b"RIFF" || &header[8..] != b"AVIX" {
            break;
        }
    }
    Ok(parsed)
}

// Visit chunks in physical order. Only the headers, palette and frame
// offsets are needed to open an AVI, even for a multi-gigabyte movi list.
fn parse_riff_chunks(
    file: &mut (impl Read + Seek),
    mut pos: usize,
    limit: usize,
    parsed: &mut AviParse,
) -> Result<()> {
    // strh selects the type of the following strf within this strl.
    // Headerless fixtures and older files may omit strh altogether.
    let mut video_stream = true;
    while limit.saturating_sub(pos) >= 8 {
        file.seek(SeekFrom::Start(pos as u64))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let cc = fourcc(&header, 0);
        let size = r_u32_le(&header, 4);
        let payload = pos + 8;
        let end = chunk_end(payload, size, limit)?;
        match &cc {
            b"LIST" | b"RIFF" if size >= 4 => {
                let mut kind = [0; 4];
                file.read_exact(&mut kind)?;
                if &kind == b"movi" {
                    parsed.movi_data_start = Some(payload + 4);
                    parsed.movi_data_end = Some(end);
                }
                parse_riff_chunks(file, payload + 4, end, parsed)?;
            }
            b"avih" | b"strh" | b"strf" => {
                let mut buf = [0; 40 + 256 * 4];
                let n = (size as usize).min(buf.len());
                file.read_exact(&mut buf[..n])?;
                match &cc {
                    b"avih" => parse_avih(&buf, 0, n, parsed),
                    b"strh" => {
                        // This reader exposes one video stream. Number all
                        // streams, including audio, as the chunk IDs do.
                        let stream = parsed.stream_count;
                        parsed.stream_count += 1;
                        let video = n < 4 || &buf[..4] == b"vids";
                        parsed.multiple_video_streams |= video && parsed.video_stream.is_some();
                        video_stream = video && parsed.video_stream.is_none();
                        if video_stream {
                            parsed.video_stream = Some(stream);
                            parse_strh(&buf, 0, n, parsed);
                        }
                    }
                    _ if video_stream => parse_strf(&buf, 0, n, parsed),
                    _ => {}
                }
            }
            b"idx1" => {
                let first = parsed.idx1_frames.len();
                let mut entry = [0; 16];
                let mut entries = std::io::BufReader::new(file.by_ref().take(u64::from(size)));
                for _ in 0..size / 16 {
                    entries.read_exact(&mut entry)?;
                    if parsed.is_video_frame(fourcc(&entry, 0)) {
                        let offset = u64::from(r_u32_le(&entry, 8));
                        let len = r_u32_le(&entry, 12);
                        parsed.idx1_frames.push((offset, len));
                    }
                }
                let physical = parsed.segments.last().map_or(0, |end| end[0]);
                let frames = &parsed.frame_chunks[physical..];
                let entries = &mut parsed.idx1_frames[first..];
                // The standard origin is the movi FOURCC, four bytes
                // before the first chunk header. Also accept indexes
                // relative to the first header or absolute file offsets.
                let start = parsed.movi_data_start.unwrap_or(4) as u64;
                let origins = [start + 4, start + 8, 8, start - 4, start, 0];
                if !resolve_index(frames, entries, &origins) {
                    parsed.idx1_frames.truncate(first);
                }
            }
            [b'i', b'x', _, _] if size >= 24 => {
                let mut index = [0; 24];
                file.read_exact(&mut index)?;
                let stride = usize::from(r_u16_le(&index, 0)) * 4;
                if stride >= 8 && index[3] == 1 && parsed.is_video_frame(fourcc(&index, 8)) {
                    let first = parsed.odml_frames.len();
                    let base = u64::from_le_bytes(index[12..20].try_into().unwrap());
                    let count = (r_u32_le(&index, 4) as usize).min((size as usize - 24) / stride);
                    // Standard indexes use 8-byte entries. Field indexes
                    // append a third DWORD. Read complete entries in batches
                    // rather than issuing one read (and a seek) per frame.
                    let batch = count.min((8192 / stride).max(1));
                    let mut buf = vec![0; batch * stride];
                    let mut remaining = count;
                    while remaining > 0 {
                        let n = remaining.min(batch);
                        let entries = &mut buf[..n * stride];
                        file.read_exact(entries)?;
                        for entry in entries.chunks_exact(stride) {
                            let offset = u64::from(r_u32_le(entry, 0));
                            let len = r_u32_le(entry, 4) & 0x7fff_ffff;
                            parsed.odml_frames.push((offset, len));
                        }
                        remaining -= n;
                    }
                    // OpenDML offsets normally point to payloads.
                    let origins = [base, base.saturating_add(8)];
                    if !resolve_index(
                        &parsed.frame_chunks,
                        &mut parsed.odml_frames[first..],
                        &origins,
                    ) {
                        parsed.odml_frames.truncate(first);
                    }
                }
            }
            _ if parsed.is_video_frame(cc) => {
                parsed.frame_chunks.push((payload as u64, size));
            }
            _ => {}
        }
        pos = padded_chunk_end(pos, size, limit)?;
    }
    Ok(())
}

fn parse_avih(buf: &[u8], payload: usize, data_end: usize, parsed: &mut AviParse) {
    if data_end.saturating_sub(payload) >= 40 {
        parsed.must_use_index = r_u32_le(buf, payload + 12) & 0x20 != 0; // AVIF_MUSTUSEINDEX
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

// Use a single offset convention for the entire index. An offset computed
// with the wrong convention can still land on another valid frame, especially
// for short fixed-size frames or adjacent zero-length chunks.
fn resolve_index(physical: &[(u64, u32)], entries: &mut [(u64, u32)], origins: &[u64]) -> bool {
    let lookup = |origin: u64, offset: u64| {
        let start = origin.checked_add(offset)?;
        physical.binary_search_by_key(&start, |frame| frame.0).ok()
    };
    let Some(&origin) = origins.iter().find(|&&base| {
        entries.iter().all(|&(offset, len)| {
            len == 0 || lookup(base, offset).is_some_and(|i| physical[i].1 > 0)
        })
    }) else {
        return false;
    };
    let mut following: Option<usize> = None;
    let mut last_offset = 0;
    let mut unlocated = false;
    for entry in entries.iter_mut() {
        let mut index = lookup(origin, entry.0);
        if entry.1 == 0 {
            // An empty chunk can be the last frame in a RIFF. If the
            // index omits its offset, check the chunk following the prior
            // indexed frame before assigning the drop to the next AVIX.
            index = index
                .filter(|&i| physical[i].1 == 0)
                .or_else(|| following.filter(|&i| physical.get(i).is_some_and(|v| v.1 == 0)));
        }
        if let Some(i) = index {
            let (start, size) = physical[i];
            *entry = (start, size.min(entry.1));
            following = Some(i + 1);
            last_offset = start;
        } else {
            entry.0 = 0;
            following = None;
            unlocated = true;
        }
    }
    if unlocated {
        // Drops with no physical chunk belong with the next indexed
        // frame, or the last available offset for a trailing hold.
        for entry in entries.iter_mut().rev() {
            if entry.0 == 0 {
                entry.0 = last_offset;
            } else {
                last_offset = entry.0;
            }
        }
    }
    true
}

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
/// AVI1 streams can omit the default Huffman tables. Insert them after
/// the variable-length APP0 marker, before any stream-specific overrides.
/// The JPEG decoder already converts YCbCr to RGB.
fn decode_jpeg_frame(raw: &[u8]) -> Result<Vec<u8>> {
    if raw.starts_with(&[0xff, 0xd8, 0xff, 0xe0]) && raw.get(6..10) == Some(b"AVI1") {
        let end = 4 + usize::from(u16::from_be_bytes([raw[4], raw[5]]));
        if (10..=raw.len()).contains(&end) {
            let mut fixed = Vec::with_capacity(raw.len() + MJPEG_HUFFMAN_TABLE.len());
            fixed.extend_from_slice(&raw[..end]);
            fixed.extend_from_slice(&MJPEG_HUFFMAN_TABLE);
            fixed.extend_from_slice(&raw[end..]);
            return crate::common::codec::decode_jpeg(&fixed, 1, true);
        }
    }
    crate::common::codec::decompress_jpeg(raw)
}

pub struct AviReader {
    file: Option<InputFile>,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    frame_offsets: Vec<(u64, u32)>, // (offset, size) per frame
    /// Stored DIB scan-line stride in bytes (from the strf biWidth padded to a
    /// 4-byte boundary), used to step over per-row padding when the display
    /// width is narrower than the stored scan line.
    stored_row: usize,
    top_down: bool,
    compression: u32,
    bit_count: u16,
    /// Last decoded reference frame, before palette or RGB expansion.
    last_image: Option<(u32, Vec<u8>)>,
    cinepak: crate::common::codec::CinepakState,
}

impl AviReader {
    fn read_raw_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let &(offset, _) = self
            .frame_offsets
            .get(plane_index as usize)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
        crate::common::region::validate_region("AVI", meta.size_x, meta.size_y, x, y, w, h)?;
        let top_down = self.top_down || self.compression == AVI_Y8;
        let first = if top_down { y } else { meta.size_y - y - h };
        let bits = if self.compression == AVI_Y8 {
            8
        } else {
            self.bit_count as usize
        };
        let x = x as usize;
        let width = w as usize;
        let height = h as usize;
        let (skip, row) = if bits == 4 {
            (x / 2, (x % 2 + width).div_ceil(2))
        } else {
            (x * (bits / 8), width * (bits / 8))
        };
        // set_id checked the entire stored frame against the chunk and file sizes.
        let stride = self.stored_row as u64;
        let start = offset + u64::from(first) * stride + skip as u64;
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let mut buf = vec![0; row * height];
        crate::common::io::read_raw_rows(file, start, stride, row, &mut buf)?;
        if !top_down {
            for y in 0..height / 2 {
                let (head, tail) = buf.split_at_mut((height - 1 - y) * row);
                head[y * row..(y + 1) * row].swap_with_slice(&mut tail[..row]);
            }
        }
        if bits == 4 || bits == 16 {
            let len = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(if bits == 4 { 1 } else { 6 }))
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(|| {
                    BioFormatsError::InvalidData("AVI: decoded frame size overflows".into())
                })?;
            let mut out = vec![0; len];
            if bits == 4 {
                // High nibble first, including the final pixel of an odd-width row.
                for (src, dst) in buf.chunks_exact(row).zip(out.chunks_exact_mut(width)) {
                    for (i, pixel) in dst.iter_mut().enumerate() {
                        let j = x % 2 + i;
                        *pixel = if j % 2 == 0 {
                            src[j / 2] >> 4
                        } else {
                            src[j / 2] & 15
                        };
                    }
                }
            } else {
                // BI_RGB stores little-endian RGB555. Return planar UINT16.
                for (i, pixel) in buf.as_chunks::<2>().0.iter().enumerate() {
                    let v = u16::from_le_bytes([pixel[0], pixel[1]]);
                    for (c, shift) in [10, 5, 0].into_iter().enumerate() {
                        let value = (((v >> shift) & 31) as u32 * 65535 / 31) as u16;
                        let dst = (c * width * height + i) * 2;
                        out[dst..dst + 2].copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
            return Ok(out);
        }
        if bits >= 24 {
            for px in buf.chunks_exact_mut(bits / 8) {
                px.swap(0, 2);
            }
        }
        Ok(buf)
    }

    pub fn new() -> Self {
        AviReader {
            file: None,
            path: None,
            meta: None,
            frame_offsets: Vec::new(),
            stored_row: 0,
            top_down: false,
            compression: 0,
            bit_count: 24,
            last_image: None,
            cinepak: Default::default(),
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
        let mut f = InputFile::open(path)?;
        let file_len = f.len()?;
        let mut parsed = parse_avi_stream(&mut f, file_len)?;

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
        // A display rectangle may be narrower than the stored bitmap.
        let bmp_width = if parsed.bmp_width > 0 {
            parsed.bmp_width
        } else {
            parsed.avih_width.unwrap_or(0)
        };
        // FFmpeg can populate avih from a different video stream. Use
        // both dimensions from the selected stream's bitmap in that case.
        let mut width = match parsed.avih_width {
            Some(w) if w > 0 && !parsed.multiple_video_streams => w,
            _ => bmp_width,
        };
        if matches!(compression, 0 | AVI_Y8) {
            width = width.min(bmp_width);
        } else if bit_count != 0 && bmp_width != 0 {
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
        let mut frame_offsets = parsed.take_frames();
        // Empty frames and repeated references to the preceding packet
        // both hold its image. Independent samples can share a byte range.
        // Delta codecs can reuse the decoded reference without seeking
        // backwards and applying the packet twice.
        let independent = matches!(compression, 0 | AVI_Y8 | AVI_JPEG);
        let mut previous = None;
        frame_offsets.retain_mut(|frame| {
            if frame.1 != 0 && previous != Some(*frame) {
                previous = Some(*frame);
            } else if let Some(last) = previous {
                if independent {
                    *frame = last;
                } else {
                    frame.1 = 0;
                }
            } else {
                return false;
            }
            true
        });
        if frame_offsets.is_empty() {
            return Err(BioFormatsError::Format(
                "AVI: no uncompressed video frame chunks found".into(),
            ));
        }
        let n_frames = frame_offsets.len() as u32;

        // Output channel count and pixel type.
        // JPEG decodes to grayscale or RGB. MSRLE/MSVideo decode to an 8-bit index
        // plane; with a palette they are indexed single-channel, otherwise the
        // grayscale index is broadcast to RGB (per the Java rgb derivation).
        // Y8 decodes to single-channel 8-bit. 16-bit is UINT16 RGB (BGR swap).
        let palette = parsed.palette.clone();
        // Move the named global metadata out so it can be folded into meta_map
        // below (parsed is immutable and its frame vectors are moved out later).
        let chunk_metadata = parsed.series_metadata;
        let (size_c, pixel_type, out_is_rgb, is_indexed) = if compression == AVI_JPEG {
            // Read only the frame header. Keep pixel errors lazy and use
            // the usual RGB layout if a damaged header cannot be probed.
            let (offset, length) = frame_offsets[0];
            f.seek(SeekFrom::Start(offset))?;
            let mut probe = Vec::new();
            let mut remaining = length as usize;
            let grayscale = loop {
                let n = remaining.min(probe.len().max(4096));
                if n == 0 {
                    break false;
                }
                let start = probe.len();
                probe.resize(start + n, 0);
                f.read_exact(&mut probe[start..])?;
                if let Ok(info) = crate::common::codec::jpeg_info(&probe) {
                    break info.components == 1;
                }
                remaining -= n;
            };
            if grayscale {
                (1u32, PixelType::Uint8, false, false)
            } else {
                (3u32, PixelType::Uint8, true, false)
            }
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

        let mut stored_row = 0;
        if matches!(compression, 0 | AVI_Y8) {
            let bits = if compression == AVI_Y8 { 8 } else { bit_count };
            let packed = (u64::from(bmp_width) * u64::from(bits)).div_ceil(8);
            let mut stride = packed.next_multiple_of(4);
            let exact = |row: u64| {
                frame_offsets
                    .iter()
                    .all(|&(_, n)| Some(u64::from(n)) == row.checked_mul(u64::from(height)))
            };
            // Some 4-bit/Y8 files use tight rows. Earlier RGB writers padded
            // the pixel count before multiplying by the channel count.
            if (bits == 4 || compression == AVI_Y8) && exact(packed) {
                stride = packed;
            } else if bits == 24 {
                let legacy = u64::from(bmp_width).next_multiple_of(4) * 3;
                if exact(legacy) {
                    stride = legacy;
                }
            }
            let expected_stored = stride
                .checked_mul(u64::from(height))
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    BioFormatsError::InvalidData("AVI: stored frame byte count overflows".into())
                })?;
            stored_row = stride as usize;
            for &(offset, stored_size) in &frame_offsets {
                if (stored_size as usize) < expected_stored {
                    return Err(BioFormatsError::InvalidData(format!(
                        "AVI: uncompressed frame chunk is too short: got {stored_size}, expected at least {expected_stored}"
                    )));
                }
                let end = offset.checked_add(expected_stored as u64).ok_or_else(|| {
                    BioFormatsError::InvalidData("AVI: frame offset overflows".into())
                })?;
                if end > file_len {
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
        self.file = Some(f);
        self.frame_offsets = frame_offsets;
        self.stored_row = stored_row;
        self.top_down = parsed.top_down;
        self.compression = compression;
        self.bit_count = bit_count;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.file = None;
        self.meta = None;
        self.frame_offsets.clear();
        self.top_down = false;
        self.last_image = None;
        self.cinepak = Default::default();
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
        let compression = self.compression;
        let bit_count = self.bit_count;
        if matches!(compression, 0 | AVI_Y8) {
            return self.read_raw_region(plane_index, 0, 0, width, height);
        }

        let f = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        if compression == AVI_JPEG {
            let &(offset, stored_size) = self
                .frame_offsets
                .get(plane_index as usize)
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))?;
            f.seek(SeekFrom::Start(offset))?;
            let mut raw = vec![0u8; stored_size as usize];
            f.read_exact(&mut raw)?;
            return decode_jpeg_frame(&raw);
        }

        if matches!(compression, AVI_CINEPAK | AVI_MS_VIDEO | AVI_MSRLE) {
            // Reconstruct inter-coded frames in order even for random access.
            // Keep the last successful reference if an intermediate read fails.
            if self
                .last_image
                .as_ref()
                .is_some_and(|(no, _)| *no > plane_index)
            {
                self.last_image = None;
            }
            let start = self.last_image.as_ref().map_or(0, |(no, _)| no + 1);
            let mut raw = Vec::new();
            for no in start..=plane_index {
                let &(offset, size) = self
                    .frame_offsets
                    .get(no as usize)
                    .ok_or(BioFormatsError::PlaneOutOfRange(no))?;
                if size == 0 {
                    if let Some((last, _)) = &mut self.last_image {
                        *last = no;
                        continue;
                    }
                }
                f.seek(SeekFrom::Start(offset))?;
                raw.resize(size as usize, 0);
                f.read_exact(&mut raw)?;
                let prev = self.last_image.as_ref().map(|(_, p)| p.as_slice());
                let plane = match compression {
                    AVI_CINEPAK => crate::common::codec::decompress_cinepak_frame(
                        &raw,
                        width,
                        height,
                        bit_count as u32,
                        prev.unwrap_or_default(),
                        &mut self.cinepak,
                    )?,
                    AVI_MS_VIDEO => crate::common::codec::decompress_msvideo(
                        &raw,
                        width,
                        height,
                        bit_count as u32,
                        prev,
                    )?,
                    _ => crate::common::codec::decompress_msrle_frame(&raw, width, height, prev)?,
                };
                self.last_image = Some((no, plane));
            }
            let (_, plane) = self
                .last_image
                .as_ref()
                .ok_or(BioFormatsError::NotInitialized)?;
            if compression == AVI_CINEPAK || bit_count == 16 || channels == 1 {
                return Ok(plane.clone());
            }
            // Broadcast an unpaletted index plane to interleaved RGB.
            let mut out = Vec::with_capacity(plane.len() * 3);
            for &v in plane {
                out.extend_from_slice(&[v; 3]);
            }
            return Ok(out);
        }

        Err(BioFormatsError::UnsupportedFormat(
            "AVI: unknown codec".into(),
        ))
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if matches!(self.compression, 0 | AVI_Y8) {
            return self.read_raw_region(plane_index, x, y, w, h);
        }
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
    crate::formats::stack_writer::expected_plane_len("AVI", meta)?;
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
        (n_frames as u64)
            .checked_mul(8 + padded_frame as u64)
            .ok_or_else(|| BioFormatsError::InvalidData("AVI: movi data size overflows".into()))?,
    )?;
    let movi_list_size = avi_u32_size("movi LIST size", 4u64 + movi_data_size as u64)?;
    let riff_size = avi_u32_size(
        "RIFF size",
        4u64 + (8 + hdrl_size as u64) + (8 + movi_list_size as u64) + (8 + 16 * n_frames as u64),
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
        if self.out.is_some() {
            return Err(BioFormatsError::Format(
                "AVI: close the current file first".into(),
            ));
        }
        validate_avi_writer_metadata(meta)?;
        self.meta = Some(meta.clone());
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        if self.out.is_some() {
            return Err(BioFormatsError::Format(
                "AVI: close the current file first".into(),
            ));
        }
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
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
        let layout = self
            .layout
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let w = self.out.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let is_rgb = meta.is_rgb;
        let height = meta.size_y;
        let row_bytes = layout.row_bytes;
        let padded_row = layout.padded_row;
        let padded_frame = layout.padded_frame;
        let mut row = vec![0u8; padded_row];
        let width = meta.size_x as usize;
        let pixels = width * height as usize;
        write_fourcc(w, b"00db")?;
        write_u32_le(w, padded_frame)?;
        // Convert directly into one reusable bottom-up BGR scan line.
        for y in (0..height as usize).rev() {
            if is_rgb {
                for (x, pixel) in row[..row_bytes]
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let p = y * width + x;
                    let sample = |c: usize| {
                        if meta.is_interleaved {
                            data[p * 3 + c]
                        } else {
                            data[c * pixels + p]
                        }
                    };
                    pixel.copy_from_slice(&[sample(2), sample(1), sample(0)]);
                }
            } else {
                row[..row_bytes].copy_from_slice(&data[y * row_bytes..(y + 1) * row_bytes]);
            }
            w.write_all(&row)?;
        }
        self.frames_written += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let w = self.out.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("AVI", meta, self.frames_written)?;
        // All uncompressed frames are keyframes with a fixed chunk size.
        let layout = self
            .layout
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        write_fourcc(w, b"idx1")?;
        write_u32_le(w, layout.n_frames * 16)?;
        for i in 0..layout.n_frames {
            write_fourcc(w, b"00db")?;
            write_u32_le(w, 0x10)?;
            write_u32_le(w, 4 + i * (8 + layout.padded_frame))?;
            write_u32_le(w, layout.padded_frame)?;
        }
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

    #[test]
    fn avi1_preserves_rgb_and_grayscale_frame_layout() {
        use image::{codecs::jpeg::JpegEncoder, ColorType};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motion.avi");
        for (color, pixel) in [
            (ColorType::L8, vec![61]),
            (ColorType::Rgb8, vec![200, 30, 40]),
        ] {
            let mut jpeg = Vec::new();
            JpegEncoder::new_with_quality(&mut jpeg, 100)
                .encode(&pixel.repeat(64), 8, 8, color.into())
                .unwrap();
            let expected = crate::common::codec::decompress_jpeg(&jpeg).unwrap();
            // Replace JFIF with a shorter AVI1 APP0 segment.
            let end = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
            let mut frame = b"\xff\xd8\xff\xe0\x00\x08AVI1\x00\x00".to_vec();
            frame.extend_from_slice(&jpeg[end..]);
            let mut bytes = synthetic_avi();
            let header = bytes.windows(4).position(|w| w == b"strf").unwrap() + 8;
            bytes[header + 4..header + 8].copy_from_slice(&8i32.to_le_bytes());
            bytes[header + 8..header + 12].copy_from_slice(&8i32.to_le_bytes());
            bytes[header + 16..header + 20].copy_from_slice(b"MJPG");
            bytes.extend_from_slice(b"00dc");
            bytes.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&frame);
            if frame.len() % 2 == 1 {
                bytes.push(0);
            }
            let len = bytes.len() as u32 - 8;
            bytes[4..8].copy_from_slice(&len.to_le_bytes());
            std::fs::write(&path, bytes).unwrap();
            let mut reader = AviReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().size_c as usize, pixel.len());
            assert_eq!(reader.open_bytes(0).unwrap(), expected);
        }
    }

    #[test]
    fn wrapped_mjpeg_extraction_advances_the_active_decoder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motion.avi.gz");
        let mut bytes = synthetic_avi();
        let header = bytes.windows(4).position(|w| w == b"strf").unwrap() + 8;
        bytes[header + 16..header + 20].copy_from_slice(b"MJPG");
        for frame in [b"abcd", b"efgh"] {
            bytes.extend(b"00dc");
            bytes.extend(4u32.to_le_bytes());
            bytes.extend(frame);
        }
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&bytes).unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        reader.file.as_mut().unwrap().rewind().unwrap();
        for no in [0, 1, 0] {
            let tile = reader.read_compressed_tile(no, 0, 0, 0, &[]).unwrap();
            let expected = if no == 0 { b"abcd" } else { b"efgh" };
            assert_eq!(tile.bytes, CompressedBytes::Owned(expected.to_vec()));
            let end = reader.frame_offsets[no as usize].0 + 4;
            assert_eq!(
                reader.file.as_mut().unwrap().stream_position().unwrap(),
                end
            );
        }
    }

    #[test]
    fn avi_metadata_skips_frame_payloads() {
        // The stream ends at the frame header. Reading any of its declared
        // 512 MiB of pixels during metadata discovery would fail.
        let mut bytes = synthetic_avi();
        bytes.extend_from_slice(b"00db");
        let size = 512u32 << 20;
        bytes.extend_from_slice(&size.to_le_bytes());
        let len = bytes.len() as u32 + size;
        bytes[4..8].copy_from_slice(&(len - 8).to_le_bytes());
        let start = bytes.len() as u64;
        let parsed = parse_avi_stream(&mut std::io::Cursor::new(bytes), len.into()).unwrap();
        assert_eq!(parsed.frame_chunks.last(), Some(&(start, size)));
    }

    #[test]
    fn avi_delta_frames_survive_random_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frames.avi");
        let mut reader = AviReader::new();
        reader.path = Some(path.clone());
        reader.meta = Some(ImageMetadata {
            image_count: 3,
            size_c: 1,
            ..gray_meta(4, 4)
        });
        reader.bit_count = 8;
        reader.compression = AVI_MSRLE;
        let mut frames = vec![4, 7, 0, 1];
        frames.extend_from_slice(&[0, 2, 1, 0, 1, 9, 0, 1]);
        frames.extend_from_slice(&[0, 1]);
        std::fs::write(&path, frames).unwrap();
        reader.file = Some(InputFile::open(&path).unwrap());
        reader.frame_offsets = vec![(0, 4), (4, 8), (12, 2)];
        for no in [2, 0, 1, 1, 2] {
            let pixels = reader.open_bytes(no).unwrap();
            assert_eq!(pixels[12..], [7, if no == 0 { 7 } else { 9 }, 7, 7]);
        }

        // A V1 entry unused in the first frame supplies the third frame.
        let mut frames = vec![
            0, 0, 0, 39, 0, 4, 0, 4, 0, 1, 0x10, 0, 0, 29, 0, 0, 0, 0, 0, 4, 0, 4, 0x26, 0, 0, 12,
            50, 50, 50, 50, 77, 77, 77, 77, 0x32, 0, 0, 5, 0,
        ];
        frames.extend_from_slice(&[
            1, 0, 0, 30, 0, 4, 0, 4, 0, 1, 0x11, 0, 0, 20, 0, 0, 0, 0, 0, 4, 0, 4, 0x31, 0, 0, 8,
            0, 0, 0, 0, 1, 0, 0, 31, 0, 4, 0, 4, 0, 1, 0x11, 0, 0, 21, 0, 0, 0, 0, 0, 4, 0, 4,
            0x31, 0, 0, 9, 128, 0, 0, 0, 1,
        ]);
        std::fs::write(&path, frames).unwrap();
        reader.file = Some(InputFile::open(&path).unwrap());
        reader.last_image = None;
        reader.compression = AVI_CINEPAK;
        reader.frame_offsets = vec![(0, 39), (39, 30), (69, 31)];
        for no in [2, 1, 1, 0, 2] {
            assert_eq!(
                reader.open_bytes(no).unwrap(),
                [if no == 2 { 77 } else { 50 }; 16]
            );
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
    fn avi_stream_skips_audio_formats_and_follows_avix_after_legacy_index() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segments.avi");
        let mut writer = AviWriter::new();
        writer.set_metadata(&gray_meta(2, 1)).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1, 2]).unwrap();
        writer.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        // A WAVEFORMATEXTENSIBLE audio format is also 40 bytes.
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&68u32.to_le_bytes());
        bytes.extend_from_slice(b"strlstrh");
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(b"auds    strf");
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 40]);
        let first = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&first.to_le_bytes());
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&28u32.to_le_bytes());
        bytes.extend_from_slice(b"AVIXLIST");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(b"movi00db");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[3, 4, 0, 0]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), [3, 4]);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2]);
    }

    #[test]
    fn avi_open_dml_index_in_avix_can_cover_both_segments() {
        let mut bytes = b"RIFF\x10\0\0\0AVI 00db\x04\0\0\0abcd".to_vec();
        let first = bytes.len() as u32 - 4;
        bytes.extend(b"RIFF\0\0\0\0AVIX00db\x04\0\0\0efgh");
        let second = bytes.len() as u32 - 4;
        bytes.extend(b"ix00");
        bytes.extend(48u32.to_le_bytes());
        bytes.extend([2, 0, 0, 1]);
        bytes.extend(3u32.to_le_bytes());
        bytes.extend(b"00db");
        bytes.extend([0; 12]);
        for offset in [first, second, second] {
            bytes.extend(offset.to_le_bytes());
            bytes.extend(4u32.to_le_bytes());
        }
        let size = bytes.len() as u32 - 32;
        bytes[28..32].copy_from_slice(&size.to_le_bytes());
        assert_eq!(
            parse_avi(&bytes).unwrap().take_frames(),
            [(first as u64, 4), (second as u64, 4), (second as u64, 4)]
        );
    }

    #[test]
    fn avi_open_dml_drops_do_not_split_an_earlier_segment() {
        let mut bytes = b"RIFF\0\0\0\0AVI 00db\x04\0\0\0abcd".to_vec();
        let first = bytes.len() as u32 - 4;
        bytes.extend(b"00db\0\0\0\0");
        let dropped = bytes.len() as u32;
        bytes.extend(b"00db\x04\0\0\0efgh");
        let next = bytes.len() as u32 - 4;
        bytes.extend(b"00db\0\0\0\0");
        let trailing = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&(trailing - 8).to_le_bytes());
        bytes.extend(b"RIFF\0\0\0\0AVIX00db\x04\0\0\0ijkl");
        let last = bytes.len() as u32 - 4;
        bytes.extend(b"ix00");
        bytes.extend(64u32.to_le_bytes());
        bytes.extend([2, 0, 0, 1]);
        bytes.extend(5u32.to_le_bytes());
        bytes.extend(b"00db");
        bytes.extend([0; 12]);
        let entries = bytes.len();
        for (offset, len) in [
            (first, 4u32),
            (dropped, 0),
            (next, 4),
            (trailing, 0),
            (last, 4),
        ] {
            bytes.extend(offset.to_le_bytes());
            bytes.extend(len.to_le_bytes());
        }
        let size = bytes.len() as u32 - trailing - 8;
        bytes[trailing as usize + 4..trailing as usize + 8].copy_from_slice(&size.to_le_bytes());
        // Either drop can be encoded without a physical offset, including
        // the one immediately before the segment boundary.
        for (position, tail) in [(dropped, trailing), (0, trailing), (dropped, 0), (0, 0)] {
            bytes[entries + 8..entries + 12].copy_from_slice(&position.to_le_bytes());
            bytes[entries + 24..entries + 28].copy_from_slice(&tail.to_le_bytes());
            let mut parsed = parse_avi(&bytes).unwrap();
            let physical = parsed.frame_chunks.clone();
            let frames = parsed.take_frames();
            assert_eq!(frames.len(), 5);
            assert_eq!(frames[0], physical[0]);
            assert_eq!(frames[1].1, 0);
            assert_eq!(frames[2..], physical[2..]);
        }
        // Only the first RIFF is indexed. Its trailing unlocated drop
        // must not replace the physical frame in the second RIFF.
        bytes[entries - 20..entries - 16].copy_from_slice(&4u32.to_le_bytes());
        bytes[entries + 24..entries + 28].fill(0);
        let frames = parse_avi(&bytes).unwrap().take_frames();
        assert_eq!(frames.len(), 5);
        assert_eq!(frames[3].1, 0);
        assert_eq!(frames[4], (u64::from(last), 4));
    }

    #[test]
    fn avi_open_dml_reads_standard_and_field_indexes_in_batches() {
        struct CountReads(std::io::Cursor<Vec<u8>>, usize);
        impl Read for CountReads {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                self.0.read(buf)
            }
        }
        impl Seek for CountReads {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(pos)
            }
        }
        for words in [2u8, 3] {
            let count = 2049u32;
            let mut bytes = b"RIFF\0\0\0\0AVI 00db".to_vec();
            bytes.extend(4u32.to_le_bytes());
            let payload = bytes.len() as u64;
            bytes.extend([1, 2, 3, 4]);
            bytes.extend(b"ix00");
            bytes.extend((24 + count * u32::from(words) * 4).to_le_bytes());
            bytes.extend([words, 0, words - 2, 1]);
            bytes.extend(count.to_le_bytes());
            bytes.extend(b"00db");
            bytes.extend(payload.to_le_bytes());
            bytes.extend([0; 4]);
            for _ in 0..count {
                bytes.extend(0u32.to_le_bytes());
                bytes.extend(0x80000004u32.to_le_bytes());
                if words == 3 {
                    bytes.extend(2u32.to_le_bytes());
                }
            }
            let len = bytes.len() as u32;
            bytes[4..8].copy_from_slice(&(len - 8).to_le_bytes());
            let mut file = CountReads(std::io::Cursor::new(bytes), 0);
            let mut parsed = parse_avi_stream(&mut file, len.into()).unwrap();
            assert_eq!(parsed.take_frames(), vec![(payload, 4); count as usize]);
            assert!(file.1 < 16, "{} reads", file.1);
        }
    }

    #[test]
    fn avi_idx1_uses_one_origin_for_short_repeated_and_dropped_frames() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("origins.avi");
        let mut writer = AviWriter::new();
        let meta = ImageMetadata {
            size_t: 4,
            image_count: 4,
            ..gray_meta(2, 1)
        };
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        for no in 0..4 {
            writer.save_bytes(no, &[no as u8 + 1, 0]).unwrap();
        }
        writer.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let idx = bytes.len() - 8 - 4 * 16;
        let first = bytes.windows(4).position(|w| w == b"movi").unwrap() + 4;
        // Repeat the second frame and hold it for one extra time slot.
        // Leave the fourth physical frame unreferenced to distinguish
        // honoring the index from falling back to physical frame order.
        bytes[idx + 4..idx + 8].copy_from_slice(&80u32.to_le_bytes());
        bytes.extend_from_within(idx + 8..idx + 24);
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        for origin in [0, 4, first, first + 8] {
            for (i, no) in [0, 1, 1, 1, 2].into_iter().enumerate() {
                let at = idx + 8 + 16 * i;
                let offset = (origin + no * 12) as u32;
                bytes[at + 8..at + 12].copy_from_slice(&offset.to_le_bytes());
                let size = if i == 3 { 0u32 } else { 4 };
                bytes[at + 12..at + 16].copy_from_slice(&size.to_le_bytes());
            }
            std::fs::write(&path, &bytes).unwrap();
            let mut reader = AviReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().image_count, 5);
            for (i, expected) in [1, 2, 2, 2, 3].into_iter().enumerate() {
                assert_eq!(
                    reader.open_bytes(i as u32).unwrap(),
                    [expected, 0],
                    "origin={origin}"
                );
            }
        }
    }

    #[test]
    fn avi_repeated_delta_packet_reuses_reference_across_a_drop() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("holds.avi");
        let mut writer = AviWriter::new();
        writer.set_metadata(&gray_meta(4, 1)).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[4, 7, 0, 1]).unwrap();
        writer.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let compression = bytes.windows(4).position(|w| w == b"strf").unwrap() + 24;
        bytes[compression..compression + 4].copy_from_slice(&AVI_MSRLE.to_le_bytes());
        let idx = bytes.len() - 24;
        bytes[idx + 4..idx + 8].copy_from_slice(&48u32.to_le_bytes());
        bytes.extend(b"00db");
        bytes.extend([0; 12]);
        bytes.extend_from_within(idx + 8..idx + 24);
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 3);
        assert_eq!(reader.open_bytes(0).unwrap(), [7; 4]);
        reader.file.as_mut().unwrap().rewind().unwrap();
        assert_eq!(reader.open_bytes(2).unwrap(), [7; 4]);
        assert_eq!(reader.file.as_mut().unwrap().stream_position().unwrap(), 0);
        assert_eq!(reader.open_bytes(1).unwrap(), [7; 4]);
    }

    #[test]
    fn avi_mandatory_index_can_omit_physical_frames() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edited.avi");
        let mut writer = AviWriter::new();
        let meta = ImageMetadata {
            size_t: 3,
            image_count: 3,
            ..gray_meta(2, 1)
        };
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        for no in 0..3 {
            writer.save_bytes(no, &[no as u8 + 1, 0]).unwrap();
        }
        writer.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let flags = bytes.windows(4).position(|w| w == b"avih").unwrap() + 20;
        bytes[flags] |= 0x20;
        let idx = bytes.len() - 8 - 3 * 16;
        bytes[idx + 4..idx + 8].copy_from_slice(&32u32.to_le_bytes());
        bytes.drain(idx + 8 + 16..idx + 8 + 32);
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), [3, 0]);
    }

    #[test]
    fn avi_repeated_idx1_frame_does_not_hide_avix_and_empty_chunks_hold_pixels() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repeated.avi");
        let mut writer = AviWriter::new();
        writer.set_metadata(&gray_meta(2, 1)).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1, 2]).unwrap();
        writer.close().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let idx = bytes.len() - 24;
        assert_eq!(&bytes[idx..idx + 4], b"idx1");
        bytes[idx + 4..idx + 8].copy_from_slice(&48u32.to_le_bytes());
        bytes.extend_from_within(idx + 8..idx + 24);
        bytes.extend_from_slice(b"00db");
        bytes.extend_from_slice(&[0; 12]); // dropped frame
        let first = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&first.to_le_bytes());
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&36u32.to_le_bytes());
        bytes.extend_from_slice(b"AVIXLIST");
        bytes.extend_from_slice(&24u32.to_le_bytes());
        bytes.extend_from_slice(b"movi00db");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[3, 4, 0, 0]);
        bytes.extend_from_slice(b"00db");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 5);
        for no in [4, 2, 1, 3, 0] {
            assert_eq!(
                reader.open_bytes(no).unwrap(),
                if no < 3 { [1, 2] } else { [3, 4] }
            );
        }
    }

    #[test]
    fn avi_audio_before_two_video_streams_keeps_first_video_format_and_frames() {
        let mut bytes = synthetic_avi();
        let strl = bytes.windows(4).position(|w| w == b"strl").unwrap() - 8;
        let video = bytes[strl..].to_vec();
        let mut audio = video.clone();
        let kind = audio.windows(4).position(|w| w == b"vids").unwrap();
        audio[kind..kind + 4].copy_from_slice(b"auds");
        let mut other = video.clone();
        other[kind + 4..kind + 8].copy_from_slice(b"MJPG");
        let avih = bytes.windows(4).position(|w| w == b"avih").unwrap() + 8;
        bytes[avih + 32..avih + 36].copy_from_slice(&160u32.to_le_bytes());
        bytes.truncate(strl);
        bytes.extend(audio);
        bytes.extend(video);
        bytes.extend(other);
        let hdrl_len = bytes.len() as u32 - 20;
        bytes[16..20].copy_from_slice(&hdrl_len.to_le_bytes());
        bytes.extend_from_slice(b"LIST");
        let size = 320u32 * 240 * 3;
        bytes.extend_from_slice(&(24 + size).to_le_bytes());
        bytes.extend_from_slice(b"movi01db");
        bytes.extend_from_slice(&size.to_le_bytes());
        let first = bytes.len() as u64;
        bytes.resize(bytes.len() + size as usize, 1);
        bytes.extend_from_slice(b"02dc");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[2; 4]);
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        let parsed = parse_avi(&bytes).unwrap();
        assert_eq!(&parsed.stream_handler, b"DIB ");
        assert_eq!(parsed.frame_chunks, [(first, size)]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multiple.avi");
        std::fs::write(&path, bytes).unwrap();
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 320);
        assert_eq!(reader.open_bytes_region(0, 319, 239, 1, 1).unwrap(), [1; 3]);
    }

    #[test]
    fn avi_planar_rgb_indexes_each_bottom_up_frame() {
        use crate::common::writer::FormatWriter;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.avi");
        let meta = ImageMetadata {
            is_rgb: true,
            is_interleaved: false,
            size_c: 3,
            size_t: 2,
            image_count: 2,
            ..gray_meta(2, 2)
        };
        let mut writer = AviWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[0; 12]).unwrap();
        writer
            .save_bytes(1, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])
            .unwrap();
        writer.close().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let parsed = parse_avi(&bytes).unwrap();
        assert_eq!(parsed.idx1_frames.len(), 2);
        assert_eq!(parsed.idx1_frames, parsed.frame_chunks);
        assert_eq!(r_u32_le(&bytes, 4) as usize + 8, bytes.len());
        let mut reader = AviReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
            [2, 6, 10, 4, 8, 12]
        );
        assert_eq!(reader.open_bytes(0).unwrap(), [0; 12]);
    }

    #[test]
    fn avi_odd_4bit_rows_preserve_last_pixel_and_crop_nibbles() {
        for height in [-2i32, 2] {
            let mut bytes = synthetic_avi();
            let header = bytes.windows(4).position(|w| w == b"strf").unwrap() + 8;
            bytes[header + 4..header + 8].copy_from_slice(&5i32.to_le_bytes());
            bytes[header + 8..header + 12].copy_from_slice(&height.to_le_bytes());
            bytes[header + 14..header + 16].copy_from_slice(&4u16.to_le_bytes());
            bytes.extend_from_slice(b"00db");
            bytes.extend_from_slice(&8u32.to_le_bytes());
            bytes.extend_from_slice(&[0x12, 0x34, 0x5f, 0xee, 0x67, 0x89, 0xaf, 0xee]);
            let len = bytes.len() as u32 - 8;
            bytes[4..8].copy_from_slice(&len.to_le_bytes());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("nibbles.avi");
            std::fs::write(&path, bytes).unwrap();
            let mut reader = AviReader::new();
            reader.set_id(&path).unwrap();
            let mut expected = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            if height > 0 {
                expected.rotate_left(5);
            }
            assert_eq!(reader.open_bytes(0).unwrap(), expected);
            assert_eq!(
                reader.open_bytes_region(0, 1, 1, 3, 1).unwrap(),
                expected[6..9]
            );
        }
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
