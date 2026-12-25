//! Windowed JPEG decoding for single-strip whole-slide TIFF/NDPI.
//!
//! Hamamatsu NDPI (and some other whole-slide formats) store an entire pyramid
//! level as ONE baseline JPEG strip (`RowsPerStrip >= ImageLength`). Decoding the
//! whole strip to crop a small region forces the JPEG decoder to materialise the
//! full plane in RAM — tens of GB for a gigapixel level.
//!
//! A JPEG written with a restart interval (`DRI` marker + periodic `RSTn`
//! markers) splits its entropy-coded scan into independently decodable runs of
//! `restart_interval` MCUs. When the restart interval is a whole number of MCU
//! rows (the usual NDPI case), we can decode only the band of MCU rows covering
//! the requested `[y, y+h)` by reconstructing a small synthetic JPEG containing
//! just those intervals and decoding that with the shared JPEG decoder.
//! This is the technique OpenSlide uses; no extra crate is required.

use std::io::{BufRead, Read, Seek, SeekFrom};

use super::compression::{decompress_jpeg_color, merge_jpeg_tables, JpegColor};
use crate::common::error::{BioFormatsError, Result};

/// A decoded sub-rectangle of a JPEG, chunky (interleaved) pixels.
pub(crate) struct DecodedBand {
    /// `band_width * band_height * channels` chunky bytes.
    pub pixels: Vec<u8>,
    /// First image column covered (a whole MCU / restart-interval boundary).
    /// Always `0` for the full-width `decode_rows` path.
    pub band_x0: u32,
    /// Number of image columns covered (the decoded row stride in pixels).
    pub band_width: u32,
    /// First image row covered by the band (always a whole MCU-row boundary).
    pub band_y0: u32,
    /// Number of image rows covered by the band.
    pub band_height: u32,
}

/// Restart-marker index for one baseline JPEG, enabling windowed decode.
#[derive(Debug)]
pub(crate) struct JpegRestartIndex {
    header: JpegHeader,
    /// Image width in pixels (kept for completeness / debugging).
    #[allow(dead_code)]
    width: u32,
    height: u32,
    /// MCU width in pixels (`8 * max H sampling factor`). Kept for completeness.
    #[allow(dead_code)]
    mcu_w: u32,
    /// MCU height in pixels (`8 * max V sampling factor`).
    mcu_h: u32,
    vertical_context: bool,
    mcus_per_row: u32,
    mcu_rows: u32,
    /// Restart interval in MCUs (from the DRI marker). Non-zero.
    restart_interval: u32,
    /// Byte offset (into the original JPEG) of the start of each restart
    /// interval. `restart_offsets[0]` is the scan start; `restart_offsets[k]`
    /// for `k >= 1` is the offset just after the k-th `RSTn` marker.
    restart_offsets: Vec<usize>,
    /// Byte offset of the trailing EOI (or end of data).
    scan_end: usize,
}

#[inline]
fn be16(data: &[u8], off: usize) -> u16 {
    ((data[off] as u16) << 8) | data[off + 1] as u16
}

/// Header-only JPEG parse result (no entropy-stream scan), for NDPI windowing.
#[derive(Debug)]
struct JpegHeader {
    /// Header bytes `jpeg[0..scan_start]` (SOI … end of SOS).
    header: Vec<u8>,
    sof_height_offset: usize,
    sof_width_offset: usize,
    max_h: u8,
    max_v: u8,
    horizontal_context: bool,
    vertical_context: bool,
    restart_interval: u32,
    /// Offset within the JPEG where the entropy-coded scan begins.
    scan_start: usize,
}

impl JpegHeader {
    // JPEGTurboServiceImpl.initialize shifts the whole marker array so
    // its first entry coincides with the end of the physical SOS header.
    fn physical_offset(&self, first: u64, marker: u64, length: u64) -> Option<u64> {
        marker
            .checked_sub(first)?
            .checked_add(self.scan_start as u64)
            .filter(|&v| v <= length)
    }
}

fn read_ndpi_header(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
    markers: &[u64],
    tables: Option<&[u8]>,
) -> Option<JpegHeader> {
    // Some marker arrays are relative to the entropy data or absolute
    // file positions. A relative second marker can precede the SOS header.
    let cap = length.min(1 << 20);
    let mut n = markers
        .get(1)
        .copied()
        .unwrap_or(cap)
        .clamp(4096, 65536)
        .min(cap);
    loop {
        let bytes = read_at(reader, offset, n as usize).ok()?;
        if let Some(header) = parse_ndpi_header(&bytes, tables) {
            return Some(header);
        }
        if n == cap {
            return None;
        }
        n = (n * 2).min(cap);
    }
}

/// JPEGTurboServiceImpl.initialize/getCompressedTile. Each restart interval
/// spans a single tile row of MCUs. Only read the requested intervals.
pub(crate) struct NdpiTiles {
    pub grid: crate::TileGrid,
    header: JpegHeader,
    offset: u64,
    length: u64,
    markers: Vec<u64>,
}

impl NdpiTiles {
    pub fn new(
        file: &mut (impl Read + Seek),
        offset: u64,
        length: u64,
        markers: Vec<u64>,
        jpeg_tables: Option<&[u8]>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let invalid = || BioFormatsError::Format("Invalid NDPI restart grid".into());
        if offset
            .checked_add(length)
            .is_none_or(|end| end > file.seek(SeekFrom::End(0)).unwrap_or(0))
        {
            return Err(invalid());
        }
        let header =
            read_ndpi_header(file, offset, length, &markers, jpeg_tables).ok_or_else(invalid)?;
        let mcu_width = 8 * u32::from(header.max_h);
        let mcu_height = 8 * u32::from(header.max_v);
        if width == 0 || height == 0 || width.div_ceil(mcu_width) % header.restart_interval != 0 {
            return Err(BioFormatsError::UnsupportedFormat(
                "NDPI restart intervals must align with MCU rows".into(),
            ));
        }
        let tile_width = header.restart_interval * mcu_width;
        let tile_height = tile_width.min(512);
        if tile_width > u16::MAX as u32 || tile_height % mcu_height != 0 || markers.len() < 2 {
            return Err(invalid());
        }
        let grid = crate::TileGrid {
            last_size: (width % tile_width != 0 || height % tile_height != 0)
                .then_some(((width - 1) % tile_width + 1, (height - 1) % tile_height + 1)),
            columns: width.div_ceil(tile_width),
            rows: height.div_ceil(tile_height),
            first: crate::TileBounds {
                x: 0,
                y: 0,
                width: tile_width,
                height: tile_height,
            },
            codec: crate::TileCodec::Jpeg,
        };
        Ok(Self {
            grid,
            header,
            offset,
            length,
            markers,
        })
    }
    pub fn compressed_tile(
        &self,
        file: &mut (impl Read + Seek),
        col: u32,
        row: u32,
    ) -> Result<Option<Vec<u8>>> {
        let bounds = self.grid.bounding_box(col, row)?;
        let mcu_height = 8 * u32::from(self.header.max_v);
        let mult = self.grid.first.height / mcu_height;
        let mut data = self.header.header.clone();
        // These are synthetic tiles. The bottom row has only the remaining
        // MCU rows in the source, so a nominal-height SOF promises entropy
        // that is absent. Exclude right-edge padding from the width too.
        data[self.header.sof_height_offset..self.header.sof_height_offset + 2]
            .copy_from_slice(&(bounds.height as u16).to_be_bytes());
        data[self.header.sof_width_offset..self.header.sof_width_offset + 2]
            .copy_from_slice(&(bounds.width as u16).to_be_bytes());
        let invalid = || BioFormatsError::Format("Invalid NDPI restart offset".into());
        for i in 0..bounds.height.div_ceil(mcu_height) {
            let index = (u64::from(row) * u64::from(mult) + u64::from(i))
                .checked_mul(self.grid.columns.into())
                .and_then(|v| v.checked_add(col.into()))
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(invalid)?;
            if index >= self.markers.len() {
                if i == 0 {
                    return Ok(None);
                }
                return Err(invalid());
            }
            let relative = |v| {
                self.header
                    .physical_offset(self.markers[0], v, self.length)
                    .ok_or_else(invalid)
            };
            let start = relative(self.markers[index])?;
            let end = self
                .markers
                .get(index + 1)
                .copied()
                .map(relative)
                .transpose()?
                .unwrap_or(self.length);
            let n = end
                .checked_sub(start)
                .and_then(|v| v.checked_sub(2))
                .ok_or_else(invalid)?;
            file.seek(SeekFrom::Start(self.offset + start))?;
            if file.take(n).read_to_end(&mut data)? as u64 != n {
                return Err(invalid());
            }
            // JPEGTurboServiceImpl terminates every interval, including
            // the final one before EOI. Keep extracted bytes identical.
            data.extend([0xff, 0xd0 + (i % 8) as u8]);
        }
        data.extend([0xff, 0xd9]);
        Ok(Some(data))
    }
}

// Keep header patch offsets in the reconstructed JPEG, but scan offsets
// in the physical strip so table insertion never shifts the entropy data.
fn parse_ndpi_header(bytes: &[u8], tables: Option<&[u8]>) -> Option<JpegHeader> {
    let Some(tables) = tables else {
        return parse_header_only(bytes);
    };
    let merged = merge_jpeg_tables(tables, bytes);
    let mut header = parse_header_only(&merged)?;
    header.scan_start = header.scan_start.checked_sub(merged.len() - bytes.len())?;
    Some(header)
}

/// Parse only the JPEG marker segments up to and including SOS (no entropy
/// scan). Returns the header geometry needed to build a windowed sub-JPEG.
fn parse_header_only(jpeg: &[u8]) -> Option<JpegHeader> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut frame_components = 0;
    let mut max_h = 0u8;
    let mut max_v = 0u8;
    let mut horizontal_context = false;
    let mut vertical_context = false;
    let mut restart_interval = 0u32;
    let mut sof_height_offset = 0usize;
    let mut sof_width_offset = 0usize;
    let scan_start;
    loop {
        if pos >= jpeg.len() || jpeg[pos] != 0xFF {
            return None;
        }
        let mut mp = pos + 1;
        while mp < jpeg.len() && jpeg[mp] == 0xFF {
            mp += 1;
        }
        if mp >= jpeg.len() {
            return None;
        }
        let marker = jpeg[mp];
        pos = mp + 1;
        match marker {
            0xC0 | 0xC1 => {
                if pos + 2 > jpeg.len() {
                    return None;
                }
                let len = be16(jpeg, pos) as usize;
                let seg = pos + 2;
                if seg + 6 > jpeg.len() {
                    return None;
                }
                sof_height_offset = seg + 1;
                sof_width_offset = seg + 3;
                let ncomp = jpeg[seg + 5] as usize;
                if ncomp == 0 || len != 8 + ncomp * 3 {
                    return None;
                }
                frame_components = ncomp;
                let mut cp = seg + 6;
                for _ in 0..ncomp {
                    if cp + 3 > jpeg.len() {
                        return None;
                    }
                    let samp = jpeg[cp + 1];
                    max_h = max_h.max(samp >> 4);
                    max_v = max_v.max(samp & 0x0F);
                    cp += 3;
                }
                // Fancy h2v1 and h2v2 chroma upsampling interpolates
                // across MCU boundaries. Retain the neighbouring samples.
                for c in jpeg[seg + 6..cp].as_chunks::<3>().0 {
                    if max_h == 2 * (c[1] >> 4) {
                        horizontal_context = true;
                        vertical_context |= max_v == 2 * (c[1] & 15);
                    }
                }
                pos += len;
            }
            0xDD => {
                if pos + 4 > jpeg.len() {
                    return None;
                }
                let len = be16(jpeg, pos) as usize;
                restart_interval = be16(jpeg, pos + 2) as u32;
                pos += len;
            }
            0xDA => {
                if pos + 2 > jpeg.len() {
                    return None;
                }
                let len = be16(jpeg, pos) as usize;
                // A restart band contains just this scan. Sequential JPEGs
                // can split their components among several scans, each with
                // its own restart grid. Leave those to the complete decoder.
                if len != 6 + 2 * frame_components
                    || usize::from(*jpeg.get(pos + 2)?) != frame_components
                {
                    return None;
                }
                if frame_components == 1 {
                    // A non-interleaved scan always has one block per MCU.
                    max_h = 1;
                    max_v = 1;
                }
                scan_start = pos + len;
                break;
            }
            0x01 | 0xD0..=0xD7 => {}
            _ => {
                if pos + 2 > jpeg.len() {
                    return None;
                }
                let len = be16(jpeg, pos) as usize;
                pos += len;
            }
        }
    }
    if restart_interval == 0 || max_h == 0 || max_v == 0 || scan_start > jpeg.len() {
        return None;
    }
    Some(JpegHeader {
        header: jpeg[0..scan_start].to_vec(),
        sof_height_offset,
        sof_width_offset,
        max_h,
        max_v,
        horizontal_context,
        vertical_context,
        restart_interval,
        scan_start,
    })
}

/// Windowed decode of one giant single-strip Hamamatsu NDPI JPEG level, driven
/// by the NDPI restart-marker offset array (tag 65426/65432) instead of scanning
/// the strip. Reads only the JPEG header and the band of restart intervals that
/// cover `[y, y+h)` from `reader`, so a >4 GB level is never materialised whole.
///
/// `markers[k]` is the byte offset (relative to the strip start) just after the
/// k-th `RSTn` marker; `markers[0]` is the scan start. `width`/`height` are the
/// true level dimensions from the TIFF tags (the embedded JPEG's SOF is often
/// 0×0, so both fields are patched into the synthetic sub-JPEG).
///
/// Returns `None` when windowing is not possible (no markers, unparseable
/// header, unaligned restart intervals); the caller falls back to the generic
/// path. `Some(Err(_))` means the synthetic JPEG failed to decode.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_rows_ndpi<R: Read + Seek>(
    reader: &mut R,
    strip_offset: u64,
    strip_byte_count: u64,
    markers: &[u64],
    jpeg_tables: Option<&[u8]>,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: JpegColor,
) -> Option<Result<DecodedBand>> {
    if w == 0 || h == 0 || width == 0 || height == 0 || markers.len() < 2 {
        return None;
    }
    let y_end = y.checked_add(h)?;
    if y_end > height {
        return None;
    }

    strip_offset.checked_add(strip_byte_count)?;
    let hdr = read_ndpi_header(reader, strip_offset, strip_byte_count, markers, jpeg_tables)?;
    decode_restart_window(
        reader,
        strip_offset,
        strip_byte_count,
        markers,
        &hdr,
        width,
        height,
        x,
        y,
        w,
        h,
        color,
    )
}

const MAX_WINDOW_PIXELS: u32 = 8 << 20;

fn window_steps(
    w: u32,
    h: u32,
    synth_width: u32,
    band_height: u32,
    mcu_h: u32,
) -> Option<(u32, u32)> {
    if synth_width <= u16::MAX as u32
        && band_height <= u16::MAX as u32
        && synth_width * band_height <= MAX_WINDOW_PIXELS
    {
        return None;
    }
    // The decoder allocates whole restart intervals. Even a one-pixel
    // column can require thousands of samples per row. Leave room for
    // rounding and interpolation at both ends of each row band.
    let rows = MAX_WINDOW_PIXELS / synth_width.min(u16::MAX as u32);
    Some((
        w.min(32768),
        h.min(32768).min(rows.saturating_sub(2 * mcu_h).max(1)),
    ))
}

#[allow(clippy::too_many_arguments)]
fn decode_restart_window<R: Read + Seek, M: Copy + TryInto<u64>>(
    reader: &mut R,
    strip_offset: u64,
    strip_byte_count: u64,
    markers: &[M],
    hdr: &JpegHeader,
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: JpegColor,
) -> Option<Result<DecodedBand>> {
    let y_end = y.checked_add(h)?;
    if w == 0 || h == 0 || y_end > height {
        return None;
    }
    let first = (*markers.first()?).try_into().ok()?;
    let physical = |index: usize| {
        hdr.physical_offset(
            first,
            (*markers.get(index)?).try_into().ok()?,
            strip_byte_count,
        )
    };

    let mcu_w = 8 * hdr.max_h as u32;
    let mcu_h = 8 * hdr.max_v as u32;
    let mcus_per_row = width.div_ceil(mcu_w);
    let ri = hdr.restart_interval;
    if mcus_per_row == 0 || ri == 0 {
        return None;
    }

    // Most NDPI intervals occupy part of one MCU row. An interval can
    // also span several complete MCU rows. In that case the minimum
    // independently decodable rectangle covers the entire image width.
    let (intervals_per_row, iv_w, iv_h) = if mcus_per_row % ri == 0 {
        (mcus_per_row / ri, ri * mcu_w, mcu_h)
    } else if ri % mcus_per_row == 0 && width <= u16::MAX as u32 {
        (1, width, (ri / mcus_per_row) * mcu_h)
    } else {
        return None;
    };
    let interval_rows = height.div_ceil(iv_h);

    let x_end = x.checked_add(w)?;
    if x_end > width {
        return None;
    }
    let dx = u32::from(hdr.horizontal_context);
    let dy = u32::from(hdr.vertical_context);
    let mut col0 = x.saturating_sub(dx) / iv_w;
    // The decoder switches to nearest-neighbour when the chroma width
    // is <= 2. A very short final interval would disable fancy upsampling
    // even when the requested column has a horizontal margin.
    if hdr.horizontal_context && width - col0 * iv_w <= 4 {
        col0 = col0.saturating_sub(1);
    }
    let col1 = x_end.saturating_add(dx).min(width).div_ceil(iv_w);
    let mr0 = y.saturating_sub(dy) / iv_h;
    let mr1 = y_end.saturating_add(dy).min(height).div_ceil(iv_h);
    if col1 <= col0 || mr1 <= mr0 {
        return None;
    }

    let band_x0 = col0 * iv_w;
    let band_y0 = mr0 * iv_h;
    let band_height = (mr1 - mr0).saturating_mul(iv_h).min(height - band_y0);
    // The true final width avoids interpolating into padding on the right.
    let synth_width = (col1 - col0).saturating_mul(iv_w).min(width - band_x0);
    // The SOF dimensions are 16-bit. A single scanline of a whole slide
    // can exceed that limit. Decode smaller windows with independent chroma
    // margins and copy only their interiors into the result.
    if intervals_per_row == 1 && synth_width > u16::MAX as u32 {
        // The entire row is indivisible and would overflow the SOF.
        return None;
    }
    if let Some((step_x, step_y)) = window_steps(w, h, synth_width, band_height, iv_h)
        .filter(|_| intervals_per_row != 1 || h > iv_h || band_height > u16::MAX as u32)
    {
        // Splitting a whole-row interval horizontally repeats the same work.
        // At least one interval, plus any chroma neighbours, is unavoidable.
        let (step_x, step_y) = if intervals_per_row == 1 {
            (w, step_y.max(iv_h).min(h))
        } else {
            (step_x, step_y)
        };
        // Even a two-pixel crop can straddle two 32768-pixel intervals.
        // Bound each step by the last complete interval that fits in the
        // SOF, retaining context on both sides of the split.
        let step = |at: u32, end: u32, limit: u32, iv: u32, margin: u32, extent: u32| {
            let first = at.saturating_sub(margin) / iv * iv;
            let max = u32::from(u16::MAX);
            let mut n = limit.min(end - at);
            if extent - first > max {
                let boundary = first + max / iv * iv;
                n = n.min(boundary.checked_sub(margin)?.checked_sub(at)?);
            }
            (n > 0).then_some(n)
        };
        let mut pixels = Vec::new();
        let mut top = y;
        while top < y_end {
            let rows = step(top, y_end, step_y, iv_h, dy, height)?;
            let mut left = x;
            while left < x_end {
                let cols = step(left, x_end, step_x, iv_w, dx, width)?;
                if cols == w && rows == h {
                    return None;
                }
                let band = match decode_restart_window(
                    reader,
                    strip_offset,
                    strip_byte_count,
                    markers,
                    hdr,
                    width,
                    height,
                    left,
                    top,
                    cols,
                    rows,
                    color,
                )? {
                    Ok(band) => band,
                    Err(e) => return Some(Err(e)),
                };
                let stride = band.band_width as usize;
                let bpp = band
                    .pixels
                    .len()
                    .checked_div(stride * band.band_height as usize)?;
                let len = (w as usize).checked_mul(h as usize)?.checked_mul(bpp)?;
                if bpp == 0 || len > 1 << 31 || (!pixels.is_empty() && pixels.len() != len) {
                    return Some(Err(BioFormatsError::Format(
                        "NDPI window size is invalid or too large".into(),
                    )));
                }
                if pixels.is_empty() {
                    pixels.resize(len, 0);
                }
                for row in top..top + rows {
                    let src = ((row - band.band_y0) as usize * stride
                        + (left - band.band_x0) as usize)
                        * bpp;
                    let dst = ((row - y) as usize * w as usize + (left - x) as usize) * bpp;
                    let n = cols as usize * bpp;
                    pixels[dst..dst + n].copy_from_slice(&band.pixels[src..src + n]);
                }
                left += cols;
            }
            top += rows;
        }
        return Some(Ok(DecodedBand {
            pixels,
            band_x0: x,
            band_width: w,
            band_y0: y,
            band_height: h,
        }));
    }

    let mut synthetic = hdr.header.clone();
    synthetic[hdr.sof_width_offset..hdr.sof_width_offset + 2]
        .copy_from_slice(&(synth_width as u16).to_be_bytes());
    synthetic[hdr.sof_height_offset..hdr.sof_height_offset + 2]
        .copy_from_slice(&(band_height as u16).to_be_bytes());
    // Each selected row is contiguous on disk. Read it in one operation
    // and renumber its internal restart markers in place.
    let mut rst = 0u8;
    for r in mr0..mr1 {
        let first =
            usize::try_from(u64::from(r) * u64::from(intervals_per_row) + u64::from(col0)).ok()?;
        let after = first.checked_add((col1 - col0) as usize)?;
        let from = physical(first)?;
        let to = if after < markers.len() {
            physical(after)?.checked_sub(2)?
        } else if after == markers.len() && r + 1 == interval_rows && col1 == intervals_per_row {
            strip_byte_count
        } else {
            return None;
        };
        let len = to.checked_sub(from)?;
        if len == 0 {
            return None;
        }
        if r > mr0 {
            synthetic.extend([0xff, 0xd0 | (rst & 7)]);
            rst = rst.wrapping_add(1);
        }
        let base = synthetic.len();
        reader.seek(SeekFrom::Start(strip_offset + from)).ok()?;
        if reader.by_ref().take(len).read_to_end(&mut synthetic).ok()? as u64 != len {
            return None;
        }
        if synthetic[base..].ends_with(&[0xff, 0xd9]) {
            synthetic.truncate(synthetic.len() - 2);
        }
        for i in first + 1..after {
            let pos = usize::try_from(physical(i)?.checked_sub(from)?.checked_sub(2)?).ok()?;
            let marker = synthetic[base..].get_mut(pos..pos.checked_add(2)?)?;
            marker.copy_from_slice(&[0xff, 0xd0 | (rst & 7)]);
            rst = rst.wrapping_add(1);
        }
    }
    synthetic.extend([0xff, 0xd9]);

    Some(
        decompress_jpeg_color(&synthetic, color).map(|pixels| DecodedBand {
            pixels,
            band_x0,
            band_width: synth_width,
            band_y0,
            band_height,
        }),
    )
}

/// Read exactly `len` bytes at absolute `offset` from `reader`.
fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, len: usize) -> Result<Vec<u8>> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(BioFormatsError::Io)?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).map_err(BioFormatsError::Io)?;
    Ok(buf)
}

/// Parse the JPEG markers and index its restart structure. Returns `None` when
/// the JPEG cannot be windowed (no restart interval, progressive, malformed,
/// etc.) — callers then fall back to a full decode.
#[cfg(test)]
pub(crate) fn index(mut jpeg: &[u8]) -> Option<JpegRestartIndex> {
    index_from(&mut jpeg).ok().flatten()
}

/// Read a header and index entropy markers without ever buffering a whole
/// compressed tile. Files without a DRI stop immediately after the SOS.
#[cfg(any(feature = "gpl", test))]
pub(crate) fn index_from(reader: &mut impl BufRead) -> std::io::Result<Option<JpegRestartIndex>> {
    index_with_tables(reader, None)
}

fn index_with_tables(
    reader: &mut impl BufRead,
    tables: Option<&[u8]>,
) -> std::io::Result<Option<JpegRestartIndex>> {
    let mut header = vec![0; 2];
    reader.read_exact(&mut header)?;
    let mut first_marker = header != [0xff, 0xd8];
    if first_marker && tables.is_none() {
        return Ok(None);
    }
    loop {
        let start = if first_marker {
            // Abbreviated strips may start directly with a marker.
            first_marker = false;
            0
        } else {
            let start = header.len();
            header.resize(start + 2, 0);
            reader.read_exact(&mut header[start..])?;
            start
        };
        if header[start] != 0xff {
            return Ok(None);
        }
        let mut marker = header[start + 1];
        while marker == 0xff {
            reader.read_exact(std::slice::from_mut(&mut marker))?;
            header.push(marker);
        }
        if marker == 0xd9 {
            return Ok(None);
        }
        if matches!(marker, 0x01 | 0xd0..=0xd7) {
            continue;
        }
        let mut length = [0; 2];
        reader.read_exact(&mut length)?;
        let len = usize::from(u16::from_be_bytes(length));
        if len < 2 {
            return Ok(None);
        }
        let pos = header.len();
        header.extend(length);
        header.resize(pos + len, 0);
        reader.read_exact(&mut header[pos + 2..])?;
        if marker == 0xda {
            break;
        }
    }
    let Some(hdr) = parse_ndpi_header(&header, tables) else {
        return Ok(None);
    };
    index_entropy(reader, hdr)
}

/// Index only this strip. TIFF tables can extend the reconstructed header
/// without changing the physical start of the entropy-coded data.
pub(crate) fn index_strip(
    reader: &mut (impl Read + Seek),
    offset: u64,
    length: u64,
    tables: Option<&[u8]>,
) -> Option<JpegRestartIndex> {
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut strip = std::io::BufReader::new(reader.take(length));
    index_with_tables(&mut strip, tables).ok().flatten()
}

fn index_entropy(
    reader: &mut impl BufRead,
    hdr: JpegHeader,
) -> std::io::Result<Option<JpegRestartIndex>> {
    let width = u32::from(be16(&hdr.header, hdr.sof_width_offset));
    let height = u32::from(be16(&hdr.header, hdr.sof_height_offset));
    if width == 0 || height == 0 {
        return Ok(None);
    }
    let mcu_w = 8 * u32::from(hdr.max_h);
    let mcu_h = 8 * u32::from(hdr.max_v);
    let mcus_per_row = width.div_ceil(mcu_w);
    let mcu_rows = height.div_ceil(mcu_h);
    let restart_interval = hdr.restart_interval;
    if restart_interval % mcus_per_row != 0 && mcus_per_row % restart_interval != 0 {
        return Ok(None);
    }

    let mut restart_offsets = vec![hdr.scan_start];
    let mut pos = hdr.scan_start;
    let mut ff = false;
    let scan_end = 'scan: loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break pos;
        }
        for &b in bytes {
            if ff {
                match b {
                    0xff | 0x00 => {}
                    0xd0..=0xd7 => restart_offsets.push(pos + 1),
                    _ => break 'scan pos - 1,
                }
            }
            ff = b == 0xff;
            pos += 1;
        }
        let len = bytes.len();
        reader.consume(len);
    };
    // A partial restart table cannot locate later rows reliably.
    if restart_offsets.len() < (mcus_per_row * mcu_rows).div_ceil(restart_interval) as usize {
        return Ok(None);
    }
    Ok(Some(JpegRestartIndex {
        vertical_context: hdr.vertical_context,
        header: hdr,
        width,
        height,
        mcu_w,
        mcu_h,
        mcus_per_row,
        mcu_rows,
        restart_interval,
        restart_offsets,
        scan_end,
    }))
}

impl JpegRestartIndex {
    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Decode only the band of MCU rows covering `[y, y+h)`.
    ///
    /// Returns:
    /// * `None` — windowing is not possible (the restart intervals do not align
    ///   to MCU-row boundaries); the caller should fall back to full decode.
    /// * `Some(Ok(band))` — the decoded band (chunky, full image width).
    /// * `Some(Err(_))` — the synthetic JPEG failed to decode.
    #[cfg(test)]
    pub(crate) fn decode_rows(
        &self,
        jpeg: &[u8],
        y: u32,
        h: u32,
        color: JpegColor,
    ) -> Option<Result<DecodedBand>> {
        let (band_y0, band_height, scan_from, scan_to) = self.band(y, h)?;
        if scan_to > jpeg.len() {
            return None;
        }
        Some(self.decode_scan(&jpeg[scan_from..scan_to], band_y0, band_height, color))
    }

    /// The MCU-row band covering `[y, y+h)` and the byte range
    /// `[scan_from, scan_to)` of the JPEG holding its restart intervals:
    /// `(band_y0, band_height, scan_from, scan_to)`. `None` when windowing is
    /// not possible (the caller can fall back to a full decode).
    fn band(&self, y: u32, h: u32) -> Option<(u32, u32, usize, usize)> {
        if h == 0 {
            return None;
        }
        let y_end = y.checked_add(h)?;
        if y_end > self.height {
            return None;
        }

        if self.mcus_per_row == 0 || self.restart_interval == 0 {
            return None;
        }

        let dy = u32::from(self.vertical_context);
        let mr0 = y.saturating_sub(dy) / self.mcu_h;
        let mr1 = y_end
            .saturating_add(dy)
            .min(self.height)
            .div_ceil(self.mcu_h);
        if mr1 <= mr0 {
            return None;
        }

        // Windowing only works when MCU-row boundaries coincide with restart
        // interval boundaries. Two aligned layouts cover the cases seen in the
        // wild; anything else falls back to a full decode.
        //
        //  (a) restart_interval >= one MCU row (restart_interval % mcus_per_row
        //      == 0): each interval spans `rows_per_interval` whole MCU rows. We
        //      can only cut on interval boundaries, so the band snaps out to the
        //      nearest enclosing intervals.
        //  (b) restart_interval < one MCU row (mcus_per_row % restart_interval
        //      == 0, the usual Hamamatsu/Aperio NDPI layout): each MCU row is an
        //      exact whole number of intervals, so any MCU-row boundary is also
        //      an interval boundary and the band is exactly [mr0, mr1).
        let (band_mr0, band_mr1, i0, i1) = if self.restart_interval % self.mcus_per_row == 0 {
            let rows_per_interval = self.restart_interval / self.mcus_per_row;
            if rows_per_interval == 0 {
                return None;
            }
            let i0 = mr0 / rows_per_interval;
            let i1 = mr1.div_ceil(rows_per_interval);
            let band_mr0 = i0 * rows_per_interval;
            let band_mr1 = (i1 * rows_per_interval).min(self.mcu_rows);
            (band_mr0, band_mr1, i0 as usize, i1 as usize)
        } else if self.mcus_per_row % self.restart_interval == 0 {
            let intervals_per_row = self.mcus_per_row / self.restart_interval;
            let i0 = mr0 * intervals_per_row;
            let i1 = mr1 * intervals_per_row;
            (mr0, mr1, i0 as usize, i1 as usize)
        } else {
            return None;
        };

        let i1 = i1.min(self.restart_offsets.len());
        if i0 >= self.restart_offsets.len() || i1 <= i0 {
            return None;
        }

        let band_y0 = band_mr0 * self.mcu_h;
        let band_end = (band_mr1 * self.mcu_h).min(self.height);
        if band_end <= band_y0 {
            return None;
        }
        let band_height = band_end - band_y0;

        // Build the synthetic JPEG: patched header + selected intervals + EOI.
        let scan_from = self.restart_offsets[i0];
        let scan_to = if i1 < self.restart_offsets.len() {
            // Stop just before the RSTn marker that begins interval i1.
            self.restart_offsets[i1].checked_sub(2)?
        } else {
            self.scan_end
        };
        if scan_from > scan_to {
            return None;
        }
        Some((band_y0, band_height, scan_from, scan_to))
    }

    /// Decode the restart intervals `scan` (see [`Self::band`]) as the band of
    /// `band_height` rows starting at `band_y0`.
    fn decode_scan(
        &self,
        scan: &[u8],
        band_y0: u32,
        band_height: u32,
        color: JpegColor,
    ) -> Result<DecodedBand> {
        let mut synthetic = self.header.header.clone();
        let hb = (band_height as u16).to_be_bytes();
        synthetic[self.header.sof_height_offset] = hb[0];
        synthetic[self.header.sof_height_offset + 1] = hb[1];

        synthetic.reserve(scan.len() + 2);
        // Renumber RSTn markers so the cycle restarts RST0,RST1,…,RST7 from the
        // synthetic start (the decoder counts restart markers from zero).
        let mut rst = 0u8;
        let mut j = 0usize;
        while j < scan.len() {
            let b = scan[j];
            if b == 0xFF && j + 1 < scan.len() {
                let m = scan[j + 1];
                if m == 0x00 {
                    synthetic.push(0xFF);
                    synthetic.push(0x00);
                    j += 2;
                    continue;
                }
                if (0xD0..=0xD7).contains(&m) {
                    synthetic.push(0xFF);
                    synthetic.push(0xD0 | (rst & 0x07));
                    rst = rst.wrapping_add(1) & 0x07;
                    j += 2;
                    continue;
                }
            }
            synthetic.push(b);
            j += 1;
        }
        synthetic.push(0xFF);
        synthetic.push(0xD9);

        decompress_jpeg_color(&synthetic, color).map(|pixels| DecodedBand {
            pixels,
            band_x0: 0,
            band_width: self.width,
            band_y0,
            band_height,
        })
    }

    /// Decode with the default color transform for a JPEG stored at offset 0 of
    /// `reader`. With sub-row restarts, narrow regions also skip unrelated
    /// columns while keeping the surrounding chroma samples.
    #[cfg(feature = "gpl")]
    pub(crate) fn decode_rows_default_from<R: Read + Seek>(
        &self,
        reader: &mut R,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Option<Result<DecodedBand>> {
        self.decode_region_from(reader, 0, x, y, w, h, JpegColor::Default)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decode_region_from<R: Read + Seek>(
        &self,
        reader: &mut R,
        offset: u64,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        color: JpegColor,
    ) -> Option<Result<DecodedBand>> {
        let (band_y0, band_height, scan_from, scan_to) = self.band(y, h)?;
        if (w < self.width && self.restart_interval < self.mcus_per_row)
            || self.width.saturating_mul(band_height) > MAX_WINDOW_PIXELS
        {
            if let Some(result) = decode_restart_window(
                reader,
                offset,
                self.scan_end as u64,
                &self.restart_offsets,
                &self.header,
                self.width,
                self.height,
                x,
                y,
                w,
                h,
                color,
            ) {
                return Some(result);
            }
        }
        Some(
            read_at(
                reader,
                offset.checked_add(scan_from as u64)?,
                scan_to - scan_from,
            )
            .and_then(|scan| self.decode_scan(&scan, band_y0, band_height, color)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_index_falls_back_for_separate_component_scans() {
        let mut bytes = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 17, 8, 0, 8, 0, 8, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0,
            0xff, 0xdd, 0, 4, 0, 1,
        ];
        for component in 1..=3 {
            bytes.extend([0xff, 0xda, 0, 8, 1, component, 0, 0, 63, 0, 0x3f]);
        }
        bytes.extend([0xff, 0xd9]);
        assert!(index(&bytes).is_none());
    }

    #[test]
    fn grayscale_restart_rows_are_one_block_even_with_2x2_sampling() {
        let mut bytes = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 16, 0, 8, 1, 1, 0x22, 0, 0xff, 0xdd, 0, 4, 0, 1,
            0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0,
        ];
        let scan = bytes.len();
        bytes.extend([0x3f, 0xff, 0xd0, 0x3f, 0xff, 0xd9]);
        assert_eq!(
            index(&bytes).unwrap().band(8, 8),
            Some((8, 8, scan + 3, scan + 4))
        );
        bytes.drain(scan + 1..scan + 3);
        assert!(index(&bytes).is_none());
    }

    #[test]
    fn restart_crops_retain_chroma_context_and_stream_offsets() {
        // Nine 4:2:0 MCUs, each in its own restart interval. Alternate
        // Cb = 160 and 96 so both horizontal and vertical seams are visible.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([8; 64]);
        jpeg.extend([
            0xff, 0xc0, 0, 17, 8, 0, 48, 0, 48, 3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0,
        ]);
        // DC: 0 = category 0, 10 = category 6. AC: 0 = EOB.
        jpeg.extend([0xff, 0xc4, 0, 39, 0, 1, 1]);
        jpeg.extend([0; 14]);
        jpeg.extend([0, 6, 0x10, 1]);
        jpeg.extend([0; 16]);
        let dri = jpeg.len();
        jpeg.extend([0xff, 0xdd, 0, 4, 0, 1]);
        jpeg.extend([0xff, 0xda, 0, 12, 3, 1, 0, 2, 0, 3, 0, 0, 63, 0]);
        let start = jpeg.len();
        for mcu in 0..9 {
            if mcu > 0 {
                jpeg.extend([0xff, 0xcf + mcu]);
            }
            jpeg.extend([0, if mcu % 2 == 0 { 0xa0 } else { 0x9f }, 0x1f]);
        }
        jpeg.extend([0xff, 0xd9]);
        let full = decompress_jpeg_color(&jpeg, JpegColor::Default).unwrap();
        assert_ne!(full[2], full[24 * 3 + 2]);
        // A single-byte buffer splits every marker in the entropy data.
        let mut stream = std::io::BufReader::with_capacity(1, jpeg.as_slice());
        let index = index_from(&mut stream).unwrap().unwrap();
        assert_eq!(
            index.restart_offsets,
            (0..9).map(|i| start + 5 * i).collect::<Vec<_>>()
        );
        let band = index
            .decode_rows(&jpeg, 16, 16, JpegColor::Default)
            .unwrap()
            .unwrap();
        let markers = index
            .restart_offsets
            .iter()
            .map(|&v| v as u64)
            .collect::<Vec<_>>();
        let ndpi = decode_rows_ndpi(
            &mut std::io::Cursor::new(&jpeg),
            0,
            jpeg.len() as u64,
            &markers,
            None,
            48,
            48,
            16,
            16,
            16,
            16,
            JpegColor::Default,
        )
        .unwrap()
        .unwrap();
        for base in [0u64, 1 << 33] {
            let shifted: Vec<_> = markers.iter().map(|m| m - markers[0] + base).collect();
            let decoded = decode_rows_ndpi(
                &mut std::io::Cursor::new(&jpeg),
                0,
                jpeg.len() as u64,
                &shifted,
                None,
                48,
                48,
                16,
                16,
                16,
                16,
                JpegColor::Default,
            )
            .unwrap()
            .unwrap();
            assert_eq!(decoded.pixels, ndpi.pixels);
        }
        for decoded in [band, ndpi] {
            for y in 16..32 {
                let pos = ((y - decoded.band_y0) * decoded.band_width + 16 - decoded.band_x0)
                    as usize
                    * 3;
                let origin = (y as usize * 48 + 16) * 3;
                assert_eq!(&decoded.pixels[pos..pos + 48], &full[origin..origin + 48]);
            }
        }
        // A TIFF strip can have a nonzero offset and separate quantization
        // tables. Test both with and without a strip SOI. Compare edge and
        // interior windows against the original full 4:2:0 decode.
        let mut tables = jpeg[..71].to_vec();
        tables.extend([0xff, 0xd9]);
        for soi in [false, true] {
            let mut file = vec![0; 23];
            if soi {
                file.extend([0xff, 0xd8]);
            }
            file.extend_from_slice(&jpeg[71..]);
            let len = file.len() as u64 - 23;
            let mut cursor = std::io::Cursor::new(file);
            let strip = index_strip(&mut cursor, 23, len, Some(&tables)).unwrap();
            for (x, y, w, h) in [
                (0, 0, 7, 7),
                (15, 15, 2, 2),
                (36, 36, 12, 12),
                (0, 21, 48, 3),
            ] {
                let b = strip
                    .decode_region_from(&mut cursor, 23, x, y, w, h, JpegColor::Default)
                    .unwrap()
                    .unwrap();
                for row in y..y + h {
                    let source = ((row - b.band_y0) * b.band_width + x - b.band_x0) as usize * 3;
                    let origin = (row * 48 + x) as usize * 3;
                    let n = w as usize * 3;
                    assert_eq!(&b.pixels[source..source + n], &full[origin..origin + n]);
                }
            }
        }
        // A three-pixel last MCU still uses vertical interpolation in a
        // full decode. A crop one pixel into that MCU must also use it.
        let mut edge = jpeg.clone();
        let width_pos = index.header.sof_width_offset;
        edge[width_pos..width_pos + 2].copy_from_slice(&35u16.to_be_bytes());
        let full = decompress_jpeg_color(&edge, JpegColor::Default).unwrap();
        let mut cursor = std::io::Cursor::new(&edge);
        let strip = index_strip(&mut cursor, 0, edge.len() as u64, None).unwrap();
        let band = strip
            .decode_region_from(&mut cursor, 0, 33, 16, 1, 1, JpegColor::Default)
            .unwrap()
            .unwrap();
        let src = ((16 - band.band_y0) * band.band_width + 33 - band.band_x0) as usize * 3;
        let dst = (16 * 35 + 33) * 3;
        assert_eq!(&band.pixels[src..src + 3], &full[dst..dst + 3]);

        // Unwindowable streams do not need a scan of all entropy bytes.
        jpeg.drain(dri..dri + 6);
        let mut stream = jpeg.as_slice();
        assert!(index_from(&mut stream).unwrap().is_none());
        assert_eq!(stream.len(), jpeg.len() - (start - 6));
    }

    #[test]
    fn narrow_windows_budget_whole_restart_intervals() {
        // One column across 32K rows would otherwise decode 134M pixels.
        let (cols, rows) = window_steps(1, 32768, 4096, 32768, 16).unwrap();
        assert_eq!(cols, 1);
        assert!(rows > 0 && (rows + 32) * 4096 <= MAX_WINDOW_PIXELS);
        assert!(window_steps(1, rows, 4096, rows + 32, 16).is_none());
    }

    #[test]
    fn narrow_crop_budgets_restarts_spanning_two_mcu_rows() {
        // At 4096 px wide, DRI=1024 covers two full grayscale MCU rows.
        // A 1-column crop crosses the 8-Mpixel band limit at 2048 rows.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([1; 64]);
        jpeg.extend([0xff, 0xc0, 0, 11, 8, 8, 16, 16, 0, 1, 1, 0x11, 0]);
        jpeg.extend([0xff, 0xc4, 0, 38, 0, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0x10, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0xff, 0xdd, 0, 4, 4, 0]);
        jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
        for row in 0..129 {
            if row > 0 {
                jpeg.extend([0xff, 0xd0 + ((row - 1) % 8) as u8]);
            }
            // Each block consumes a zero DC bit and an EOB bit.
            jpeg.extend([0; 256]);
        }
        jpeg.extend([0xff, 0xd9]);
        let index = index(&jpeg).unwrap();
        let band = index
            .decode_region_from(
                &mut std::io::Cursor::new(&jpeg),
                0,
                4095,
                1,
                1,
                2048,
                JpegColor::Default,
            )
            .unwrap()
            .unwrap();
        assert_eq!((band.band_x0, band.band_y0), (4095, 1));
        assert_eq!((band.band_width, band.band_height), (1, 2048));
        assert_eq!(band.pixels, vec![128; 2048]);
    }

    #[test]
    fn ndpi_windows_can_cross_the_jpeg_dimension_limit() {
        // A 0x0 SOF, as in NDPI. The last two crops each need just one
        // pixel on either side of a 32768-pixel restart boundary.
        for (width, height, ri, x, y, w, h) in [
            (65549u32, 8u32, 2u16, 1, 1, 65548, 7),
            (16, 65541, 2, 1, 1, 15, 65540),
            (65536, 8, 4096, 32767, 1, 2, 1),
            (8, 65536, 4096, 1, 32767, 1, 2),
        ] {
            let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
            jpeg.extend([1; 64]);
            jpeg.extend([0xff, 0xc0, 0, 11, 8, 0, 0, 0, 0, 1, 1, 0x11, 0]);
            jpeg.extend([0xff, 0xc4, 0, 38, 0, 1]);
            jpeg.extend([0; 16]);
            jpeg.extend([0x10, 1]);
            jpeg.extend([0; 16]);
            jpeg.extend([0xff, 0xdd, 0, 4]);
            jpeg.extend(ri.to_be_bytes());
            jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
            let mut markers = Vec::new();
            let blocks = width.div_ceil(8) * height.div_ceil(8);
            for i in 0..blocks.div_ceil(u32::from(ri)) {
                if i != 0 {
                    jpeg.extend([0xff, 0xd0 + ((i - 1) % 8) as u8]);
                }
                markers.push(jpeg.len() as u64);
                if ri == 2 {
                    jpeg.push(0x0f);
                } else {
                    jpeg.extend([0; 1024]); // 4096 gray blocks, two bits each
                }
            }
            jpeg.extend([0xff, 0xd9]);
            let band = decode_rows_ndpi(
                &mut std::io::Cursor::new(&jpeg),
                0,
                jpeg.len() as u64,
                &markers,
                None,
                width,
                height,
                x,
                y,
                w,
                h,
                JpegColor::Default,
            )
            .unwrap()
            .unwrap();
            assert_eq!((band.band_x0, band.band_y0), (x, y));
            assert_eq!((band.band_width, band.band_height), (w, h));
            assert_eq!(band.pixels, vec![128; (w * h) as usize]);
        }
    }

    #[test]
    fn ndpi_edge_tile_sof_matches_its_partial_mcu_rows() {
        // Grayscale, two blocks per interval, 2 columns and 3 MCU rows.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([1; 64]);
        jpeg.extend([0xff, 0xc0, 0, 11, 8, 0, 21, 0, 31, 1, 1, 0x11, 0]);
        jpeg.extend([0xff, 0xc4, 0, 38, 0, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0x10, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0xff, 0xdd, 0, 4, 0, 2]);
        jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
        let mut markers = Vec::new();
        for i in 0..6 {
            if i != 0 {
                jpeg.extend([0xff, 0xcf + i]);
            }
            markers.push(jpeg.len() as u64);
            jpeg.push(0x0f);
        }
        jpeg.extend([0xff, 0xd9]);
        let mut file = std::io::Cursor::new(&jpeg);
        #[cfg(feature = "gpl")]
        {
            // A VMS ROI contained in the last interval does not need the
            // preceding column, even on a partial final MCU row.
            let index = index(&jpeg).unwrap();
            let band = index
                .decode_rows_default_from(&mut file, 17, 18, 12, 2)
                .unwrap()
                .unwrap();
            assert_eq!((band.band_x0, band.band_y0), (16, 16));
            assert_eq!((band.band_width, band.band_height), (15, 5));
            assert_eq!(band.pixels, vec![128; 75]);
        }
        let tiles = NdpiTiles::new(&mut file, 0, jpeg.len() as u64, markers, None, 31, 21).unwrap();
        for (col, row, w, h) in [(0, 0, 16, 16), (1, 1, 15, 5)] {
            let bounds = tiles.grid.bounding_box(col, row).unwrap();
            assert_eq!((bounds.width, bounds.height), (w, h));
            let tile = tiles.compressed_tile(&mut file, col, row).unwrap().unwrap();
            let last_rst = if row == 0 { 0xd1 } else { 0xd0 };
            assert!(tile.ends_with(&[0xff, last_rst, 0xff, 0xd9]));
            assert_eq!(
                decompress_jpeg_color(&tile, JpegColor::Default).unwrap(),
                vec![128; (w * h) as usize]
            );
        }
    }

    #[test]
    fn ndpi_grid_rejects_cross_row_restarts_and_keeps_physical_offsets() {
        let path = std::env::temp_dir().join(format!("bf-ndpi-restart-{}.jpg", std::process::id()));
        // Abbreviated, one-component stream with a DRI of 16 MCUs.
        let mut bytes = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 0, 0, 0, 1, 1, 0x11, 0, 0xff, 0xdd, 0, 4, 0, 16,
            0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0,
        ];
        let scan = bytes.len() as u64;
        bytes.extend([0x42, 0xff, 0xd0, 0x43, 0xff, 0xd9]);
        std::fs::write(&path, &bytes).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        let tables = [0xff, 0xd8, 0xff, 0xfe, 0, 4, 1, 2, 0xff, 0xd9];
        let mut grid = |width| {
            NdpiTiles::new(
                &mut file,
                0,
                bytes.len() as u64,
                vec![scan, scan + 3],
                Some(&tables),
                width,
                8,
            )
        };
        assert!(grid(2056).is_err());
        let tiles = grid(256).unwrap();
        let tile = tiles.compressed_tile(&mut file, 1, 0).unwrap().unwrap();
        assert_eq!(&tile[..8], &tables[..8]);
        assert_eq!(tile[scan as usize + 6], 0x43);
        std::fs::remove_file(path).unwrap();
    }
}
