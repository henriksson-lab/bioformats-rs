//! Becker & Hickl SPC / SDT FLIM format reader.
//!
//! The SDT (Single Photon Counting Data) file format is used by Becker & Hickl
//! TCSPC modules for fluorescence lifetime imaging (FLIM).
//!
//! File structure:
//!   - 18-byte ASCII ident: "SPC-130 Data File " (or SPC-140, SPC-630, etc.)
//!   - SPCFileHeader (binary fields): info_offs, info_length, setup_offs,
//!     setup_length, data_block_offs, no_of_data_blocks, data_block_length,
//!     meas_desc_block_offs, no_of_meas_desc_blocks, meas_desc_block_length
//!   - Info text block (ASCII)
//!   - Setup text block (ASCII, contains parameter lines like "sp_img_x:512")
//!   - Measurement descriptor blocks (binary)
//!   - Data blocks (16-bit photon counts: [n_t × n_x × n_y])
//!
//! The setup block contains keys of the form:  sp_img_x, sp_img_y, sp_ADC_RE
//! (ADC resolution = number of time channels).

use crate::common::io::InputFile as File;
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue, ModuloAnnotation};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::{crop_full_plane, validate_region};

const SDT_MAX_CURVE_PAYLOAD_BYTES: u64 = 128 * 1024 * 1024;
const SDT_MAX_ZIP_HEADER_PREVIEW_BYTES: usize = 256;
const SDT_MAX_ZIP_FILE_NAME_PREVIEW_BYTES: usize = 64;
const SDT_REGION_CACHE_SLOTS: usize = 2;
const SDT_REGION_CACHE_MAX_BINS: usize = 64;
const SDT_REGION_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

fn r_i16_le(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}
fn r_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn r_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn r_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn r_f32_le(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[derive(Clone, Debug)]
struct SdtBlock {
    data_offset: u64,
    next_block_offset: u64,
}

/// Dimensions extracted from the SPC ASCII setup block (SDTInfo.java:534-565).
#[derive(Clone, Copy, Debug)]
struct SdtSetup {
    /// SP_SCAN_X — scanning width.
    scan_x: u32,
    /// SP_SCAN_Y — scanning height.
    scan_y: u32,
    /// SP_ADC_RE — number of time (lifetime) bins.
    adc_re: u32,
    /// SP_SCAN_RX — number of routing/spectral channels.
    scan_rx: u32,
    /// SP_IMG_X — image width (used for measMode 13).
    img_x: u32,
    /// SP_IMG_Y — image height (used for measMode 13).
    img_y: u32,
}

#[derive(Clone, Copy, Debug)]
struct SdtSetupInfo {
    setup: SdtSetup,
    mcsta_points: u32,
}

/// Parse setup text block for image dimensions, mirroring SDTInfo.java's
/// exact key matching (`#SP [SP_SCAN_X,I,...]` etc.).
fn parse_sdt_setup(text: &str) -> SdtSetup {
    let mut s = SdtSetup {
        scan_x: 0,
        scan_y: 0,
        adc_re: 0,
        scan_rx: 0,
        img_x: 0,
        img_y: 0,
    };
    for line in text.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        // Match the most specific keys first; the order matters because some
        // keys are substrings of others would-be but the SDT keys are distinct.
        if low.contains("sp_scan_rx") {
            if let Some(v) = extract_int(t) {
                s.scan_rx = v;
            }
        } else if low.contains("sp_scan_x") {
            if let Some(v) = extract_int(t) {
                s.scan_x = v;
            }
        } else if low.contains("sp_scan_y") {
            if let Some(v) = extract_int(t) {
                s.scan_y = v;
            }
        } else if low.contains("sp_adc_re") || low.contains("adc_re") {
            if let Some(v) = extract_int(t) {
                s.adc_re = v;
            }
        } else if low.contains("sp_img_x") {
            if let Some(v) = extract_int(t) {
                s.img_x = v;
            }
        } else if low.contains("sp_img_y") {
            if let Some(v) = extract_int(t) {
                s.img_y = v;
            }
        }
    }
    s
}

fn extract_int(s: &str) -> Option<u32> {
    // Find the last sequence of digits in the string
    let mut last: Option<u32> = None;
    let mut acc = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            acc.push(c);
        } else if !acc.is_empty() {
            if let Ok(v) = acc.parse::<u32>() {
                last = Some(v);
            }
            acc.clear();
        }
    }
    if !acc.is_empty() {
        if let Ok(v) = acc.parse::<u32>() {
            last = Some(v);
        }
    }
    last
}

#[allow(clippy::too_many_arguments)]
fn read_sdt_raw_region_window(
    f: &mut File,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    time_bins: usize,
    first_time_bin: usize,
    bins: usize,
    padded_width: usize,
) -> Result<Vec<u8>> {
    let row_len = padded_width
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT row size overflow".into()))?;
    let in_row_offset = x
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT region x offset overflow".into()))?;
    let in_row_len = w
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT region row size overflow".into()))?;
    let out_row_len = w
        .checked_mul(2)
        .ok_or_else(|| BioFormatsError::Format("SDT output row size overflow".into()))?;
    let out_plane_bytes = h
        .checked_mul(out_row_len)
        .ok_or_else(|| BioFormatsError::Format("SDT output plane size overflow".into()))?;
    let mut row = vec![0u8; in_row_len];
    let mut out = vec![
        0u8;
        bins.checked_mul(out_plane_bytes).ok_or_else(|| {
            BioFormatsError::Format("SDT output region cache size overflow".into())
        })?
    ];
    let channel_start = f.stream_position().map_err(BioFormatsError::Io)?;

    for row_idx in 0..h {
        let offset = (y + row_idx)
            .checked_mul(row_len)
            .and_then(|v| v.checked_add(in_row_offset))
            .ok_or_else(|| BioFormatsError::Format("SDT region seek offset overflow".into()))?;
        f.seek(SeekFrom::Start(
            channel_start
                .checked_add(offset as u64)
                .ok_or_else(|| BioFormatsError::Format("SDT region seek offset overflow".into()))?,
        ))
        .map_err(BioFormatsError::Io)?;
        f.read_exact(&mut row).map_err(BioFormatsError::Io)?;
        copy_time_bin_window_row(
            &row,
            &mut out,
            time_bins,
            first_time_bin,
            bins,
            row_idx,
            out_plane_bytes,
            out_row_len,
        );
    }
    Ok(out)
}

/// Width padded up to a multiple of 4 pixels, per SDTReader.java:176:
/// `paddedWidth = sizeX + ((4 - (sizeX % 4)) % 4)`.
fn padded_width(size_x: usize) -> usize {
    size_x + ((4 - (size_x % 4)) % 4)
}

/// Effective on-disk row width, replicating the padding-removal heuristic in
/// SDTReader.java:176-190. Rows are normally stored at a width padded up to a
/// multiple of 4 pixels, but if the padded plane would overrun the block while
/// the unpadded plane fits, the padding is dropped and `size_x` is used.
fn effective_padded_width(
    size_x: usize,
    size_y: usize,
    times: usize,
    size_c: usize,
    block_size: u64,
) -> usize {
    const BPP: usize = 2;
    let padded = padded_width(size_x);
    let plane_size = (padded * size_y * times * BPP) as u64;
    if padded > size_x
        && plane_size.saturating_mul(size_c as u64) > block_size
        && ((plane_size / padded as u64) * size_x as u64 * size_c as u64) <= block_size
    {
        size_x
    } else {
        padded
    }
}

/// Apply the Becker & Hickl count-increment division (SDTReader.java:278-295).
/// When `incr > 1`, each 16-bit little-endian sample is divided by `incr`;
/// negative values (sign bit set) are treated as unsigned before dividing.
fn apply_sdt_incr(buf: &mut [u8], incr: u16) {
    if incr <= 1 {
        return;
    }
    let incr = incr as i32;
    for chunk in buf.as_chunks_mut::<2>().0 {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]);
        let result: i16 = if s > 0 {
            (s as i32 / incr) as i16
        } else {
            let ii = (s as u16) as i32; // s & 0xffff
            (ii / incr) as i16
        };
        chunk.copy_from_slice(&result.to_le_bytes());
    }
}

/// `ZipInputStream.skip(len)` as used by SDTReader.openBytes: skipping past
/// the end of the decompressed entry is not an error, it just skips less.
fn read_exact_discard<R: Read>(reader: &mut R, mut len: usize, context: &str) -> Result<()> {
    let mut buf = [0u8; 65536];
    while len > 0 {
        let n = len.min(buf.len());
        let got = reader
            .read(&mut buf[..n])
            .map_err(|e| BioFormatsError::Codec(format!("SDT ZIP {context} skip failed: {e}")))?;
        if got == 0 {
            break;
        }
        len -= got;
    }
    Ok(())
}

/// SDTReader.readPixels (ZIP branch): read until `rowBuf` is full or the
/// entry ends. Bytes past the end keep their previous contents.
fn read_pixels<R: Read>(reader: &mut R, row_buf: &mut [u8]) -> Result<()> {
    let mut nread = 0;
    while nread < row_buf.len() {
        let n = reader
            .read(&mut row_buf[nread..])
            .map_err(|e| BioFormatsError::Codec(format!("SDT ZIP region decode failed: {e}")))?;
        if n == 0 {
            break;
        }
        nread += n;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_sdt_zip_region_window(
    f: &mut File,
    block: &SdtBlock,
    size_y: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    time_bins: usize,
    first_time_bin: usize,
    bins: usize,
    channel: usize,
    padded_width: usize,
) -> Result<Vec<u8>> {
    let compressed_len = compressed_block_len(f, block)?;
    let mut compressed = vec![0u8; compressed_len];
    f.read_exact(&mut compressed).map_err(BioFormatsError::Io)?;
    let payload = zip_deflate_payload(&compressed)?;
    let mut decoder = flate2::read::DeflateDecoder::new(Cursor::new(payload));

    let row_len = padded_width
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT row size overflow".into()))?;
    let in_row_offset = x
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT region x offset overflow".into()))?;
    let in_row_len = w
        .checked_mul(time_bins)
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT region row size overflow".into()))?;
    let out_row_len = w
        .checked_mul(2)
        .ok_or_else(|| BioFormatsError::Format("SDT output row size overflow".into()))?;
    let out_plane_bytes = h
        .checked_mul(out_row_len)
        .ok_or_else(|| BioFormatsError::Format("SDT output plane size overflow".into()))?;
    let channel_plane_size = padded_width
        .checked_mul(size_y)
        .and_then(|v| v.checked_mul(time_bins))
        .and_then(|v| v.checked_mul(2))
        .ok_or_else(|| BioFormatsError::Format("SDT channel plane size overflow".into()))?;
    let channel_skip = channel
        .checked_mul(channel_plane_size)
        .ok_or_else(|| BioFormatsError::Format("SDT channel skip overflow".into()))?;
    read_exact_discard(&mut decoder, channel_skip, "channel")?;

    let y_skip = y
        .checked_mul(row_len)
        .ok_or_else(|| BioFormatsError::Format("SDT region y skip overflow".into()))?;
    read_exact_discard(&mut decoder, y_skip, "leading rows")?;

    let suffix_len = row_len
        .checked_sub(in_row_offset)
        .and_then(|v| v.checked_sub(in_row_len))
        .ok_or_else(|| BioFormatsError::Format("SDT region row range overflows".into()))?;
    let mut row = vec![0u8; in_row_len];
    let mut out = vec![
        0u8;
        bins.checked_mul(out_plane_bytes).ok_or_else(|| {
            BioFormatsError::Format("SDT output region cache size overflow".into())
        })?
    ];

    for row_idx in 0..h {
        read_exact_discard(&mut decoder, in_row_offset, "row prefix")?;
        read_pixels(&mut decoder, &mut row)?;
        copy_time_bin_window_row(
            &row,
            &mut out,
            time_bins,
            first_time_bin,
            bins,
            row_idx,
            out_plane_bytes,
            out_row_len,
        );
        if row_idx + 1 < h {
            read_exact_discard(&mut decoder, suffix_len, "row suffix")?;
        }
    }
    Ok(out)
}

fn read_sdt_zip_payload_bounded(
    f: &mut File,
    block: &SdtBlock,
    max_decoded_bytes: u64,
    context: &str,
) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(block.data_offset))
        .map_err(BioFormatsError::Io)?;
    let compressed_len = compressed_block_len(f, block)?;
    let mut compressed = vec![0u8; compressed_len];
    f.read_exact(&mut compressed).map_err(BioFormatsError::Io)?;
    let payload = zip_deflate_payload(&compressed)?;
    let decoder = flate2::read::DeflateDecoder::new(Cursor::new(payload));
    let mut limited = decoder.take(max_decoded_bytes + 1);
    let mut decoded = Vec::new();
    limited
        .read_to_end(&mut decoded)
        .map_err(|e| BioFormatsError::Codec(format!("SDT ZIP {context} decode failed: {e}")))?;
    if decoded.len() as u64 > max_decoded_bytes {
        return Err(BioFormatsError::Codec(format!(
            "SDT ZIP {context} decoded payload exceeds bounded limit of {max_decoded_bytes} bytes"
        )));
    }
    Ok(decoded)
}

#[allow(clippy::too_many_arguments)]
fn copy_time_bin_window_row(
    row: &[u8],
    out: &mut [u8],
    time_bins: usize,
    first_time_bin: usize,
    bins: usize,
    row_index: usize,
    out_plane_bytes: usize,
    out_row_bytes: usize,
) {
    for b in 0..bins {
        let sample_offset = (first_time_bin + b) * 2;
        let out_base = b * out_plane_bytes + row_index * out_row_bytes;
        for x in 0..out_row_bytes / 2 {
            let input = (x * time_bins * 2) + sample_offset;
            out[out_base + x * 2..out_base + x * 2 + 2].copy_from_slice(&row[input..input + 2]);
        }
    }
}

fn compressed_block_len(f: &File, block: &SdtBlock) -> Result<usize> {
    let file_len = f.len()?;
    let end = if block.next_block_offset > block.data_offset {
        block.next_block_offset
    } else {
        file_len
    };
    let len = end
        .checked_sub(block.data_offset)
        .ok_or_else(|| BioFormatsError::Format("SDT compressed block range is invalid".into()))?;
    usize::try_from(len)
        .map_err(|_| BioFormatsError::Format("SDT compressed block is too large".into()))
}

fn zip_deflate_payload(block: &[u8]) -> Result<&[u8]> {
    if block.len() < 30 || &block[..4] != b"PK\x03\x04" {
        return Err(BioFormatsError::Codec(
            "SDT compressed block is not a ZIP local file header".into(),
        ));
    }
    let method = r_u16_le(block, 8);
    if method != 8 {
        return Err(BioFormatsError::Codec(format!(
            "unsupported SDT ZIP compression method {method}"
        )));
    }
    let name_len = r_u16_le(block, 26) as usize;
    let extra_len = r_u16_le(block, 28) as usize;
    let payload_offset = 30usize
        .checked_add(name_len)
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| BioFormatsError::Format("SDT ZIP header size overflow".into()))?;
    if payload_offset > block.len() {
        return Err(BioFormatsError::Codec(
            "SDT ZIP local header extends beyond data block".into(),
        ));
    }
    Ok(&block[payload_offset..])
}

fn read_sdt_block_prefix(f: &mut File, block: &SdtBlock, max_len: usize) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(block.data_offset))
        .map_err(BioFormatsError::Io)?;
    let block_len = compressed_block_len(f, block)?;
    let mut prefix = vec![0u8; block_len.min(max_len)];
    f.read_exact(&mut prefix).map_err(BioFormatsError::Io)?;
    Ok(prefix)
}

fn insert_sdt_curve_zip_header_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    prefix: &[u8],
    block_len: u64,
) {
    meta_map.insert(
        "sdt_curve_compressed_block_length".into(),
        MetadataValue::Int(block_len as i64),
    );
    if !prefix.is_empty() {
        meta_map.insert(
            "sdt_curve_zip_leading_bytes".into(),
            MetadataValue::Bytes(prefix[..prefix.len().min(16)].to_vec()),
        );
    }
    if prefix.len() < 30 || &prefix[..4] != b"PK\x03\x04" {
        return;
    }

    let flags = r_u16_le(prefix, 6);
    let method = r_u16_le(prefix, 8);
    let compressed_size = r_u32_le(prefix, 18);
    let uncompressed_size = r_u32_le(prefix, 22);
    let name_len = r_u16_le(prefix, 26) as usize;
    let extra_len = r_u16_le(prefix, 28) as usize;
    let payload_offset = 30usize
        .checked_add(name_len)
        .and_then(|v| v.checked_add(extra_len));

    meta_map.insert(
        "sdt_curve_zip_method".into(),
        MetadataValue::Int(method as i64),
    );
    meta_map.insert(
        "sdt_curve_zip_flags".into(),
        MetadataValue::Int(flags as i64),
    );
    meta_map.insert(
        "sdt_curve_zip_declared_compressed_size".into(),
        MetadataValue::Int(compressed_size as i64),
    );
    meta_map.insert(
        "sdt_curve_zip_declared_uncompressed_size".into(),
        MetadataValue::Int(uncompressed_size as i64),
    );
    meta_map.insert(
        "sdt_curve_zip_file_name_length".into(),
        MetadataValue::Int(name_len as i64),
    );
    meta_map.insert(
        "sdt_curve_zip_extra_length".into(),
        MetadataValue::Int(extra_len as i64),
    );
    if let Some(payload_offset) = payload_offset {
        meta_map.insert(
            "sdt_curve_zip_payload_offset".into(),
            MetadataValue::Int(payload_offset as i64),
        );
    }

    let name_start = 30;
    let name_end = name_start + name_len.min(SDT_MAX_ZIP_FILE_NAME_PREVIEW_BYTES);
    if name_start < prefix.len() {
        let available_end = name_end.min(prefix.len());
        let preview = String::from_utf8_lossy(&prefix[name_start..available_end]).into_owned();
        meta_map.insert(
            "sdt_curve_zip_file_name_preview".into(),
            MetadataValue::String(preview),
        );
    }
    if name_len > SDT_MAX_ZIP_FILE_NAME_PREVIEW_BYTES || 30 + name_len > prefix.len() {
        meta_map.insert(
            "sdt_curve_zip_file_name_preview_truncated".into(),
            MetadataValue::Bool(true),
        );
    }
}

fn read_sdt_setup_block(
    f: &mut File,
    setup_offs: u64,
    setup_length: usize,
    file_len: u64,
) -> Result<Option<SdtSetup>> {
    Ok(read_sdt_setup_info(f, setup_offs, setup_length, file_len)?.map(|s| s.setup))
}

fn read_sdt_setup_info(
    f: &mut File,
    setup_offs: u64,
    setup_length: usize,
    file_len: u64,
) -> Result<Option<SdtSetupInfo>> {
    if setup_offs == 0 || setup_length == 0 {
        return Ok(None);
    }
    if setup_offs >= file_len {
        return Err(BioFormatsError::Format(
            "SDT setup offset is beyond end of file".into(),
        ));
    }
    f.seek(SeekFrom::Start(setup_offs))
        .map_err(BioFormatsError::Io)?;
    let mut setup_buf = vec![0u8; setup_length.min(1 << 20)];
    let n = f.read(&mut setup_buf).map_err(BioFormatsError::Io)?;
    setup_buf.truncate(n);
    let text_end = binary_setup_marker(&setup_buf).unwrap_or(setup_buf.len());
    let text = String::from_utf8_lossy(&setup_buf[..text_end]).into_owned();
    Ok(Some(SdtSetupInfo {
        setup: parse_sdt_setup(&text),
        mcsta_points: parse_sdt_mcsta_points(&setup_buf),
    }))
}

fn binary_setup_marker(setup: &[u8]) -> Option<usize> {
    const BINARY_SETUP: &[u8] = b"BIN_PARA_BEGIN:\0";
    setup
        .windows(BINARY_SETUP.len())
        .position(|w| w == BINARY_SETUP)
        .filter(|&pos| pos > 0)
}

fn parse_sdt_mcsta_points(setup: &[u8]) -> u32 {
    // SDTInfo.java looks for BIN_PARA_BEGIN:\0, skips the next four bytes,
    // then treats the following position as the base for BH/SPC binary setup
    // offsets. MCS_TA.points is stored in the MCS image block at offset +8.
    const BINARY_SETUP_LEN: usize = b"BIN_PARA_BEGIN:\0".len();
    let Some(marker) = binary_setup_marker(setup) else {
        return 0;
    };
    let Some(base) = marker
        .checked_add(BINARY_SETUP_LEN)
        .and_then(|v| v.checked_add(4))
    else {
        return 0;
    };

    let Some(binhdrext_offset) = read_u32_at(setup, base + 84).map(|v| v as usize) else {
        return 0;
    };
    if binhdrext_offset == 0 {
        return 0;
    }
    let Some(binhdrext) = base.checked_add(binhdrext_offset) else {
        return 0;
    };
    let Some(mcs_img_offset) = read_u32_at(setup, binhdrext).map(|v| v as usize) else {
        return 0;
    };
    if mcs_img_offset == 0 {
        return 0;
    }
    let Some(mcsta_points_offset) = base
        .checked_add(mcs_img_offset)
        .and_then(|v| v.checked_add(8))
    else {
        return 0;
    };
    read_u16_at(setup, mcsta_points_offset)
        .map(u32::from)
        .unwrap_or(0)
}

fn read_u16_at(buf: &[u8], off: usize) -> Option<u16> {
    let bytes = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32_at(buf: &[u8], off: usize) -> Option<u32> {
    let bytes = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Parsed Becker & Hickl SDT header (a partial port of SDTInfo.java covering
/// the fields the reader needs: dimensions, channels, time bins, timepoints,
/// MCS-TA points, count increment, and per-data-block offsets/lengths).
#[derive(Clone, Copy, Debug)]
struct SdtMeasureInfo {
    meas_mode: i16,
    tac_r: f32,
    tac_g: i16,
    adc_re: i16,
    stopt: i16,
    incr: u16,
    scan_x: i32,
    scan_y: i32,
    scan_rx: i32,
}

/// MeasStopInfo descriptor sub-block (SDTInfo.java:798-836), present when
/// measDescBlockLength >= 211 + 60. Information collected when the measurement
/// is finished.
#[derive(Clone, Copy, Debug, Default)]
struct SdtMeasStopInfo {
    status: u16,
    flags: u16,
    stop_time: f32,
    cur_step: i32,
    cur_cycle: i32,
    cur_page: i32,
    min_sync_rate: f32,
    min_cfd_rate: f32,
    min_tac_rate: f32,
    min_adc_rate: f32,
    max_sync_rate: f32,
    max_cfd_rate: f32,
    max_tac_rate: f32,
    max_adc_rate: f32,
    reserved1: i32,
    reserved2: f32,
}

/// MeasFCSInfo descriptor sub-block (SDTInfo.java:839-871), present when
/// measDescBlockLength >= 211 + 60 + 38. Information collected when a FIFO
/// measurement is finished; describes the FCS / cross-FCS curve payloads.
#[derive(Clone, Copy, Debug, Default)]
struct SdtMeasFcsInfo {
    chan: u16,
    fcs_decay_calc: u16,
    mt_resol: u32,
    cortime: f32,
    calc_photons: u32,
    fcs_points: i32,
    end_time: f32,
    overruns: u16,
    fcs_type: u16,
    cross_chan: u16,
    mod_: u16,
    cross_mod: u16,
    cross_mt_resol: u32,
}

/// Extended MeasureInfo descriptor sub-block (SDTInfo.java:874-898), present
/// when measDescBlockLength >= 211 + 60 + 38 + 26. Valid for Camera mode or
/// FIFO_IMAGE mode.
#[derive(Clone, Copy, Debug, Default)]
struct SdtExtendedMeasureInfo {
    image_x: i32,
    image_y: i32,
    image_rx: i32,
    image_ry: i32,
    xy_gain: i16,
    master_clock: i16,
    adc_de: i16,
    det_type: i16,
    x_axis: i16,
}

/// MeasHISTInfo descriptor sub-block (SDTInfo.java:900-920), present when
/// measDescBlockLength >= 211 + 60 + 38 + 26 + 24. Extension of MeasFCSInfo for
/// the FIDA, FILDA and MCS histogram curve payloads.
#[derive(Clone, Copy, Debug, Default)]
struct SdtMeasHistInfo {
    fida_time: f32,
    filda_time: f32,
    fida_points: i32,
    filda_points: i32,
    mcs_time: f32,
    mcs_points: i32,
}

struct SdtInfo {
    width: u32,
    height: u32,
    time_bins: u32,
    channels: u32,
    timepoints: u32,
    mcsta_points: u32,
    incr: u16,
    meas_infos: Vec<SdtMeasureInfo>,
    meas_stop_info: Option<SdtMeasStopInfo>,
    meas_fcs_info: Option<SdtMeasFcsInfo>,
    extended_measure_info: Option<SdtExtendedMeasureInfo>,
    meas_hist_info: Option<SdtMeasHistInfo>,
    block_offsets: Vec<u64>,
    block_lengths: Vec<u64>,
    block_types: Vec<u16>,
    block_measure_descs: Vec<i16>,
}

fn parse_sdt_measure_info(mb: &[u8]) -> SdtMeasureInfo {
    // Field offsets within MeasureInfo (see SDTInfo.java order):
    //   9 (time) + 11 (date) + 16 (modSerNo) = 36; measMode short at 36.
    let meas_mode = r_i16_le(mb, 36);
    // tacR / tacG (SDTInfo.java:662-663), used for SDTReader's "time base".
    let tac_r = r_f32_le(mb, 64);
    let tac_g = r_i16_le(mb, 68);
    // adcRE short at offset 36+2 + 6*float(4)=24 + short(2)+float(4)
    //   + float(4)+short(2)+float(4)+float(4)+float(4) ... compute directly:
    // Build cumulative offset from the documented field sequence:
    // measMode(2), cfdLL..cfdHF(4 floats=16), synZC(4), synFD(2), synHF(4),
    // tacR(4), tacG(2), tacOF(4), tacLL(4), tacLH(4), adcRE(2)...
    let mut off = 36usize;
    off += 2; // measMode
    off += 16; // cfdLL,cfdLH,cfdZC,cfdHF
    off += 4; // synZC
    off += 2; // synFD
    off += 4; // synHF
    off += 4; // tacR
    off += 2; // tacG
    off += 4; // tacOF
    off += 4; // tacLL
    off += 4; // tacLH
    let adc_re = r_i16_le(mb, off);
    off += 2; // adcRE
    off += 2; // ealDE
    off += 2; // ncx
    off += 2; // ncy
    off += 2; // page (ushort)
    off += 4; // colT
    off += 4; // repT
    let stopt = r_i16_le(mb, off);
    off += 2; // stopt
    off += 1; // overfl (ubyte)
    off += 2; // useMotor
    off += 2; // steps (ushort)
    off += 4; // offset
    off += 2; // dither
    let incr = r_u16_le(mb, off);
    off += 2; // incr
    off += 2; // memBank
    off += 16; // modType
    off += 4; // synTH
    off += 2; // deadTimeComp
    off += 2; // polarityL
    off += 2; // polarityF
    off += 2; // polarityP
    off += 2; // linediv
    off += 2; // accumulate
    off += 4; // flbckY
    off += 4; // flbckX
    off += 4; // bordU
    off += 4; // bordL
    off += 4; // pixTime
    off += 2; // pixClk
    off += 2; // trigger
    let scan_x = r_i32_le(mb, off);
    off += 4; // scanX
    let scan_y = r_i32_le(mb, off);
    off += 4; // scanY
    let scan_rx = r_i32_le(mb, off);

    SdtMeasureInfo {
        meas_mode,
        tac_r,
        tac_g,
        adc_re,
        stopt,
        incr,
        scan_x,
        scan_y,
        scan_rx,
    }
}

/// Parse the MeasStopInfo descriptor sub-block (SDTInfo.java:798-836). `base`
/// is the offset of the sub-block within the descriptor buffer (211).
fn parse_sdt_meas_stop_info(mb: &[u8], base: usize) -> SdtMeasStopInfo {
    let mut off = base;
    let status = r_u16_le(mb, off);
    off += 2;
    let flags = r_u16_le(mb, off);
    off += 2;
    let stop_time = r_f32_le(mb, off);
    off += 4;
    let cur_step = r_i32_le(mb, off);
    off += 4;
    let cur_cycle = r_i32_le(mb, off);
    off += 4;
    let cur_page = r_i32_le(mb, off);
    off += 4;
    let min_sync_rate = r_f32_le(mb, off);
    off += 4;
    let min_cfd_rate = r_f32_le(mb, off);
    off += 4;
    let min_tac_rate = r_f32_le(mb, off);
    off += 4;
    let min_adc_rate = r_f32_le(mb, off);
    off += 4;
    let max_sync_rate = r_f32_le(mb, off);
    off += 4;
    let max_cfd_rate = r_f32_le(mb, off);
    off += 4;
    let max_tac_rate = r_f32_le(mb, off);
    off += 4;
    let max_adc_rate = r_f32_le(mb, off);
    off += 4;
    let reserved1 = r_i32_le(mb, off);
    off += 4;
    let reserved2 = r_f32_le(mb, off);
    SdtMeasStopInfo {
        status,
        flags,
        stop_time,
        cur_step,
        cur_cycle,
        cur_page,
        min_sync_rate,
        min_cfd_rate,
        min_tac_rate,
        min_adc_rate,
        max_sync_rate,
        max_cfd_rate,
        max_tac_rate,
        max_adc_rate,
        reserved1,
        reserved2,
    }
}

/// Parse the MeasFCSInfo descriptor sub-block (SDTInfo.java:839-871). `base`
/// is the offset of the sub-block within the descriptor buffer (271).
fn parse_sdt_meas_fcs_info(mb: &[u8], base: usize) -> SdtMeasFcsInfo {
    let mut off = base;
    let chan = r_u16_le(mb, off);
    off += 2;
    let fcs_decay_calc = r_u16_le(mb, off);
    off += 2;
    let mt_resol = r_u32_le(mb, off);
    off += 4;
    let cortime = r_f32_le(mb, off);
    off += 4;
    let calc_photons = r_u32_le(mb, off);
    off += 4;
    let fcs_points = r_i32_le(mb, off);
    off += 4;
    let end_time = r_f32_le(mb, off);
    off += 4;
    let overruns = r_u16_le(mb, off);
    off += 2;
    let fcs_type = r_u16_le(mb, off);
    off += 2;
    let cross_chan = r_u16_le(mb, off);
    off += 2;
    let mod_ = r_u16_le(mb, off);
    off += 2;
    let cross_mod = r_u16_le(mb, off);
    off += 2;
    let cross_mt_resol = r_u32_le(mb, off);
    SdtMeasFcsInfo {
        chan,
        fcs_decay_calc,
        mt_resol,
        cortime,
        calc_photons,
        fcs_points,
        end_time,
        overruns,
        fcs_type,
        cross_chan,
        mod_,
        cross_mod,
        cross_mt_resol,
    }
}

/// Parse the extended MeasureInfo descriptor sub-block (SDTInfo.java:874-898).
/// `base` is the offset of the sub-block within the descriptor buffer (309).
fn parse_sdt_extended_measure_info(mb: &[u8], base: usize) -> SdtExtendedMeasureInfo {
    let mut off = base;
    let image_x = r_i32_le(mb, off);
    off += 4;
    let image_y = r_i32_le(mb, off);
    off += 4;
    let image_rx = r_i32_le(mb, off);
    off += 4;
    let image_ry = r_i32_le(mb, off);
    off += 4;
    let xy_gain = r_i16_le(mb, off);
    off += 2;
    let master_clock = r_i16_le(mb, off);
    off += 2;
    let adc_de = r_i16_le(mb, off);
    off += 2;
    let det_type = r_i16_le(mb, off);
    off += 2;
    let x_axis = r_i16_le(mb, off);
    SdtExtendedMeasureInfo {
        image_x,
        image_y,
        image_rx,
        image_ry,
        xy_gain,
        master_clock,
        adc_de,
        det_type,
        x_axis,
    }
}

/// Parse the MeasHISTInfo descriptor sub-block (SDTInfo.java:900-920). `base`
/// is the offset of the sub-block within the descriptor buffer (335).
fn parse_sdt_meas_hist_info(mb: &[u8], base: usize) -> SdtMeasHistInfo {
    let mut off = base;
    let fida_time = r_f32_le(mb, off);
    off += 4;
    let filda_time = r_f32_le(mb, off);
    off += 4;
    let fida_points = r_i32_le(mb, off);
    off += 4;
    let filda_points = r_i32_le(mb, off);
    off += 4;
    let mcs_time = r_f32_le(mb, off);
    off += 4;
    let mcs_points = r_i32_le(mb, off);
    SdtMeasHistInfo {
        fida_time,
        filda_time,
        fida_points,
        filda_points,
        mcs_time,
        mcs_points,
    }
}

fn sdt_curve_variant(meas_mode: i16) -> Option<&'static str> {
    match meas_mode {
        3 => Some("FCS"),
        4 => Some("FIDA"),
        5 => Some("FILDA"),
        0 | 1 | 2 | 6 => Some("MCS/non-image curve"),
        _ => None,
    }
}

fn insert_sdt_measurement_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    meas: &SdtMeasureInfo,
) {
    meta_map.insert(
        "sdt_measurement_mode".into(),
        MetadataValue::Int(meas.meas_mode as i64),
    );
    meta_map.insert(
        "sdt_measurement_adc_re".into(),
        MetadataValue::Int(meas.adc_re as i64),
    );
    meta_map.insert(
        "sdt_measurement_stopt".into(),
        MetadataValue::Int(meas.stopt as i64),
    );
    meta_map.insert(
        "sdt_measurement_incr".into(),
        MetadataValue::Int(meas.incr as i64),
    );
    meta_map.insert(
        "sdt_measurement_scan_x".into(),
        MetadataValue::Int(meas.scan_x as i64),
    );
    meta_map.insert(
        "sdt_measurement_scan_y".into(),
        MetadataValue::Int(meas.scan_y as i64),
    );
    meta_map.insert(
        "sdt_measurement_scan_rx".into(),
        MetadataValue::Int(meas.scan_rx as i64),
    );
}

/// Emit MeasStopInfo.* metadata with the exact Java key names
/// (SDTInfo.java:818-835).
fn insert_sdt_meas_stop_info_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    s: &SdtMeasStopInfo,
) {
    let p = "MeasStopInfo.";
    meta_map.insert(format!("{p}status"), MetadataValue::Int(s.status as i64));
    meta_map.insert(format!("{p}flags"), MetadataValue::Int(s.flags as i64));
    meta_map.insert(
        format!("{p}stopTime"),
        MetadataValue::Float(s.stop_time as f64),
    );
    meta_map.insert(format!("{p}curStep"), MetadataValue::Int(s.cur_step as i64));
    meta_map.insert(
        format!("{p}curCycle"),
        MetadataValue::Int(s.cur_cycle as i64),
    );
    meta_map.insert(format!("{p}curPage"), MetadataValue::Int(s.cur_page as i64));
    meta_map.insert(
        format!("{p}minSyncRate"),
        MetadataValue::Float(s.min_sync_rate as f64),
    );
    meta_map.insert(
        format!("{p}minCfdRate"),
        MetadataValue::Float(s.min_cfd_rate as f64),
    );
    meta_map.insert(
        format!("{p}minTacRate"),
        MetadataValue::Float(s.min_tac_rate as f64),
    );
    meta_map.insert(
        format!("{p}minAdcRate"),
        MetadataValue::Float(s.min_adc_rate as f64),
    );
    meta_map.insert(
        format!("{p}maxSyncRate"),
        MetadataValue::Float(s.max_sync_rate as f64),
    );
    meta_map.insert(
        format!("{p}maxCfdRate"),
        MetadataValue::Float(s.max_cfd_rate as f64),
    );
    meta_map.insert(
        format!("{p}maxTacRate"),
        MetadataValue::Float(s.max_tac_rate as f64),
    );
    meta_map.insert(
        format!("{p}maxAdcRate"),
        MetadataValue::Float(s.max_adc_rate as f64),
    );
    meta_map.insert(
        format!("{p}reserved1"),
        MetadataValue::Int(s.reserved1 as i64),
    );
    meta_map.insert(
        format!("{p}reserved2"),
        MetadataValue::Float(s.reserved2 as f64),
    );
}

/// Emit MeasFCSInfo.* metadata with the exact Java key names
/// (SDTInfo.java:856-870).
fn insert_sdt_meas_fcs_info_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    f: &SdtMeasFcsInfo,
) {
    let p = "MeasFCSInfo.";
    meta_map.insert(format!("{p}chan"), MetadataValue::Int(f.chan as i64));
    meta_map.insert(
        format!("{p}fcsDecayCalc"),
        MetadataValue::Int(f.fcs_decay_calc as i64),
    );
    meta_map.insert(format!("{p}mtResol"), MetadataValue::Int(f.mt_resol as i64));
    meta_map.insert(
        format!("{p}cortime"),
        MetadataValue::Float(f.cortime as f64),
    );
    meta_map.insert(
        format!("{p}calcPhotons"),
        MetadataValue::Int(f.calc_photons as i64),
    );
    meta_map.insert(
        format!("{p}fcsPoints"),
        MetadataValue::Int(f.fcs_points as i64),
    );
    meta_map.insert(
        format!("{p}endTime"),
        MetadataValue::Float(f.end_time as f64),
    );
    meta_map.insert(
        format!("{p}overruns"),
        MetadataValue::Int(f.overruns as i64),
    );
    meta_map.insert(format!("{p}fcsType"), MetadataValue::Int(f.fcs_type as i64));
    meta_map.insert(
        format!("{p}crossChan"),
        MetadataValue::Int(f.cross_chan as i64),
    );
    meta_map.insert(format!("{p}mod"), MetadataValue::Int(f.mod_ as i64));
    meta_map.insert(
        format!("{p}crossMod"),
        MetadataValue::Int(f.cross_mod as i64),
    );
    // SDTInfo.java stores crossMtResol via Float.valueOf despite the field being
    // an unsigned long; mirror the resulting numeric value.
    meta_map.insert(
        format!("{p}crossMtResol"),
        MetadataValue::Float(f.cross_mt_resol as f64),
    );
}

/// Emit the extended MeasureInfo.* metadata with the exact Java key names
/// (SDTInfo.java:887-896).
fn insert_sdt_extended_measure_info_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    e: &SdtExtendedMeasureInfo,
) {
    let p = "MeasureInfo.";
    meta_map.insert(format!("{p}imageX"), MetadataValue::Int(e.image_x as i64));
    meta_map.insert(format!("{p}imageY"), MetadataValue::Int(e.image_y as i64));
    meta_map.insert(format!("{p}imageRX"), MetadataValue::Int(e.image_rx as i64));
    meta_map.insert(format!("{p}imageRY"), MetadataValue::Int(e.image_ry as i64));
    meta_map.insert(format!("{p}xyGain"), MetadataValue::Int(e.xy_gain as i64));
    meta_map.insert(
        format!("{p}masterClock"),
        MetadataValue::Int(e.master_clock as i64),
    );
    meta_map.insert(format!("{p}adcDE"), MetadataValue::Int(e.adc_de as i64));
    meta_map.insert(format!("{p}detType"), MetadataValue::Int(e.det_type as i64));
    meta_map.insert(format!("{p}xAxis"), MetadataValue::Int(e.x_axis as i64));
}

/// Emit MeasHISTInfo.* metadata with the exact Java key names
/// (SDTInfo.java:911-918).
fn insert_sdt_meas_hist_info_metadata(
    meta_map: &mut HashMap<String, MetadataValue>,
    h: &SdtMeasHistInfo,
) {
    let p = "MeasHISTInfo.";
    meta_map.insert(
        format!("{p}fidaTime"),
        MetadataValue::Float(h.fida_time as f64),
    );
    meta_map.insert(
        format!("{p}fildaTime"),
        MetadataValue::Float(h.filda_time as f64),
    );
    meta_map.insert(
        format!("{p}fidaPoints"),
        MetadataValue::Int(h.fida_points as i64),
    );
    meta_map.insert(
        format!("{p}fildaPoints"),
        MetadataValue::Int(h.filda_points as i64),
    );
    meta_map.insert(
        format!("{p}mcsTime"),
        MetadataValue::Float(h.mcs_time as f64),
    );
    meta_map.insert(
        format!("{p}mcsPoints"),
        MetadataValue::Int(h.mcs_points as i64),
    );
}

/// Read the SDT header and measurement-descriptor blocks (SDTInfo.java).
///
/// bhfileHeader layout (little-endian, SDTInfo.java:441-456):
///   revision        i16 @0
///   infoOffs        i32 @2
///   infoLength      i16 @6
///   setupOffs       i32 @8
///   setupLength     u16 @12
///   dataBlockOffs   i32 @14
///   noOfDataBlocks  i16 @18
///   dataBlockLength i32 @20
///   measDescBlockOffs i32 @24
///   noOfMeasDescBlocks i16 @28
///   measDescBlockLength i16 @30
///   headerValid     u16 @32
///   reserved1       u32 @34
fn parse_sdt_info(f: &mut File, file_len: u64) -> Result<SdtInfo> {
    let mut hdr = [0u8; 42];
    f.seek(SeekFrom::Start(0)).map_err(BioFormatsError::Io)?;
    f.read_exact(&mut hdr).map_err(BioFormatsError::Io)?;

    let setup_offs = r_u32_le(&hdr, 8) as u64;
    let setup_length = r_u16_le(&hdr, 12) as usize;
    let data_block_offs = r_u32_le(&hdr, 14) as u64;
    let no_of_data_blocks = r_i16_le(&hdr, 18);
    let meas_desc_block_offs = r_u32_le(&hdr, 24) as u64;
    let no_of_meas_desc_blocks = r_i16_le(&hdr, 28);
    let meas_desc_block_length = r_i16_le(&hdr, 30).max(0) as usize;
    let reserved1 = r_u32_le(&hdr, 34) as usize;

    let block_count = if no_of_data_blocks == 0x7fff {
        reserved1
    } else {
        no_of_data_blocks.max(0) as usize
    };

    // Setup text block: parse for SCAN_X/Y, ADC_RE, SCAN_RX, IMG_X/Y.
    let setup_info =
        read_sdt_setup_info(f, setup_offs, setup_length, file_len)?.unwrap_or(SdtSetupInfo {
            setup: SdtSetup {
                scan_x: 0,
                scan_y: 0,
                adc_re: 256,
                scan_rx: 0,
                img_x: 0,
                img_y: 0,
            },
            mcsta_points: 0,
        });
    let setup = setup_info.setup;
    let mut width: u32 = setup.scan_x.max(1);
    let mut height: u32 = setup.scan_y.max(1);
    let mut time_bins: u32 = setup.adc_re.max(1);
    let mut channels: u32 = setup.scan_rx.max(1);

    let mut timepoints: u32 = 0;
    let mcsta_points: u32 = setup_info.mcsta_points;
    let mut incr: u16 = 1;
    let mut meas_infos = Vec::new();
    let mut meas_stop_info: Option<SdtMeasStopInfo> = None;
    let mut meas_fcs_info: Option<SdtMeasFcsInfo> = None;
    let mut extended_measure_info: Option<SdtExtendedMeasureInfo> = None;
    let mut meas_hist_info: Option<SdtMeasHistInfo> = None;

    // Descriptor sub-block presence flags, keyed off measDescBlockLength
    // (SDTInfo.java:643-647). Each successive sub-block follows MeasureInfo (211
    // bytes), then MeasStopInfo (+60), MeasFCSInfo (+38), extended MeasureInfo
    // (+26) and MeasHISTInfo (+24).
    let has_meas_stop_info = meas_desc_block_length >= 211 + 60;
    let has_meas_fcs_info = meas_desc_block_length >= 211 + 60 + 38;
    let has_extended_measure_info = meas_desc_block_length >= 211 + 60 + 38 + 26;
    let has_meas_hist_info = meas_desc_block_length >= 211 + 60 + 38 + 26 + 24;

    // Measurement-descriptor block (MeasureInfo) carries authoritative dims.
    if no_of_meas_desc_blocks > 0
        && meas_desc_block_length >= 211
        && meas_desc_block_offs < file_len
    {
        for i in 0..no_of_meas_desc_blocks.max(0) as usize {
            let Some(desc_offs) =
                meas_desc_block_offs.checked_add((i * meas_desc_block_length) as u64)
            else {
                break;
            };
            if desc_offs + 211 > file_len {
                break;
            }
            // Read the full descriptor so the FCS / HIST curve sub-blocks of the
            // first descriptor can be decoded; bound the read to the file end.
            let want = meas_desc_block_length.max(211);
            let avail = (file_len - desc_offs) as usize;
            let read_len = want.min(avail);
            f.seek(SeekFrom::Start(desc_offs))
                .map_err(BioFormatsError::Io)?;
            let mut mb = vec![0u8; read_len];
            f.read_exact(&mut mb).map_err(BioFormatsError::Io)?;
            meas_infos.push(parse_sdt_measure_info(&mb));

            // SDTInfo.java reads the MeasStopInfo / MeasFCSInfo / extended
            // MeasureInfo / MeasHISTInfo sub-blocks once, immediately after the
            // first MeasureInfo. Mirror that by parsing them from the first
            // descriptor buffer when present and fully available.
            if i == 0 {
                if has_meas_stop_info && mb.len() >= 211 + 60 {
                    meas_stop_info = Some(parse_sdt_meas_stop_info(&mb, 211));
                }
                if has_meas_fcs_info && mb.len() >= 211 + 60 + 38 {
                    meas_fcs_info = Some(parse_sdt_meas_fcs_info(&mb, 211 + 60));
                }
                if has_extended_measure_info && mb.len() >= 211 + 60 + 38 + 26 {
                    extended_measure_info =
                        Some(parse_sdt_extended_measure_info(&mb, 211 + 60 + 38));
                }
                if has_meas_hist_info && mb.len() >= 211 + 60 + 38 + 26 + 24 {
                    meas_hist_info = Some(parse_sdt_meas_hist_info(&mb, 211 + 60 + 38 + 26));
                }
            }
        }
    }

    if let Some(first) = meas_infos.first() {
        timepoints = first.stopt.max(0) as u32;
        incr = first.incr;

        if first.scan_x > 0 {
            width = first.scan_x as u32;
        }
        if first.scan_y > 0 {
            height = first.scan_y as u32;
        }
        if first.adc_re > 0 {
            time_bins = first.adc_re as u32;
        }
        if first.scan_rx > 0 {
            channels = first.scan_rx as u32;
        }
        if first.meas_mode == 0 || first.meas_mode == 1 {
            width = 1;
            height = 1;
        }
        // measMode 13 (FLIM imaging): width/height come from SP_IMG_X/Y in the
        // ASCII setup, and each measurement-descriptor block is a channel
        // (SDTInfo.java:790-793).
        if first.meas_mode == 13 {
            width = setup.img_x.max(1);
            height = setup.img_y.max(1);
            channels = no_of_meas_desc_blocks.max(1) as u32;
        }
    }

    // Walk the data-block headers to collect offsets and lengths.
    // BHFileBlockHeader is 22 bytes (SDTInfo.java:930-940):
    //   blockNo(2), dataOffs(4), nextBlockOffs(4), blockType(2),
    //   measDescBlockNo(2), lblockNo(4), blockLength(4).
    // The pixel data for each block starts immediately after its 22-byte
    // header; the next header is located via nextBlockOffs.
    let mut block_offsets = Vec::new();
    let mut block_lengths = Vec::new();
    let mut block_types = Vec::new();
    let mut block_measure_descs = Vec::new();
    let mut next = data_block_offs;
    for _ in 0..block_count {
        if next == 0 || next + 22 > file_len {
            break;
        }
        f.seek(SeekFrom::Start(next)).map_err(BioFormatsError::Io)?;
        let mut bh = [0u8; 22];
        f.read_exact(&mut bh).map_err(BioFormatsError::Io)?;
        let next_block_offs = r_u32_le(&bh, 6) as u64;
        let block_type = r_u16_le(&bh, 10);
        let meas_desc_block_no = r_i16_le(&bh, 12);
        let block_length = r_u32_le(&bh, 18) as u64;
        let block_data_offset = next + 22; // file pointer after header
        if block_data_offset > file_len || (block_data_offset == file_len && block_length > 0) {
            break;
        }
        block_offsets.push(block_data_offset);
        block_lengths.push(block_length);
        block_types.push(block_type);
        block_measure_descs.push(meas_desc_block_no);

        if next_block_offs == 0 || next_block_offs <= next {
            break;
        }
        next = next_block_offs;
    }

    Ok(SdtInfo {
        width: width.max(1),
        height: height.max(1),
        time_bins: time_bins.max(1),
        channels: channels.max(1),
        timepoints,
        mcsta_points,
        incr,
        meas_infos,
        meas_stop_info,
        meas_fcs_info,
        extended_measure_info,
        meas_hist_info,
        block_offsets,
        block_lengths,
        block_types,
        block_measure_descs,
    })
}

/// One SDT series corresponds to a single Becker & Hickl data block.
#[derive(Clone)]
struct SdtSeries {
    block: SdtBlock,
    n_time: u32,
    meta: ImageMetadata,
    unsupported_layout_reason: Option<String>,
    raw_curve_payload_len: Option<usize>,
    compressed_curve_payload_len: Option<usize>,
    /// Becker & Hickl block length (`info.allBlockLengths[series]`), needed by
    /// openBytes to replicate the SDTReader.java:185-190 padding heuristic.
    block_length: u64,
    /// `info.incr` count increment; values > 1 are divided out (SDTReader.java:278-295).
    incr: u16,
}

struct SdtRegionCache {
    series: usize,
    channel: usize,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    first_time_bin: usize,
    bins: usize,
    data: Vec<u8>,
}

pub struct SdtReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    n_time: u32,
    blocks: Vec<SdtBlock>,
    series: Vec<SdtSeries>,
    current_series: usize,
    region_caches: Vec<SdtRegionCache>,
}

impl SdtReader {
    pub fn new() -> Self {
        SdtReader {
            path: None,
            meta: None,
            n_time: 256,
            blocks: Vec::new(),
            series: Vec::new(),
            current_series: 0,
            region_caches: Vec::new(),
        }
    }

    fn set_metadata(
        &mut self,
        nx: u32,
        ny: u32,
        adc_re: u32,
        channels: u32,
        mut meta_map: HashMap<String, MetadataValue>,
    ) {
        meta_map
            .entry("format".into())
            .or_insert_with(|| MetadataValue::String("Becker & Hickl SDT".into()));
        meta_map
            .entry("time_channels".into())
            .or_insert_with(|| MetadataValue::Int(adc_re as i64));

        // FLIM image: size_x = nx, size_y = ny, size_z = 1 (single time-point),
        // size_c = spectral/routing channels, size_t = lifetime bins.
        // Pixel data: uint16 histogram values.
        self.meta = Some(ImageMetadata {
            size_x: nx,
            size_y: ny,
            size_z: 1,
            size_c: channels,
            size_t: adc_re,
            pixel_type: PixelType::Uint16,
            bits_per_pixel: 16,
            image_count: adc_re.saturating_mul(channels),
            dimension_order: DimensionOrder::XYZTC,
            is_rgb: false,
            is_interleaved: true,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.n_time = adc_re;
    }

    #[allow(clippy::too_many_arguments)]
    fn open_image_region_cached(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        validate_region("SDT", meta.size_x, meta.size_y, x, y, w, h)?;

        let size_x = meta.size_x as usize;
        let size_y = meta.size_y as usize;
        let times = self.n_time as usize;
        let time_bin = plane_index as usize % times;
        let channel = plane_index as usize / times;
        let out_plane_bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|v| v.checked_mul(2))
            .ok_or_else(|| BioFormatsError::Format("SDT output plane size overflow".into()))?;

        if let Some(cache) = self.region_caches.iter().find(|cache| {
            cache.series == self.current_series
                && cache.channel == channel
                && cache.x == x
                && cache.y == y
                && cache.w == w
                && cache.h == h
                && time_bin >= cache.first_time_bin
                && time_bin < cache.first_time_bin + cache.bins
        }) {
            let bin = time_bin - cache.first_time_bin;
            let start = bin.checked_mul(out_plane_bytes).ok_or_else(|| {
                BioFormatsError::Format("SDT cache plane offset overflows".into())
            })?;
            let end = start.checked_add(out_plane_bytes).ok_or_else(|| {
                BioFormatsError::Format("SDT cache plane offset overflows".into())
            })?;
            return Ok(cache.data[start..end].to_vec());
        }

        let block = self
            .series
            .get(self.current_series)
            .map(|s| s.block.clone())
            .or_else(|| self.blocks.first().cloned())
            .ok_or_else(|| BioFormatsError::Format("SDT plane has no data block".into()))?;
        let series_block_length = self
            .series
            .get(self.current_series)
            .map(|s| s.block_length)
            .unwrap_or(0);
        let series_incr = self
            .series
            .get(self.current_series)
            .map(|s| s.incr)
            .unwrap_or(1);
        let series_size_c = meta.size_c as usize;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let padded_width =
            effective_padded_width(size_x, size_y, times, series_size_c, series_block_length);
        let bins_by_bytes = (SDT_REGION_CACHE_MAX_BYTES / out_plane_bytes).max(1);
        let bins = SDT_REGION_CACHE_MAX_BINS
            .min(bins_by_bytes)
            .min(times - time_bin);

        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        f.seek(SeekFrom::Start(block.data_offset))
            .map_err(BioFormatsError::Io)?;
        let mut signature = [0u8; 2];
        f.read_exact(&mut signature).map_err(BioFormatsError::Io)?;
        f.seek(SeekFrom::Start(block.data_offset))
            .map_err(BioFormatsError::Io)?;

        let channel_plane_size = (padded_width * size_y * times * 2) as u64;
        let mut data = if &signature == b"PK" {
            read_sdt_zip_region_window(
                &mut f,
                &block,
                size_y,
                x as usize,
                y as usize,
                w as usize,
                h as usize,
                times,
                time_bin,
                bins,
                channel,
                padded_width,
            )?
        } else {
            f.seek(SeekFrom::Current(
                channel as i64 * channel_plane_size as i64,
            ))
            .map_err(BioFormatsError::Io)?;
            read_sdt_raw_region_window(
                &mut f,
                x as usize,
                y as usize,
                w as usize,
                h as usize,
                times,
                time_bin,
                bins,
                padded_width,
            )?
        };
        apply_sdt_incr(&mut data, series_incr);
        let result = data[..out_plane_bytes].to_vec();
        if self.region_caches.len() >= SDT_REGION_CACHE_SLOTS {
            self.region_caches.remove(0);
        }
        self.region_caches.push(SdtRegionCache {
            series: self.current_series,
            channel,
            x,
            y,
            w,
            h,
            first_time_bin: time_bin,
            bins,
            data,
        });
        Ok(result)
    }
}

impl Default for SdtReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for SdtReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("sdt"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.len() >= 18
            && &header[..4] == b"SPC-"
            && header.get(7..18) == Some(b" Data File ")
        {
            return true;
        }
        if header.len() < 42 {
            return false;
        }

        let info_offs = r_u32_le(header, 2);
        let setup_offs = r_u32_le(header, 8);
        let data_block_offs = r_u32_le(header, 14);
        let header_valid = r_u16_le(header, 32);
        matches!(header_valid, 0x1111 | 0x5555)
            && info_offs >= 42
            && setup_offs >= info_offs
            && data_block_offs > setup_offs
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;

        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        let file_len = f.len()?;

        let mut hdr = [0u8; 42];
        f.read_exact(&mut hdr).map_err(BioFormatsError::Io)?;

        if &hdr[..4] == b"SPC-" {
            let setup_offs = r_i16_le(&hdr, 22).max(0) as u64;
            let setup_length = r_i32_le(&hdr, 24).max(0) as usize;
            let data_offs = r_i16_le(&hdr, 28) as i32;
            let setup = read_sdt_setup_block(&mut f, setup_offs, setup_length, file_len)?
                .unwrap_or(SdtSetup {
                    scan_x: 1,
                    scan_y: 1,
                    adc_re: 256,
                    scan_rx: 1,
                    img_x: 0,
                    img_y: 0,
                });
            let nx = setup.scan_x.max(1);
            let ny = setup.scan_y.max(1);
            let adc_re = setup.adc_re.max(1);
            let channels = setup.scan_rx.max(1);
            let data_offset = if data_offs > 0 {
                data_offs as u64
            } else {
                setup_offs + setup_length as u64
            };
            if data_offset >= file_len {
                return Err(BioFormatsError::Format(
                    "SDT data offset is beyond end of file".into(),
                ));
            }

            self.set_metadata(nx, ny, adc_re, channels, HashMap::new());
            let block = SdtBlock {
                data_offset,
                next_block_offset: 0,
            };
            let block_length = file_len.saturating_sub(data_offset);
            self.blocks = vec![block.clone()];
            self.series = vec![SdtSeries {
                block,
                n_time: adc_re,
                meta: self.meta.clone().unwrap(),
                unsupported_layout_reason: None,
                raw_curve_payload_len: None,
                compressed_curve_payload_len: None,
                block_length,
                incr: 1,
            }];
            self.current_series = 0;
            self.path = Some(path.to_path_buf());
            return Ok(());
        }

        // Modern Becker & Hickl SDT: parse the full SDTInfo header.
        let info = parse_sdt_info(&mut f, file_len)?;
        if info.block_offsets.is_empty() {
            return Err(BioFormatsError::Format(
                "SDT file does not contain readable data blocks".into(),
            ));
        }

        // Per SDTReader.java: sizeT = timeBins * timepoints, sizeC = channels.
        let timepoints = info.timepoints.max(1);
        let size_t = info.time_bins.saturating_mul(timepoints).max(1);
        let disk_plane_bytes = padded_width(info.width as usize) as u64 * info.height as u64 * 2;
        let base_image_count = size_t.saturating_mul(info.channels);
        // SDTReader.initFile: timeBase = 1e9 * info.tacR / info.tacG (from the
        // first MeasureInfo; 0/0 when absent), moduloT.step = timeBase * 1000 /
        // timeBins in ps.
        let (tac_r, tac_g) = info
            .meas_infos
            .first()
            .map(|m| (m.tac_r, m.tac_g))
            .unwrap_or((0.0, 0));
        let time_base = 1e9 * f64::from(tac_r) / f64::from(tac_g);
        let modulo_step = time_base * 1000.0 / f64::from(info.time_bins);

        // Each data block becomes its own series.
        let mut series = Vec::with_capacity(info.block_offsets.len());
        for (i, &offset) in info.block_offsets.iter().enumerate() {
            let block_len = info.block_lengths.get(i).copied().unwrap_or(0);
            let block_type = info.block_types.get(i).copied().unwrap_or(0);
            let meas_desc_no = info.block_measure_descs.get(i).copied().unwrap_or(-1);
            let meas_info = usize::try_from(meas_desc_no)
                .ok()
                .and_then(|idx| info.meas_infos.get(idx))
                .or_else(|| info.meas_infos.first());

            let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
            meta_map.insert(
                "format".into(),
                MetadataValue::String("Becker & Hickl SDT".into()),
            );
            meta_map.insert(
                "time_channels".into(),
                MetadataValue::Int(info.time_bins as i64),
            );
            meta_map.insert("channels".into(), MetadataValue::Int(info.channels as i64));
            meta_map.insert(
                "time bins".into(),
                MetadataValue::Int(info.time_bins as i64),
            );
            meta_map.insert("time base".into(), MetadataValue::Float(time_base));
            meta_map.insert("incr".into(), MetadataValue::Int(info.incr as i64));
            meta_map.insert(
                "sdt_block_type".into(),
                MetadataValue::Int(block_type as i64),
            );
            if meas_desc_no >= 0 {
                meta_map.insert(
                    "sdt_measurement_descriptor_index".into(),
                    MetadataValue::Int(meas_desc_no as i64),
                );
            }
            if let Some(meas) = meas_info {
                insert_sdt_measurement_metadata(&mut meta_map, meas);
                if let Some(variant) = sdt_curve_variant(meas.meas_mode) {
                    meta_map.insert(
                        "sdt_curve_variant".into(),
                        MetadataValue::String(variant.into()),
                    );
                }
            }
            // File-level descriptor sub-blocks (MeasStopInfo / MeasFCSInfo /
            // extended MeasureInfo / MeasHISTInfo) describe the non-image
            // FCS/FIDA/FILDA/MCS curve payloads; expose them on every series
            // with the exact Java key names.
            if let Some(stop) = info.meas_stop_info.as_ref() {
                insert_sdt_meas_stop_info_metadata(&mut meta_map, stop);
            }
            if let Some(fcs) = info.meas_fcs_info.as_ref() {
                insert_sdt_meas_fcs_info_metadata(&mut meta_map, fcs);
            }
            if let Some(ext) = info.extended_measure_info.as_ref() {
                insert_sdt_extended_measure_info_metadata(&mut meta_map, ext);
            }
            if let Some(hist) = info.meas_hist_info.as_ref() {
                insert_sdt_meas_hist_info_metadata(&mut meta_map, hist);
            }

            let mut sig = [0u8; 2];
            let is_zip_block = f
                .seek(SeekFrom::Start(offset))
                .and_then(|_| f.read_exact(&mut sig))
                .map(|_| &sig == b"PK")
                .unwrap_or(false);

            // SDTReader.java: if the block length matches mcstaPoints * planeSize,
            // sizeT becomes mcstaPoints for that series. planeSize is the
            // padded on-disk stride, while exposed planes are cropped back to
            // sizeX columns when reading.
            let mut series_t = size_t;
            let mut image_count = base_image_count;
            let mut layout = "image";
            let mut unsupported_layout_reason = None;
            let mut raw_curve_payload_len = None;
            let mut compressed_curve_payload_len = None;
            let mut series_size_x = info.width;
            let mut series_size_y = info.height;
            let mut series_size_c = info.channels;
            let mut series_pixel_type = PixelType::Uint16;
            let mut series_bits_per_pixel = 16;
            let mode13_single_channel_block =
                matches!(meas_info, Some(meas) if meas.meas_mode == 13);
            let expected_channels_in_block = if mode13_single_channel_block {
                1
            } else {
                info.channels
            };
            let expected = disk_plane_bytes
                .saturating_mul(size_t.saturating_mul(expected_channels_in_block).max(1) as u64);
            let next_block_offset = info
                .block_offsets
                .get(i + 1)
                .map(|o| o.saturating_sub(22))
                .unwrap_or(0);
            let probe_block = SdtBlock {
                data_offset: offset,
                next_block_offset,
            };
            if info.mcsta_points > 0 && block_len != expected {
                if (info.mcsta_points as u64).saturating_mul(disk_plane_bytes) == block_len {
                    series_t = info.mcsta_points;
                    image_count = series_t.saturating_mul(info.channels);
                    layout = "mcs_ta";
                }
            }
            if layout == "image" {
                if let Some(meas) = meas_info {
                    if let Some(variant) = sdt_curve_variant(meas.meas_mode) {
                        if is_zip_block {
                            if let Ok(prefix) = read_sdt_block_prefix(
                                &mut f,
                                &probe_block,
                                SDT_MAX_ZIP_HEADER_PREVIEW_BYTES,
                            ) {
                                insert_sdt_curve_zip_header_metadata(
                                    &mut meta_map,
                                    &prefix,
                                    block_len,
                                );
                            }
                            match read_sdt_zip_payload_bounded(
                                &mut f,
                                &probe_block,
                                SDT_MAX_CURVE_PAYLOAD_BYTES,
                                "curve payload",
                            ) {
                                Ok(decoded) if decoded.is_empty() => {
                                    series_size_x = 0;
                                    series_size_y = 1;
                                    series_size_c = 1;
                                    series_t = 0;
                                    image_count = 0;
                                    compressed_curve_payload_len = Some(0);
                                    layout = "empty_curve";
                                    meta_map.insert(
                                        "sdt_curve_payload_encoding".into(),
                                        MetadataValue::String("zip_deflate_raw_u16_le".into()),
                                    );
                                    meta_map.insert(
                                        "sdt_curve_sample_count".into(),
                                        MetadataValue::Int(0),
                                    );
                                    meta_map.insert(
                                        "sdt_curve_compressed_block_length".into(),
                                        MetadataValue::Int(block_len as i64),
                                    );
                                }
                                Ok(decoded)
                                    if decoded.len() % 2 == 0
                                        && decoded.len() / 2 <= u32::MAX as usize =>
                                {
                                    let sample_count = (decoded.len() / 2) as u32;
                                    series_size_x = sample_count;
                                    series_size_y = 1;
                                    series_size_c = 1;
                                    series_t = 1;
                                    image_count = 1;
                                    compressed_curve_payload_len = Some(decoded.len());
                                    layout = "zip_u16_curve";
                                    meta_map.insert(
                                        "sdt_curve_payload_encoding".into(),
                                        MetadataValue::String("zip_deflate_raw_u16_le".into()),
                                    );
                                    meta_map.insert(
                                        "sdt_curve_sample_count".into(),
                                        MetadataValue::Int(sample_count as i64),
                                    );
                                    meta_map.insert(
                                        "sdt_curve_compressed_block_length".into(),
                                        MetadataValue::Int(block_len as i64),
                                    );
                                }
                                Ok(decoded) => {
                                    let byte_count = decoded.len();
                                    if byte_count <= u32::MAX as usize {
                                        series_size_x = byte_count as u32;
                                        series_size_y = 1;
                                        series_size_c = 1;
                                        series_t = 1;
                                        image_count = 1;
                                        series_pixel_type = PixelType::Uint8;
                                        series_bits_per_pixel = 8;
                                        compressed_curve_payload_len = Some(byte_count);
                                        layout = "zip_odd_byte_curve";
                                        meta_map.insert(
                                            "sdt_curve_payload_encoding".into(),
                                            MetadataValue::String(
                                                "zip_deflate_raw_bytes_odd_length".into(),
                                            ),
                                        );
                                        meta_map.insert(
                                            "sdt_curve_byte_count".into(),
                                            MetadataValue::Int(byte_count as i64),
                                        );
                                        meta_map.insert(
                                            "sdt_curve_payload_diagnostic".into(),
                                            MetadataValue::String(format!(
                                                "non-image Becker & Hickl SDT/SPC {variant} curve measurement mode {} decoded to odd byte count {}; preserving raw bytes as uint8 curve payload",
                                                meas.meas_mode, byte_count
                                            )),
                                        );
                                        meta_map.insert(
                                            "sdt_curve_compressed_block_length".into(),
                                            MetadataValue::Int(block_len as i64),
                                        );
                                    } else {
                                        let reason = format!(
                                            "non-image Becker & Hickl SDT/SPC {variant} curve measurement mode {} has unsupported ZIP-deflated curve payload length {} after decompression",
                                            meas.meas_mode, byte_count
                                        );
                                        meta_map.insert(
                                            "sdt_unsupported_layout_reason".into(),
                                            MetadataValue::String(reason.clone()),
                                        );
                                        unsupported_layout_reason = Some(reason);
                                        layout = "non_image_curve";
                                    }
                                }
                                Err(err) => {
                                    let reason = format!(
                                        "non-image Becker & Hickl SDT/SPC {variant} curve measurement mode {} has unsupported ZIP-deflated curve payload: {err}",
                                        meas.meas_mode
                                    );
                                    meta_map.insert(
                                        "sdt_unsupported_layout_reason".into(),
                                        MetadataValue::String(reason.clone()),
                                    );
                                    unsupported_layout_reason = Some(reason);
                                    layout = "non_image_curve";
                                }
                            }
                        } else if block_len == 0 {
                            series_size_x = 0;
                            series_size_y = 1;
                            series_size_c = 1;
                            series_t = 0;
                            image_count = 0;
                            raw_curve_payload_len = Some(0);
                            layout = "empty_curve";
                            meta_map.insert(
                                "sdt_curve_payload_encoding".into(),
                                MetadataValue::String("raw_u16_le".into()),
                            );
                            meta_map.insert("sdt_curve_sample_count".into(), MetadataValue::Int(0));
                        } else if block_len % 2 == 0 && block_len / 2 <= u32::MAX as u64 {
                            let sample_count = (block_len / 2) as u32;
                            series_size_x = sample_count;
                            series_size_y = 1;
                            series_size_c = 1;
                            series_t = 1;
                            image_count = 1;
                            raw_curve_payload_len = Some(block_len as usize);
                            layout = "raw_u16_curve";
                            meta_map.insert(
                                "sdt_curve_payload_encoding".into(),
                                MetadataValue::String("raw_u16_le".into()),
                            );
                            meta_map.insert(
                                "sdt_curve_sample_count".into(),
                                MetadataValue::Int(sample_count as i64),
                            );
                        } else if block_len <= u32::MAX as u64 {
                            series_size_x = block_len as u32;
                            series_size_y = 1;
                            series_size_c = 1;
                            series_t = 1;
                            image_count = 1;
                            series_pixel_type = PixelType::Uint8;
                            series_bits_per_pixel = 8;
                            raw_curve_payload_len = Some(block_len as usize);
                            layout = "raw_odd_byte_curve";
                            meta_map.insert(
                                "sdt_curve_payload_encoding".into(),
                                MetadataValue::String("raw_bytes_odd_length".into()),
                            );
                            meta_map.insert(
                                "sdt_curve_byte_count".into(),
                                MetadataValue::Int(block_len as i64),
                            );
                            meta_map.insert(
                                "sdt_curve_payload_diagnostic".into(),
                                MetadataValue::String(format!(
                                    "non-image Becker & Hickl SDT/SPC {variant} curve measurement mode {} has odd byte count {}; preserving raw bytes as uint8 curve payload",
                                    meas.meas_mode, block_len
                                )),
                            );
                        } else {
                            let reason = format!(
                                "non-image Becker & Hickl SDT/SPC {variant} curve measurement mode {} has no supported raw u16 curve payload",
                                meas.meas_mode
                            );
                            meta_map.insert(
                                "sdt_unsupported_layout_reason".into(),
                                MetadataValue::String(reason.clone()),
                            );
                            unsupported_layout_reason = Some(reason);
                            layout = "non_image_curve";
                        }
                    }
                }
            }
            if block_len > 0 && block_len != expected && layout == "image" && !is_zip_block {
                let reason = format!(
                    "raw SDT data block length {block_len} does not match image layout {expected} bytes or supported MCS-TA layout"
                );
                meta_map.insert(
                    "sdt_unsupported_layout_reason".into(),
                    MetadataValue::String(reason.clone()),
                );
                unsupported_layout_reason = Some(reason);
                layout = "unsupported";
            }
            meta_map.insert(
                "sdt_data_block_layout".into(),
                MetadataValue::String(layout.into()),
            );
            if block_len > 0 {
                meta_map.insert(
                    "sdt_data_block_length".into(),
                    MetadataValue::Int(block_len as i64),
                );
            }

            // moduloT: LIFETIME along T (parent SPECTRA, "TCSPC"), start 0,
            // end = step * (sizeT - 1) -- recomputed per series for MCS-TA.
            let modulo_t = (matches!(layout, "image" | "mcs_ta" | "unsupported")
                && modulo_step.is_finite()
                && series_t > 0)
                .then(|| ModuloAnnotation {
                    parent_dimension: "T".into(),
                    modulo_type: "lifetime".into(),
                    // SDTReader: m.moduloT.typeDescription = "TCSPC".
                    type_description: Some("TCSPC".into()),
                    start: 0.0,
                    step: modulo_step,
                    end: modulo_step * f64::from(series_t - 1),
                    unit: "ps".into(),
                    labels: Vec::new(),
                });
            let meta = ImageMetadata {
                size_x: series_size_x,
                size_y: series_size_y,
                size_z: 1,
                size_c: series_size_c,
                size_t: series_t,
                pixel_type: series_pixel_type,
                bits_per_pixel: series_bits_per_pixel.max(0) as u16,
                image_count,
                dimension_order: DimensionOrder::XYZTC,
                is_rgb: false,
                is_interleaved: true,
                is_indexed: false,
                is_little_endian: true,
                resolution_count: 1,
                thumbnail: false,
                false_color: false,
                series_metadata: meta_map,
                lookup_table: None,
                modulo_z: None,
                modulo_c: None,
                modulo_t,
            };

            series.push(SdtSeries {
                block: probe_block,
                n_time: if info.mcsta_points > 0 && series_t == info.mcsta_points {
                    series_t
                } else {
                    info.time_bins
                },
                meta,
                unsupported_layout_reason,
                raw_curve_payload_len,
                compressed_curve_payload_len,
                block_length: block_len,
                incr: info.incr,
            });
        }

        self.blocks = series.iter().map(|s| s.block.clone()).collect();
        self.n_time = series[0].n_time;
        self.meta = Some(series[0].meta.clone());
        self.series = series;
        self.current_series = 0;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.blocks.clear();
        self.series.clear();
        self.current_series = 0;
        self.region_caches.clear();
        Ok(())
    }
    fn series_count(&self) -> usize {
        self.series.len().max(1)
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.series.len().max(1) {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        if self.current_series != s {
            self.region_caches.clear();
        }
        self.current_series = s;
        if let Some(series) = self.series.get(s) {
            self.meta = Some(series.meta.clone());
            self.n_time = series.n_time;
        }
        Ok(())
    }
    fn series(&self) -> usize {
        self.current_series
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
        let block = self
            .series
            .get(self.current_series)
            .map(|s| s.block.clone())
            .or_else(|| self.blocks.first().cloned())
            .ok_or_else(|| BioFormatsError::Format("SDT plane has no data block".into()))?;
        if let Some(curve_len) = self
            .series
            .get(self.current_series)
            .and_then(|s| s.raw_curve_payload_len)
        {
            let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
            let mut f = File::open(path).map_err(BioFormatsError::Io)?;
            f.seek(SeekFrom::Start(block.data_offset))
                .map_err(BioFormatsError::Io)?;
            let mut out = vec![0u8; curve_len];
            f.read_exact(&mut out).map_err(BioFormatsError::Io)?;
            return Ok(out);
        }
        if let Some(curve_len) = self
            .series
            .get(self.current_series)
            .and_then(|s| s.compressed_curve_payload_len)
        {
            let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
            let mut f = File::open(path).map_err(BioFormatsError::Io)?;
            let out =
                read_sdt_zip_payload_bounded(&mut f, &block, curve_len as u64, "curve payload")?;
            if out.len() != curve_len {
                return Err(BioFormatsError::Codec(format!(
                    "SDT ZIP curve payload decoded to {} bytes, expected {curve_len}",
                    out.len()
                )));
            }
            return Ok(out);
        }
        if let Some(reason) = self
            .series
            .get(self.current_series)
            .and_then(|s| s.unsupported_layout_reason.as_ref())
        {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "unsupported Becker & Hickl SDT/SPC data block layout: {reason}"
            )));
        }
        self.open_image_region_cached(plane_index, 0, 0, meta.size_x, meta.size_y)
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
        validate_region("SDT", meta.size_x, meta.size_y, x, y, w, h)?;

        if self
            .series
            .get(self.current_series)
            .and_then(|s| s.raw_curve_payload_len.or(s.compressed_curve_payload_len))
            .is_some()
            || self
                .series
                .get(self.current_series)
                .and_then(|s| s.unsupported_layout_reason.as_ref())
                .is_some()
        {
            let full = self.open_bytes(plane_index)?;
            let meta = self.meta.as_ref().unwrap();
            return crop_full_plane("SDT", &full, meta, 1, x, y, w, h);
        }
        self.open_image_region_cached(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeChannel, OmeImage, OmeMetadata};
        if self.series.is_empty() {
            return None;
        }
        // Java names each SDT series "<filename> #<n>" (1-based) and exposes one
        // OME channel per spectral/routing channel (SDTReader populates pixels
        // with sizeC channels per image).
        let file_name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string);
        let mut ome = OmeMetadata::default();
        for (i, series) in self.series.iter().enumerate() {
            let channels = (0..series.meta.size_c.max(1))
                .map(|_| OmeChannel {
                    samples_per_pixel: 1,
                    ..Default::default()
                })
                .collect();
            let name = file_name.as_ref().map(|f| format!("{f} #{}", i + 1));
            ome.images.push(OmeImage {
                name,
                channels,
                modulo_t: series.meta.modulo_t.clone(),
                ..Default::default()
            });
        }
        Some(ome)
    }
}

#[cfg(test)]
mod sdt_tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_sdt_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_sdt_{nanos}_{name}"))
    }

    fn put_u16(buf: &mut [u8], off: usize, value: u16) {
        buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_i16(buf: &mut [u8], off: usize, value: i16) {
        buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(buf: &mut [u8], off: usize, value: u32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_i32(buf: &mut [u8], off: usize, value: i32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn synthetic_setup_with_mcsta_points(points: u16) -> Vec<u8> {
        let mut setup = b"#SP [SP_SCAN_X,I,4]\n#SP [SP_SCAN_Y,I,1]\n#SP [SP_ADC_RE,I,4]\n#SP [SP_SCAN_RX,I,1]\n".to_vec();
        setup.extend_from_slice(b"BIN_PARA_BEGIN:\0");
        setup.extend_from_slice(&[0; 4]);
        let base = setup.len();
        setup.resize(base + 160, 0);
        put_u32(&mut setup, base + 84, 96);
        put_u32(&mut setup, base + 96, 128);
        put_u16(&mut setup, base + 128 + 8, points);
        setup
    }

    fn synthetic_setup(width: u16, height: u16, times: u16) -> Vec<u8> {
        format!(
            "#SP [SP_SCAN_X,I,{width}]\n#SP [SP_SCAN_Y,I,{height}]\n#SP [SP_ADC_RE,I,{times}]\n#SP [SP_SCAN_RX,I,1]\n"
        )
        .into_bytes()
    }

    fn synthetic_mode13_setup(width: u16, height: u16, times: u16) -> Vec<u8> {
        format!(
            "#SP [SP_SCAN_X,I,0]\n#SP [SP_SCAN_Y,I,0]\n#SP [SP_IMG_X,I,{width}]\n#SP [SP_IMG_Y,I,{height}]\n#SP [SP_ADC_RE,I,{times}]\n#SP [SP_SCAN_RX,I,1]\n"
        )
        .into_bytes()
    }

    fn decay_payload(width: u16, height: u16, times: u16, base_value: u16) -> Vec<u8> {
        let mut payload = Vec::new();
        for _y in 0..height {
            for x in 0..width {
                for t in 0..times {
                    payload.extend_from_slice(&(base_value + x * 10 + t).to_le_bytes());
                }
            }
        }
        payload
    }

    fn padded_decay_payload(width: u16, height: u16, times: u16, base_value: u16) -> Vec<u8> {
        let padded = padded_width(width as usize) as u16;
        let mut payload = Vec::new();
        for y in 0..height {
            for x in 0..padded {
                for t in 0..times {
                    let value = if x < width {
                        base_value + y * 100 + x * 10 + t
                    } else {
                        9000 + y * 100 + x * 10 + t
                    };
                    payload.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        payload
    }

    fn zip_deflate_local_file(payload: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).unwrap();
        let compressed = encoder.finish().unwrap();

        let name = b"curve.bin";
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(&compressed);
        zip
    }

    #[test]
    fn sdt_zip_region_past_end_of_entry_reads_zeros_like_java() {
        // SDTReader.openBytes skips `channel * planeSize` in the ZipInputStream
        // and readPixels stops at the end of the entry, so a channel the
        // compressed block does not hold reads as zeros (FocalCheck.sdt: the
        // ZIP entry carries channel 0 only). It must not fail.
        let (w, h, times) = (4usize, 2usize, 3usize);
        let channel0: Vec<u8> = (0..w * h * times * 2)
            .map(|i| (i % 251) as u8 + 1)
            .collect();
        let path = temp_sdt_path("zip_short_entry.sdt");
        fs::write(&path, zip_deflate_local_file(&channel0)).unwrap();
        let block = SdtBlock {
            data_offset: 0,
            next_block_offset: 0,
        };
        let mut f = File::open(&path).unwrap();
        let c0 =
            read_sdt_zip_region_window(&mut f, &block, h, 0, 0, w, h, times, 1, 1, 0, w).unwrap();
        assert_eq!(&c0[..2], &channel0[2..4]);
        let mut f = File::open(&path).unwrap();
        let c1 =
            read_sdt_zip_region_window(&mut f, &block, h, 0, 0, w, h, times, 1, 1, 1, w).unwrap();
        assert_eq!(c1, vec![0u8; w * h * 2]);
        fs::remove_file(&path).ok();
    }

    fn zip_local_file_with_method(method: u16, name: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&method.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(payload);
        zip
    }

    fn write_single_block_sdt(path: &Path, setup: &[u8], payload: &[u8]) {
        let setup_offs = 42u32;
        let data_block_offs = setup_offs as usize + setup.len();

        let mut file = vec![0; 42];
        put_i16(&mut file, 0, 1);
        put_i32(&mut file, 8, setup_offs as i32);
        put_u16(&mut file, 12, setup.len() as u16);
        put_i32(&mut file, 14, data_block_offs as i32);
        put_i16(&mut file, 18, 1);
        put_i32(&mut file, 20, 0);
        put_i32(&mut file, 24, 0);
        put_i16(&mut file, 28, 0);
        put_i16(&mut file, 30, 0);
        put_u16(&mut file, 32, 0x5555);
        file.extend_from_slice(setup);

        file.resize(data_block_offs + 22, 0);
        put_i32(
            &mut file,
            data_block_offs + 2,
            (data_block_offs + 22) as i32,
        );
        put_i32(&mut file, data_block_offs + 6, 0);
        put_u32(&mut file, data_block_offs + 18, payload.len() as u32);
        file.extend_from_slice(payload);
        fs::write(path, file).unwrap();
    }

    fn synthetic_measure_info(
        meas_mode: i16,
        width: i32,
        height: i32,
        times: i16,
        channels: i32,
    ) -> Vec<u8> {
        let mut mb = vec![0u8; 211];
        put_i16(&mut mb, 36, meas_mode);
        put_i16(&mut mb, 82, times);
        put_i16(&mut mb, 100, 0);
        put_u16(&mut mb, 113, 1);
        put_i32(&mut mb, 173, width);
        put_i32(&mut mb, 177, height);
        put_i32(&mut mb, 181, channels);
        mb
    }

    fn write_single_block_sdt_with_measure_info(
        path: &Path,
        setup: &[u8],
        measure_info: &[u8],
        payload: &[u8],
    ) {
        let setup_offs = 42u32;
        let meas_desc_offs = setup_offs as usize + setup.len();
        let data_block_offs = meas_desc_offs + measure_info.len();

        let mut file = vec![0; 42];
        put_i16(&mut file, 0, 1);
        put_i32(&mut file, 8, setup_offs as i32);
        put_u16(&mut file, 12, setup.len() as u16);
        put_i32(&mut file, 14, data_block_offs as i32);
        put_i16(&mut file, 18, 1);
        put_i32(&mut file, 20, 0);
        put_i32(&mut file, 24, meas_desc_offs as i32);
        put_i16(&mut file, 28, 1);
        put_i16(&mut file, 30, measure_info.len() as i16);
        put_u16(&mut file, 32, 0x5555);
        file.extend_from_slice(setup);
        file.extend_from_slice(measure_info);

        file.resize(data_block_offs + 22, 0);
        put_i32(
            &mut file,
            data_block_offs + 2,
            (data_block_offs + 22) as i32,
        );
        put_i32(&mut file, data_block_offs + 6, 0);
        put_i16(&mut file, data_block_offs + 12, 0);
        put_u32(&mut file, data_block_offs + 18, payload.len() as u32);
        file.extend_from_slice(payload);
        fs::write(path, file).unwrap();
    }

    fn write_single_block_sdt_with_measure_infos(
        path: &Path,
        setup: &[u8],
        measure_infos: &[Vec<u8>],
        payload: &[u8],
    ) {
        let setup_offs = 42u32;
        let meas_desc_offs = setup_offs as usize + setup.len();
        let meas_desc_len = measure_infos.first().map(|m| m.len()).unwrap_or(0);
        let data_block_offs = meas_desc_offs + measure_infos.len() * meas_desc_len;

        let mut file = vec![0; 42];
        put_i16(&mut file, 0, 1);
        put_i32(&mut file, 8, setup_offs as i32);
        put_u16(&mut file, 12, setup.len() as u16);
        put_i32(&mut file, 14, data_block_offs as i32);
        put_i16(&mut file, 18, 1);
        put_i32(&mut file, 20, 0);
        put_i32(&mut file, 24, meas_desc_offs as i32);
        put_i16(&mut file, 28, measure_infos.len() as i16);
        put_i16(&mut file, 30, meas_desc_len as i16);
        put_u16(&mut file, 32, 0x5555);
        file.extend_from_slice(setup);
        for measure_info in measure_infos {
            assert_eq!(measure_info.len(), meas_desc_len);
            file.extend_from_slice(measure_info);
        }

        file.resize(data_block_offs + 22, 0);
        put_i32(
            &mut file,
            data_block_offs + 2,
            (data_block_offs + 22) as i32,
        );
        put_i32(&mut file, data_block_offs + 6, 0);
        put_i16(&mut file, data_block_offs + 12, 0);
        put_u32(&mut file, data_block_offs + 18, payload.len() as u32);
        file.extend_from_slice(payload);
        fs::write(path, file).unwrap();
    }

    #[test]
    fn sdt_byte_detection_requires_specific_legacy_or_modern_header() {
        let reader = SdtReader::new();
        let mut legacy = vec![0u8; 42];
        legacy[..18].copy_from_slice(b"SPC-130 Data File ");
        assert!(reader.is_this_type_by_bytes(&legacy));
        assert!(!reader.is_this_type_by_bytes(b"SPC-not an SDT stream"));

        let mut modern = vec![0u8; 42];
        put_u32(&mut modern, 2, 42);
        put_u32(&mut modern, 8, 50);
        put_u32(&mut modern, 14, 60);
        put_u16(&mut modern, 32, 0x5555);
        assert!(reader.is_this_type_by_bytes(&modern));

        modern[32..34].copy_from_slice(&0x2222u16.to_le_bytes());
        assert!(!reader.is_this_type_by_bytes(&modern));
    }

    #[test]
    fn sdt_spc_header_path_reports_interleaved_lifetime_metadata() {
        let path = temp_sdt_path("spc_header_interleaved.sdt");
        let setup = synthetic_setup(4, 1, 3);
        let setup_offs = 42usize;
        let data_offs = setup_offs + setup.len();
        let mut file = vec![0u8; setup_offs];
        file[..18].copy_from_slice(b"SPC-130 Data File ");
        put_i16(&mut file, 22, setup_offs as i16);
        put_i32(&mut file, 24, setup.len() as i32);
        put_i16(&mut file, 28, data_offs as i16);
        file.extend_from_slice(&setup);
        file.extend_from_slice(&decay_payload(4, 1, 3, 10));
        fs::write(&path, file).unwrap();

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 4);
        assert_eq!(reader.metadata().size_t, 3);
        assert!(reader.metadata().is_interleaved);
        let plane = reader.open_bytes(2).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![12, 22, 32, 42]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_legacy_spc_padded_rows_support_nonzero_region_reads() {
        let path = temp_sdt_path("legacy_spc_padded_rows.sdt");
        let setup = synthetic_setup(3, 2, 2);
        let setup_offs = 42usize;
        let data_offs = setup_offs + setup.len();
        let mut file = vec![0u8; setup_offs];
        file[..18].copy_from_slice(b"SPC-130 Data File ");
        put_i16(&mut file, 22, setup_offs as i16);
        put_i32(&mut file, 24, setup.len() as i32);
        put_i16(&mut file, 28, data_offs as i16);
        file.extend_from_slice(&setup);
        file.extend_from_slice(&padded_decay_payload(3, 2, 2, 10));
        fs::write(&path, file).unwrap();

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().is_interleaved);

        let plane = reader.open_bytes(1).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![11, 21, 31, 111, 121, 131]);

        let region = reader.open_bytes_region(1, 1, 1, 2, 1).unwrap();
        let region_values: Vec<u16> = region
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(region_values, vec![121, 131]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_raw_odd_width_uses_padded_rows_but_returns_cropped_plane() {
        let path = temp_sdt_path("padded_rows.sdt");
        let setup = synthetic_setup(3, 2, 2);
        let payload = padded_decay_payload(3, 2, 2, 10);
        write_single_block_sdt(&path, &setup, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 3);
        assert_eq!(reader.metadata().size_y, 2);
        assert_eq!(reader.metadata().size_t, 2);
        assert!(reader.metadata().is_interleaved);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "image"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }

        let plane = reader.open_bytes(1).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![11, 21, 31, 111, 121, 131]);

        let region = reader.open_bytes_region(1, 1, 1, 2, 1).unwrap();
        let region_values: Vec<u16> = region
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(region_values, vec![121, 131]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_region_bounds_are_checked_like_java() {
        let path = temp_sdt_path("bad_region.sdt");
        let setup = synthetic_setup(3, 2, 2);
        let payload = padded_decay_payload(3, 2, 2, 10);
        write_single_block_sdt(&path, &setup, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        let err = reader.open_bytes_region(0, 2, 0, 2, 1).unwrap_err();
        assert!(
            matches!(err, BioFormatsError::Format(ref message) if message.contains("outside image bounds")),
            "unexpected SDT region error: {err:?}"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_failed_second_set_id_clears_previous_state() {
        let good = temp_sdt_path("good_then_bad.sdt");
        let bad = temp_sdt_path("bad_after_good.sdt");
        let setup = synthetic_setup(3, 2, 2);
        let payload = padded_decay_payload(3, 2, 2, 10);
        write_single_block_sdt(&good, &setup, &payload);
        fs::write(&bad, b"not an sdt").unwrap();

        let mut reader = SdtReader::new();
        reader.set_id(&good).unwrap();
        assert_eq!(reader.metadata().size_x, 3);

        assert!(reader.set_id(&bad).is_err());
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::NotInitialized) | Err(BioFormatsError::PlaneOutOfRange(_))
        ));

        let _ = fs::remove_file(good);
        let _ = fs::remove_file(bad);
    }

    #[test]
    fn sdt_raw_unmatched_block_length_reports_unsupported_layout() {
        let path = temp_sdt_path("unsupported_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let payload = vec![1, 2, 3, 4, 5, 6];
        write_single_block_sdt(&path, &setup, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "unsupported"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_unsupported_layout_reason")
        {
            Some(MetadataValue::String(v)) => {
                assert!(v.contains("raw SDT data block length 6"));
                assert!(v.contains("image layout 32 bytes"));
            }
            other => panic!("unexpected SDT unsupported metadata: {other:?}"),
        }

        let err = reader.open_bytes(0).unwrap_err();
        match err {
            BioFormatsError::UnsupportedFormat(msg) => {
                assert!(msg.contains("unsupported Becker & Hickl SDT/SPC data block layout"));
                assert!(msg.contains("raw SDT data block length 6"));
            }
            other => panic!("unexpected SDT error: {other:?}"),
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_decodes_raw_u16_curve_payload() {
        let path = temp_sdt_path("fcs_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let mut payload = Vec::new();
        for value in [7u16, 11, 13] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 3);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 1);
        assert_eq!(reader.metadata().image_count, 1);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "raw_u16_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader.metadata().series_metadata.get("sdt_curve_variant") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "FCS"),
            other => panic!("unexpected SDT curve metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "raw_u16_le"),
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_sample_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 3),
            other => panic!("unexpected SDT curve sample count: {other:?}"),
        }

        let plane = reader.open_bytes(0).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![7, 11, 13]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_decodes_zip_deflated_u16_curve_payload() {
        let path = temp_sdt_path("fcs_zip_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let mut raw_curve = Vec::new();
        for value in [17u16, 19, 23, 29] {
            raw_curve.extend_from_slice(&value.to_le_bytes());
        }
        let payload = zip_deflate_local_file(&raw_curve);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 4);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 1);
        assert_eq!(reader.metadata().image_count, 1);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "zip_u16_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "zip_deflate_raw_u16_le"),
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_sample_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 4),
            other => panic!("unexpected SDT curve sample count: {other:?}"),
        }

        let plane = reader.open_bytes(0).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![17, 19, 23, 29]);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_exposes_empty_zip_deflated_curve_as_metadata_only() {
        let path = temp_sdt_path("fcs_empty_zip_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let payload = zip_deflate_local_file(&[]);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 0);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 0);
        assert_eq!(reader.metadata().image_count, 0);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "empty_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "zip_deflate_raw_u16_le"),
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_sample_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 0),
            other => panic!("unexpected SDT curve sample count: {other:?}"),
        }
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::PlaneOutOfRange(0))
        ));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_exposes_empty_raw_curve_as_metadata_only() {
        let path = temp_sdt_path("fcs_empty_raw_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &[]);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 0);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 0);
        assert_eq!(reader.metadata().image_count, 0);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "empty_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "raw_u16_le"),
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_sample_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 0),
            other => panic!("unexpected SDT curve sample count: {other:?}"),
        }
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::PlaneOutOfRange(0))
        ));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_preserves_odd_sized_raw_curve_payload_as_bytes() {
        let path = temp_sdt_path("fcs_odd_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let payload = vec![1, 2, 3, 4, 5];
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 5);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 1);
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.metadata().pixel_type, PixelType::Uint8);
        assert_eq!(reader.metadata().bits_per_pixel, 8);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "raw_odd_byte_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "raw_bytes_odd_length"),
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_byte_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 5),
            other => panic!("unexpected SDT curve byte count: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_diagnostic")
        {
            Some(MetadataValue::String(v)) => {
                assert!(v.contains("odd byte count 5"));
                assert!(v.contains("preserving raw bytes"));
            }
            other => panic!("unexpected SDT curve diagnostic: {other:?}"),
        }
        assert_eq!(reader.open_bytes(0).unwrap(), payload);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 3, 1).unwrap(),
            vec![2, 3, 4]
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_measurement_mode_preserves_odd_sized_zip_curve_payload_as_bytes() {
        let path = temp_sdt_path("fcs_odd_zip_curve.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let raw_curve = vec![9, 8, 7];
        let payload = zip_deflate_local_file(&raw_curve);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 3);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_c, 1);
        assert_eq!(reader.metadata().size_t, 1);
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.metadata().pixel_type, PixelType::Uint8);
        assert_eq!(reader.metadata().bits_per_pixel, 8);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "zip_odd_byte_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_encoding")
        {
            Some(MetadataValue::String(v)) => {
                assert_eq!(v, "zip_deflate_raw_bytes_odd_length")
            }
            other => panic!("unexpected SDT curve payload encoding: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_byte_count")
        {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 3),
            other => panic!("unexpected SDT curve byte count: {other:?}"),
        }
        match reader
            .metadata()
            .series_metadata
            .get("sdt_curve_payload_diagnostic")
        {
            Some(MetadataValue::String(v)) => {
                assert!(v.contains("decoded to odd byte count 3"));
                assert!(v.contains("preserving raw bytes"));
            }
            other => panic!("unexpected SDT curve diagnostic: {other:?}"),
        }
        assert_eq!(reader.open_bytes(0).unwrap(), raw_curve);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_fcs_zip_curve_with_unsupported_method_preserves_header_diagnostics() {
        let path = temp_sdt_path("fcs_zip_method_diagnostic.sdt");
        let setup = synthetic_setup(4, 1, 4);
        let measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        let payload = zip_local_file_with_method(0, b"curve-raw.bin", &[1, 2, 3, 4]);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        let metadata = &reader.metadata().series_metadata;
        match metadata.get("sdt_data_block_layout") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "non_image_curve"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }
        match metadata.get("sdt_unsupported_layout_reason") {
            Some(MetadataValue::String(v)) => {
                assert!(v.contains("unsupported ZIP-deflated curve payload"));
                assert!(v.contains("unsupported SDT ZIP compression method 0"));
            }
            other => panic!("unexpected SDT unsupported metadata: {other:?}"),
        }
        match metadata.get("sdt_curve_zip_method") {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 0),
            other => panic!("unexpected SDT ZIP method metadata: {other:?}"),
        }
        match metadata.get("sdt_curve_zip_declared_uncompressed_size") {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 4),
            other => panic!("unexpected SDT ZIP size metadata: {other:?}"),
        }
        match metadata.get("sdt_curve_zip_file_name_preview") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "curve-raw.bin"),
            other => panic!("unexpected SDT ZIP name metadata: {other:?}"),
        }
        match metadata.get("sdt_curve_zip_leading_bytes") {
            Some(MetadataValue::Bytes(v)) => assert_eq!(&v[..4], b"PK\x03\x04"),
            other => panic!("unexpected SDT ZIP leading-byte metadata: {other:?}"),
        }

        let err = reader.open_bytes(0).unwrap_err();
        match err {
            BioFormatsError::UnsupportedFormat(msg) => {
                assert!(msg.contains("unsupported Becker & Hickl SDT/SPC data block layout"));
                assert!(msg.contains("unsupported SDT ZIP compression method 0"));
            }
            other => panic!("unexpected SDT error: {other:?}"),
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_preserves_measurement_descriptor_scalars_as_metadata() {
        let path = temp_sdt_path("descriptor_metadata.sdt");
        let setup = synthetic_setup(3, 2, 5);
        let measure_info = synthetic_measure_info(13, 3, 2, 5, 2);
        let payload = padded_decay_payload(3, 2, 5, 20);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        let metadata = &reader.metadata().series_metadata;
        for (key, expected) in [
            ("sdt_measurement_mode", 13),
            ("sdt_measurement_adc_re", 5),
            ("sdt_measurement_stopt", 0),
            ("sdt_measurement_incr", 1),
            ("sdt_measurement_scan_x", 3),
            ("sdt_measurement_scan_y", 2),
            ("sdt_measurement_scan_rx", 2),
        ] {
            match metadata.get(key) {
                Some(MetadataValue::Int(v)) => assert_eq!(*v, expected, "{key}"),
                other => panic!("unexpected {key} metadata: {other:?}"),
            }
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_sets_lifetime_modulo_t_from_tac_range_like_java() {
        let path = temp_sdt_path("modulo_lifetime.sdt");
        let setup = synthetic_setup(3, 2, 5);
        let mut measure_info = synthetic_measure_info(13, 3, 2, 5, 2);
        // tacR = 50 ns, tacG = 4: timeBase = 1e9 * tacR / tacG = 12.5 ns.
        measure_info[64..68].copy_from_slice(&50e-9f32.to_le_bytes());
        measure_info[68..70].copy_from_slice(&4i16.to_le_bytes());
        let payload = padded_decay_payload(3, 2, 5, 20);
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        let modulo = meta.modulo_t.as_ref().expect("SDT moduloT");
        assert_eq!(modulo.modulo_type, "lifetime");
        assert_eq!(modulo.unit, "ps");
        assert_eq!(modulo.start, 0.0);
        // step = timeBase * 1000 / timeBins, end = step * (sizeT - 1)
        assert!((modulo.step - 2500.0).abs() < 1e-3, "{}", modulo.step);
        let end = modulo.step * f64::from(meta.size_t - 1);
        assert!((modulo.end - end).abs() < 1e-6);
        let ome = reader.ome_metadata().unwrap();
        assert!(ome.images[0].modulo_t.is_some());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_real_file_modulo_t_matches_java_oracle() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("userdata/openmicroscopy-images/SDT/gh-4198/FocalCheck_A1_20x_8xzoom_800nm.sdt");
        if !path.exists() {
            return;
        }
        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        for series in 0..2 {
            reader.set_series(series).unwrap();
            // Java 8.5.0 ImageInfo -omexml: <ModuloAlongT End="12505.339625152115"
            // Start="0.0" Step="3.0538069902691367" Type="lifetime" Unit="ps"/>
            let modulo = reader.metadata().modulo_t.clone().unwrap();
            assert!((modulo.step - 3.0538069902691367).abs() < 1e-9);
            assert!((modulo.end - 12505.339625152115).abs() < 1e-6);
        }
    }

    #[test]
    fn sdt_mode13_single_channel_block_reads_first_plane_with_descriptor_channels() {
        let path = temp_sdt_path("mode13_single_channel_block.sdt");
        let setup = synthetic_mode13_setup(3, 2, 5);
        let measure_infos = vec![
            synthetic_measure_info(13, 0, 0, 5, 1),
            synthetic_measure_info(13, 0, 0, 5, 1),
        ];
        let payload = padded_decay_payload(3, 2, 5, 20);
        write_single_block_sdt_with_measure_infos(&path, &setup, &measure_infos, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_x, 3);
        assert_eq!(reader.metadata().size_y, 2);
        assert_eq!(reader.metadata().size_c, 2);
        assert_eq!(reader.metadata().size_t, 5);
        assert_eq!(reader.metadata().image_count, 10);
        match reader
            .metadata()
            .series_metadata
            .get("sdt_data_block_layout")
        {
            Some(MetadataValue::String(v)) => assert_eq!(v, "image"),
            other => panic!("unexpected SDT layout metadata: {other:?}"),
        }

        let plane = reader.open_bytes(4).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![24, 34, 44, 124, 134, 144]);

        let region = reader.open_bytes_region(4, 1, 1, 2, 1).unwrap();
        let region_values: Vec<u16> = region
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(region_values, vec![134, 144]);

        let _ = fs::remove_file(path);
    }

    fn put_f32(buf: &mut [u8], off: usize, value: f32) {
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn sdt_parses_fcs_and_hist_descriptor_subblocks_as_metadata() {
        // Build a full-length measurement descriptor with all five sub-blocks
        // present (MeasureInfo 211, MeasStopInfo 60, MeasFCSInfo 38, extended
        // MeasureInfo 26, MeasHISTInfo 24 = 359 bytes) so the FCS/FIDA/FILDA/MCS
        // curve descriptors are decoded.
        let path = temp_sdt_path("fcs_hist_descriptor.sdt");
        let setup = synthetic_setup(4, 1, 4);
        // FCS measurement mode (3), single-line, 4 time bins, 1 channel.
        let mut measure_info = synthetic_measure_info(3, 4, 1, 4, 1);
        measure_info.resize(211 + 60 + 38 + 26 + 24, 0);

        // MeasStopInfo at offset 211: status (u16) and stopTime (f32).
        put_u16(&mut measure_info, 211, 7);
        put_f32(&mut measure_info, 211 + 4, 1.5);

        // MeasFCSInfo at offset 271: fcsDecayCalc bitmask (decay|fcs|FIDA|MCS)
        // at +2, fcsPoints (i32) at +16 (chan, fcsDecayCalc, mtResol, cortime,
        // calcPhotons all precede it).
        put_u16(&mut measure_info, 271 + 2, 0b10111);
        put_i32(&mut measure_info, 271 + 16, 1024);

        // Extended MeasureInfo at offset 309: imageX (i32) and detType (i16).
        put_i32(&mut measure_info, 309, 256);
        put_i16(&mut measure_info, 309 + 22, 9);

        // MeasHISTInfo at offset 335: fidaPoints (+8), fildaPoints (+12),
        // mcsPoints (+20).
        put_i32(&mut measure_info, 335 + 8, 64);
        put_i32(&mut measure_info, 335 + 12, 32);
        put_i32(&mut measure_info, 335 + 20, 256);

        // Provide a raw curve payload (mode 3 is a non-image FCS curve).
        let payload = vec![0u8; 8];
        write_single_block_sdt_with_measure_info(&path, &setup, &measure_info, &payload);

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        let metadata = &reader.metadata().series_metadata;

        for (key, expected) in [
            ("MeasStopInfo.status", 7),
            ("MeasFCSInfo.fcsDecayCalc", 0b10111),
            ("MeasFCSInfo.fcsPoints", 1024),
            ("MeasureInfo.imageX", 256),
            ("MeasureInfo.detType", 9),
            ("MeasHISTInfo.fidaPoints", 64),
            ("MeasHISTInfo.fildaPoints", 32),
            ("MeasHISTInfo.mcsPoints", 256),
        ] {
            match metadata.get(key) {
                Some(MetadataValue::Int(v)) => assert_eq!(*v, expected, "{key}"),
                other => panic!("unexpected {key} metadata: {other:?}"),
            }
        }
        match metadata.get("MeasStopInfo.stopTime") {
            Some(MetadataValue::Float(v)) => assert!((*v - 1.5).abs() < 1e-6),
            other => panic!("unexpected MeasStopInfo.stopTime metadata: {other:?}"),
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn sdt_binary_setup_mcsta_points_sizes_mcs_ta_series() {
        let path = temp_sdt_path("mcsta.sdt");
        let setup = synthetic_setup_with_mcsta_points(3);
        let setup_offs = 42u32;
        let data_block_offs = setup_offs as usize + setup.len();

        let block0 = decay_payload(4, 1, 4, 10);
        let block1 = decay_payload(4, 1, 3, 100);
        let block0_header = data_block_offs;
        let block1_header = block0_header + 22 + block0.len();

        let mut file = vec![0; 42];
        put_i16(&mut file, 0, 1);
        put_i32(&mut file, 8, setup_offs as i32);
        put_u16(&mut file, 12, setup.len() as u16);
        put_i32(&mut file, 14, data_block_offs as i32);
        put_i16(&mut file, 18, 2);
        put_i32(&mut file, 20, 0);
        put_i32(&mut file, 24, 0);
        put_i16(&mut file, 28, 0);
        put_i16(&mut file, 30, 0);
        put_u16(&mut file, 32, 0x5555);
        file.extend_from_slice(&setup);

        file.resize(block0_header + 22, 0);
        put_i16(&mut file, block0_header, 0);
        put_i32(&mut file, block0_header + 2, (block0_header + 22) as i32);
        put_i32(&mut file, block0_header + 6, block1_header as i32);
        put_u32(&mut file, block0_header + 18, block0.len() as u32);
        file.extend_from_slice(&block0);

        file.resize(block1_header + 22, 0);
        put_i16(&mut file, block1_header, 1);
        put_i32(&mut file, block1_header + 2, (block1_header + 22) as i32);
        put_i32(&mut file, block1_header + 6, 0);
        put_u32(&mut file, block1_header + 18, block1.len() as u32);
        file.extend_from_slice(&block1);

        fs::write(&path, file).unwrap();

        let mut reader = SdtReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.metadata().size_t, 4);
        assert_eq!(reader.metadata().image_count, 4);

        reader.set_series(1).unwrap();
        assert_eq!(reader.metadata().size_t, 3);
        assert_eq!(reader.metadata().image_count, 3);
        match reader.metadata().series_metadata.get("time_channels") {
            Some(MetadataValue::Int(v)) => assert_eq!(*v, 4),
            other => panic!("unexpected time_channels metadata: {other:?}"),
        }

        let plane = reader.open_bytes(2).unwrap();
        let values: Vec<u16> = plane
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(values, vec![102, 112, 122, 132]);

        let _ = fs::remove_file(path);
    }
}

#[derive(Clone, Debug)]
struct LiFlimLayout {
    compression: String,
    datatype: String,
    packing: String,
    size_x: u32,
    size_y: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    phases: u32,
    frequencies: u32,
    pixel_type: PixelType,
    bits_per_pixel: u8,
    uint12_packed: bool,
}

/// Reader for Lambert Instruments LI-FLIM `.fli` files.
///
/// This ports the bounded Java `LiFlimReader` header contract and raw pixel
/// paths: INI header terminated by `{END}`, version 1.0/2.0 dimensional keys,
/// gzip flag, and UINT12 packed-pixel expansion.
pub struct LiFlimReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    metas: Vec<ImageMetadata>,
    data_offset: u64,
    layouts: Vec<LiFlimLayout>,
    current_series: usize,
    /// Java `gz` / `gzPos`: the open gzip stream and its decoded position, so
    /// sequential planes do not re-inflate the stream from the start.
    gz: Option<(
        usize,
        flate2::read::MultiGzDecoder<std::io::BufReader<File>>,
    )>,
}

impl LiFlimReader {
    pub fn new() -> Self {
        Self {
            path: None,
            meta: None,
            metas: Vec::new(),
            data_offset: 0,
            layouts: Vec::new(),
            current_series: 0,
            gz: None,
        }
    }
}

impl Default for LiFlimReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for LiFlimReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("fli"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.windows(b"{END}".len()).any(|w| w == b"{END}")
            && std::str::from_utf8(header)
                .map(|s| s.contains("FLIMIMAGE") || s.contains("pixelFormat"))
                .unwrap_or(false)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        let mut file = File::open(path).map_err(BioFormatsError::Io)?;
        let (header, data_offset) = read_liflim_header(&mut file)?;
        let ini = parse_liflim_ini(&header);
        let layouts = parse_liflim_layouts(&ini)?;

        let metas: Vec<ImageMetadata> = layouts
            .iter()
            .map(|layout| liflim_metadata_for_layout(layout, &ini))
            .collect();
        self.meta = metas.first().cloned();
        self.metas = metas;
        self.data_offset = data_offset;
        self.layouts = layouts;
        self.current_series = 0;
        self.gz = None;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.metas.clear();
        self.data_offset = 0;
        self.layouts.clear();
        self.current_series = 0;
        self.gz = None;
        Ok(())
    }

    fn series_count(&self) -> usize {
        self.layouts.len().max(1)
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.layouts.len().max(1) {
            return Err(BioFormatsError::SeriesOutOfRange(s));
        }
        self.current_series = s;
        if let Some(meta) = self.metas.get(s) {
            self.meta = Some(meta.clone());
        }
        Ok(())
    }

    fn series(&self) -> usize {
        self.current_series
    }

    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let layout = self
            .layouts
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        let plane_bytes = liflim_plane_bytes(meta)?;
        let stored_plane_bytes = if layout.uint12_packed {
            plane_bytes
                .checked_mul(3)
                .and_then(|n| n.checked_div(4))
                .ok_or_else(|| {
                    BioFormatsError::Format("LI-FLIM UINT12 plane size overflow".into())
                })?
        } else {
            plane_bytes
        };
        let preceding_bytes =
            liflim_preceding_series_bytes(&self.metas, &self.layouts, self.current_series)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        let plane_offset = (plane_index as usize)
            .checked_mul(stored_plane_bytes)
            .ok_or_else(|| BioFormatsError::Format("LI-FLIM plane offset overflow".into()))?;
        let offset = preceding_bytes
            .checked_add(plane_offset)
            .ok_or_else(|| BioFormatsError::Format("LI-FLIM plane offset overflow".into()))?;
        let mut stored = vec![0u8; stored_plane_bytes];
        match layout.compression.as_str() {
            "0" => {
                // Java: in.seek(dataOffset + planeSize * no) (+ preceding series)
                let mut f = File::open(path).map_err(BioFormatsError::Io)?;
                f.seek(SeekFrom::Start(self.data_offset + offset as u64))
                    .map_err(BioFormatsError::Io)?;
                if layout.uint12_packed {
                    // UINT12stream.readFully: a short final plane stays zero-padded.
                    read_up_to(&mut f, &mut stored)?;
                } else {
                    f.read_exact(&mut stored).map_err(|_| {
                        BioFormatsError::InvalidData(format!(
                            "LI-FLIM payload shorter than declared plane {plane_index}"
                        ))
                    })?;
                }
            }
            "1" => {
                // prepareGZipStream: reuse the stream when reading forward,
                // reinitialise from dataOffset otherwise.
                if self.gz.as_ref().is_none_or(|(pos, _)| *pos > offset) {
                    let mut f = File::open(path).map_err(BioFormatsError::Io)?;
                    f.seek(SeekFrom::Start(self.data_offset))
                        .map_err(BioFormatsError::Io)?;
                    self.gz = Some((
                        0,
                        flate2::read::MultiGzDecoder::new(std::io::BufReader::new(f)),
                    ));
                }
                let (pos, gz) = self.gz.as_mut().expect("gzip stream initialised");
                let skip = (offset - *pos) as u64;
                let skipped = std::io::copy(&mut gz.by_ref().take(skip), &mut std::io::sink())
                    .map_err(|e| {
                        BioFormatsError::Codec(format!("LI-FLIM gzip decode failed: {e}"))
                    })?;
                if skipped != skip {
                    self.gz = None;
                    return Err(BioFormatsError::InvalidData(format!(
                        "LI-FLIM payload shorter than declared plane {plane_index}"
                    )));
                }
                // gz.readFully: EOFException is logged and the rest stays zero.
                let n = read_up_to(gz, &mut stored).map_err(|e| {
                    BioFormatsError::Codec(format!("LI-FLIM gzip decode failed: {e}"))
                })?;
                *pos = offset + n;
            }
            other => {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "LI-FLIM unknown compression type: {other}"
                )));
            }
        }
        let stored = &stored[..];

        if layout.uint12_packed {
            let unpacked = if layout.packing.eq_ignore_ascii_case("msb") {
                liflim_convert12_to_16_msb(stored)
            } else {
                liflim_convert12_to_16_lsb(stored)
            };
            if unpacked.len() != plane_bytes {
                return Err(BioFormatsError::InvalidData(
                    "LI-FLIM UINT12 payload is not a whole number of packed samples".into(),
                ));
            }
            Ok(unpacked)
        } else {
            Ok(stored.to_vec())
        }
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
        crop_full_plane("LI-FLIM", &full, meta, meta.size_c as usize, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{create_lsid, OmeMetadata, OmeROI, OmeShape};

        if self.metas.is_empty() {
            return None;
        }

        let file_name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_default();
        let mut ome = OmeMetadata::default();
        for (image_index, meta) in self.metas.iter().enumerate() {
            if ome.populate_pixels(meta, image_index).is_err() {
                return None;
            }
            let image = ome.images.get_mut(image_index)?;
            let suffix = if image_index == 0 {
                "Primary Image #1"
            } else {
                "Background Image #1"
            };
            image.name = Some(format!("{file_name} {suffix}"));
            image.modulo_z = meta.modulo_z.clone();
            image.modulo_t = meta.modulo_t.clone();
        }

        let primary = &self.metas[0];
        if let Some(image) = ome.images.get_mut(0) {
            let stamps = liflim_timestamp_millis(primary);
            let first_stamp = stamps.first().and_then(|(_, stamp)| *stamp);
            let exposure = liflim_exposure_time_seconds(primary);
            if !stamps.is_empty() || exposure.is_some() {
                image.planes = liflim_ome_planes(primary, &stamps, first_stamp, exposure);
            }
        }

        ome.rois = liflim_ome_rois(primary)
            .into_iter()
            .enumerate()
            .map(|(roi_index, points)| OmeROI {
                id: Some(create_lsid("ROI", &[roi_index])),
                name: None,
                shapes: vec![OmeShape::Polygon {
                    points,
                    the_z: None,
                    the_t: None,
                    the_c: None,
                }],
            })
            .collect();

        Some(ome)
    }
}

fn read_liflim_header(file: &mut File) -> Result<(String, u64)> {
    // Java: in.findString("{END}") -- scan forward in blocks, keeping only the
    // header text, never the pixel payload that follows.
    const MARKER: &[u8] = b"{END}";
    let mut bytes = Vec::new();
    let mut block = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut block).map_err(BioFormatsError::Io)?;
        if n == 0 {
            return Err(BioFormatsError::Format(
                "LI-FLIM header missing {END}".into(),
            ));
        }
        let search_from = bytes.len().saturating_sub(MARKER.len() - 1);
        bytes.extend_from_slice(&block[..n]);
        if let Some(pos) = bytes[search_from..]
            .windows(MARKER.len())
            .position(|w| w == MARKER)
        {
            let end = search_from + pos;
            let data_offset = end + MARKER.len();
            let header = String::from_utf8_lossy(&bytes[..end]).into_owned();
            return Ok((header, data_offset as u64));
        }
    }
}

/// `DataInputStream.readFully` that tolerates EOF (Java catches the
/// EOFException and keeps the zero-filled remainder); returns bytes read.
fn read_up_to(input: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(BioFormatsError::Io(e)),
        }
    }
    Ok(filled)
}

fn parse_liflim_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut tables: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current = section.trim().to_string();
            tables.entry(current.clone()).or_default();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        tables
            .entry(current.clone())
            .or_default()
            .insert(key.trim().to_string(), value.trim().to_string());
    }
    tables
}

/// Mirrors the generic INI-walk in Java `LiFlimReader.initOriginalMetadata()`
/// (the `for (IniTable table : ini)` loop), which calls
/// `addGlobalMeta(name + " - " + key, value)` for every key in every table.
///
/// `name` is the table header (`IniTable.HEADER_KEY`); for the version 2.0
/// default table our parser stores the section as the empty string, which Java
/// represents with `IniTable.DEFAULT_HEADER` ("MainTable").
fn liflim_add_global_meta(
    ini: &HashMap<String, HashMap<String, String>>,
    series_metadata: &mut HashMap<String, MetadataValue>,
) {
    const DEFAULT_HEADER: &str = "MainTable";
    for (section, table) in ini {
        let name = if section.is_empty() {
            DEFAULT_HEADER
        } else {
            section.as_str()
        };
        for (key, value) in table {
            let meta_key = format!("{name} - {key}");
            series_metadata.insert(meta_key, MetadataValue::String(value.clone()));
        }
    }
}

fn parse_liflim_layouts(
    ini: &HashMap<String, HashMap<String, String>>,
) -> Result<Vec<LiFlimLayout>> {
    let version = liflim_find_key(ini, "version").unwrap_or_else(|| "1.0".into());
    let dark_image;
    let (
        datatype,
        packing,
        channels,
        x_len,
        y_len,
        z_len,
        phases,
        frequencies,
        timestamps,
        compression,
    ) = if version == "2.0" {
        let base = ini.get("").ok_or_else(|| {
            BioFormatsError::Format("LI-FLIM 2.0 header missing default table".into())
        })?;
        let datatype = required_liflim_key(base, "pixelFormat")?;
        dark_image = base.get("nrOfDarkImages").cloned();
        (
            datatype.clone(),
            liflim_pixel_format_packing(&datatype),
            "1".into(),
            required_liflim_key(base, "x")?,
            required_liflim_key(base, "y")?,
            required_liflim_key(base, "z")?,
            "1".into(),
            "1".into(),
            required_liflim_key(base, "numberOfFrames")?,
            "0".into(),
        )
    } else {
        let layout = ini.get("FLIMIMAGE: LAYOUT").ok_or_else(|| {
            BioFormatsError::Format("LI-FLIM header missing FLIMIMAGE: LAYOUT table".into())
        })?;
        let info = ini.get("FLIMIMAGE: INFO").ok_or_else(|| {
            BioFormatsError::Format("LI-FLIM header missing FLIMIMAGE: INFO table".into())
        })?;
        dark_image = layout.get("hasDarkImage").cloned();
        (
            required_liflim_key(layout, "datatype")?,
            layout.get("packing").cloned().unwrap_or_default(),
            required_liflim_key(layout, "channels")?,
            required_liflim_key(layout, "x")?,
            required_liflim_key(layout, "y")?,
            required_liflim_key(layout, "z")?,
            required_liflim_key(layout, "phases")?,
            required_liflim_key(layout, "frequencies")?,
            required_liflim_key(layout, "timestamps")?,
            info.get("compression")
                .cloned()
                .unwrap_or_else(|| "0".into()),
        )
    };

    let mut layouts = Vec::new();
    layouts.push(liflim_make_layout(
        compression.clone(),
        datatype.clone(),
        packing.clone(),
        channels,
        x_len.clone(),
        y_len.clone(),
        z_len,
        phases,
        frequencies,
        timestamps,
    )?);

    if let Some(background) = ini.get("FLIMIMAGE: BACKGROUND") {
        let background_datatype = required_liflim_key(background, "datatype")?;
        layouts.push(liflim_make_layout(
            compression.clone(),
            background_datatype,
            background.get("packing").cloned().unwrap_or_default(),
            required_liflim_key(background, "channels")?,
            required_liflim_key(background, "x")?,
            required_liflim_key(background, "y")?,
            required_liflim_key(background, "z")?,
            required_liflim_key(background, "phases")?,
            required_liflim_key(background, "frequencies")?,
            required_liflim_key(background, "timestamps")?,
        )?);
    }

    if dark_image.as_deref() == Some("1") {
        layouts.push(liflim_make_layout(
            compression,
            datatype,
            packing,
            "1".into(),
            x_len,
            y_len,
            "1".into(),
            "1".into(),
            "1".into(),
            "1".into(),
        )?);
    }

    Ok(layouts)
}

fn liflim_make_layout(
    compression: String,
    datatype: String,
    packing: String,
    channels: String,
    x_len: String,
    y_len: String,
    z_len: String,
    phases: String,
    frequencies: String,
    timestamps: String,
) -> Result<LiFlimLayout> {
    let size_x = parse_liflim_u32("x", &x_len)?;
    let size_y = parse_liflim_u32("y", &y_len)?;
    let channels = parse_liflim_u32("channels", &channels)?;
    let z = parse_liflim_u32("z", &z_len)?;
    let phases = parse_liflim_u32("phases", &phases)?;
    let frequencies = parse_liflim_u32("frequencies", &frequencies)?;
    let timestamps = parse_liflim_u32("timestamps", &timestamps)?;
    let (pixel_type, bits_per_pixel, uint12_packed) =
        liflim_pixel_type(&datatype, packing.as_str())?;

    Ok(LiFlimLayout {
        compression,
        datatype,
        packing,
        size_x,
        size_y,
        size_z: z.saturating_mul(frequencies),
        size_c: channels,
        size_t: timestamps.saturating_mul(phases),
        phases,
        frequencies,
        pixel_type,
        bits_per_pixel,
        uint12_packed,
    })
}

fn liflim_metadata_for_layout(
    layout: &LiFlimLayout,
    ini: &HashMap<String, HashMap<String, String>>,
) -> ImageMetadata {
    let mut series_metadata = HashMap::new();
    series_metadata.insert("format".into(), MetadataValue::String("LI-FLIM".into()));
    series_metadata.insert(
        "compression".into(),
        MetadataValue::String(layout.compression.clone()),
    );
    series_metadata.insert(
        "datatype".into(),
        MetadataValue::String(layout.datatype.clone()),
    );
    series_metadata.insert(
        "packing".into(),
        MetadataValue::String(layout.packing.clone()),
    );
    // Mirror Java initOriginalMetadata(): surface every INI key/value pair as
    // global metadata under the "<table header> - <key>" key.
    liflim_add_global_meta(ini, &mut series_metadata);

    ImageMetadata {
        size_x: layout.size_x,
        size_y: layout.size_y,
        size_z: layout.size_z,
        size_c: layout.size_c,
        size_t: layout.size_t,
        pixel_type: layout.pixel_type,
        bits_per_pixel: (layout.bits_per_pixel).into(),
        image_count: layout.size_z.saturating_mul(layout.size_t),
        dimension_order: DimensionOrder::XYCZT,
        is_rgb: layout.size_c > 1,
        is_interleaved: true,
        is_indexed: false,
        is_little_endian: true,
        resolution_count: 1,
        thumbnail: false,
        false_color: false,
        series_metadata,
        lookup_table: None,
        modulo_z: Some(ModuloAnnotation {
            parent_dimension: "Z".into(),
            modulo_type: "frequency".into(),
            type_description: None,
            start: 0.0,
            step: layout.size_z as f64 / layout.frequencies.max(1) as f64,
            end: layout.size_z.saturating_sub(1) as f64,
            unit: String::new(),
            labels: Vec::new(),
        }),
        modulo_c: None,
        modulo_t: Some(ModuloAnnotation {
            parent_dimension: "T".into(),
            modulo_type: "phase".into(),
            type_description: None,
            start: 0.0,
            step: layout.size_t as f64 / layout.phases.max(1) as f64,
            end: layout.size_t.saturating_sub(1) as f64,
            unit: String::new(),
            labels: Vec::new(),
        }),
    }
}

fn required_liflim_key(table: &HashMap<String, String>, key: &str) -> Result<String> {
    table
        .get(key)
        .cloned()
        .ok_or_else(|| BioFormatsError::Format(format!("LI-FLIM header missing {key}")))
}

fn liflim_find_key(ini: &HashMap<String, HashMap<String, String>>, key: &str) -> Option<String> {
    ini.values().find_map(|table| table.get(key).cloned())
}

fn parse_liflim_u32(key: &str, value: &str) -> Result<u32> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| BioFormatsError::Format(format!("LI-FLIM invalid {key}: {value}")))?;
    if parsed == 0 {
        Err(BioFormatsError::Format(format!(
            "LI-FLIM {key} must be non-zero"
        )))
    } else {
        Ok(parsed)
    }
}

fn liflim_pixel_format_packing(datatype: &str) -> String {
    let lower = datatype.to_ascii_lowercase();
    if lower.contains("msb") {
        "msb".into()
    } else if lower.contains("lsb") {
        "lsb".into()
    } else {
        String::new()
    }
}

fn liflim_pixel_type(datatype: &str, packing: &str) -> Result<(PixelType, u8, bool)> {
    let upper = datatype.to_ascii_uppercase();
    if upper == "UINT8" || liflim_pixel_format_bits(&upper) == Some(8) {
        Ok((PixelType::Uint8, 8, false))
    } else if upper == "INT8" {
        Ok((PixelType::Int8, 8, false))
    } else if upper == "UINT16" || matches!(liflim_pixel_format_bits(&upper), Some(10 | 14 | 16)) {
        Ok((PixelType::Uint16, 16, false))
    } else if upper == "INT16" {
        Ok((PixelType::Int16, 16, false))
    } else if upper == "UINT32" {
        Ok((PixelType::Uint32, 32, false))
    } else if upper == "INT32" {
        Ok((PixelType::Int32, 32, false))
    } else if upper == "REAL32" {
        Ok((PixelType::Float32, 32, false))
    } else if upper == "REAL64" {
        Ok((PixelType::Float64, 64, false))
    } else if upper == "UINT12" || liflim_pixel_format_bits(&upper) == Some(12) {
        Ok((PixelType::Uint16, 12, !packing.is_empty()))
    } else {
        Err(BioFormatsError::Format(format!(
            "LI-FLIM unknown data type: {datatype}"
        )))
    }
}

fn liflim_pixel_format_bits(datatype: &str) -> Option<u8> {
    let digits: String = datatype.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn liflim_plane_bytes(meta: &ImageMetadata) -> Result<usize> {
    meta.size_x
        .checked_mul(meta.size_y)
        .and_then(|n| n.checked_mul(meta.size_c))
        .and_then(|n| (n as usize).checked_mul(meta.pixel_type.bytes_per_sample()))
        .ok_or_else(|| BioFormatsError::Format("LI-FLIM plane size overflow".into()))
}

fn liflim_stored_plane_bytes(meta: &ImageMetadata, layout: &LiFlimLayout) -> Result<usize> {
    let plane_bytes = liflim_plane_bytes(meta)?;
    if layout.uint12_packed {
        plane_bytes
            .checked_mul(3)
            .and_then(|n| n.checked_div(4))
            .ok_or_else(|| BioFormatsError::Format("LI-FLIM UINT12 plane size overflow".into()))
    } else {
        Ok(plane_bytes)
    }
}

fn liflim_preceding_series_bytes(
    metas: &[ImageMetadata],
    layouts: &[LiFlimLayout],
    series: usize,
) -> Result<usize> {
    let mut total = 0usize;
    for (meta, layout) in metas.iter().zip(layouts.iter()).take(series) {
        let series_bytes = liflim_stored_plane_bytes(meta, layout)?
            .checked_mul(meta.image_count as usize)
            .ok_or_else(|| BioFormatsError::Format("LI-FLIM series offset overflow".into()))?;
        total = total
            .checked_add(series_bytes)
            .ok_or_else(|| BioFormatsError::Format("LI-FLIM series offset overflow".into()))?;
    }
    Ok(total)
}

fn liflim_convert12_to_16_lsb(image: &[u8]) -> Vec<u8> {
    let mut image16 = vec![0; image.len() * 4 / 3];
    if image16.len() / 4 != image.len() / 3 {
        return Vec::new();
    }
    for (chunk, out) in image
        .as_chunks::<3>()
        .0
        .iter()
        .zip(image16.as_chunks_mut::<4>().0)
    {
        out[0] = chunk[0];
        out[1] = chunk[1] & 0x0f;
        out[2] = ((chunk[1] & 0xf0) >> 4) | ((chunk[2] & 0x0f) << 4);
        out[3] = (chunk[2] & 0xf0) >> 4;
    }
    image16
}

fn liflim_convert12_to_16_msb(image: &[u8]) -> Vec<u8> {
    let mut image16 = vec![0; image.len() * 4 / 3];
    if image16.len() / 4 != image.len() / 3 {
        return Vec::new();
    }
    for (chunk, out) in image
        .as_chunks::<3>()
        .0
        .iter()
        .zip(image16.as_chunks_mut::<4>().0)
    {
        out[0] = ((chunk[0] & 0x0f) << 4) | ((chunk[1] & 0xf0) >> 4);
        out[1] = (chunk[0] & 0xf0) >> 4;
        out[2] = chunk[2];
        out[3] = chunk[1] & 0x0f;
    }
    image16
}

fn liflim_effective_size_c(meta: &ImageMetadata) -> u32 {
    if meta.is_rgb {
        1
    } else {
        meta.size_c.max(1)
    }
}

fn liflim_timestamp_millis(meta: &ImageMetadata) -> Vec<(u32, Option<i64>)> {
    let mut stamps = BTreeMap::new();
    for (key, value) in &meta.series_metadata {
        let Some(index_text) = key.strip_prefix("FLIMIMAGE: TIMESTAMPS - t") else {
            continue;
        };
        let Ok(index) = index_text.parse::<u32>() else {
            continue;
        };
        let Some(text) = liflim_metadata_string(value) else {
            continue;
        };
        let mut words = text.split_whitespace();
        let (Some(hi), Some(lo)) = (words.next(), words.next()) else {
            stamps.insert(index, None);
            continue;
        };
        // Java: DateTools.getMillisFromTicks(Long.parseLong(stampWords[0]),
        // Long.parseLong(stampWords[1])).
        let parsed = hi
            .parse::<i64>()
            .ok()
            .zip(lo.parse::<i64>().ok())
            .map(|(hi, lo)| crate::common::date_tools::get_millis_from_ticks(hi, lo));
        stamps.insert(index, parsed);
    }
    stamps.into_iter().collect()
}

fn liflim_exposure_time_seconds(meta: &ImageMetadata) -> Option<f64> {
    meta.series_metadata.iter().find_map(|(key, value)| {
        if key != "ExposureTime" && !key.ends_with(" - ExposureTime") {
            return None;
        }
        let text = liflim_metadata_string(value)?;
        let mut parts = text.split_whitespace();
        let amount = parts.next()?.parse::<f64>().ok()?;
        let units = parts.next().unwrap_or("s").to_ascii_lowercase();
        if units == "ms" {
            Some(amount / 1000.0)
        } else {
            Some(amount)
        }
    })
}

fn liflim_ome_planes(
    meta: &ImageMetadata,
    stamps: &[(u32, Option<i64>)],
    first_stamp: Option<i64>,
    exposure_time: Option<f64>,
) -> Vec<crate::common::ome_metadata::OmePlane> {
    let mut planes = Vec::new();
    let effective_c = liflim_effective_size_c(meta);
    for t in 0..meta.size_t.max(1) {
        let delta_t = stamps
            .iter()
            .find(|(index, _)| *index == t)
            .and_then(|(_, stamp)| stamp.zip(first_stamp))
            .map(|(stamp, first)| (stamp - first) as f64 / 1000.0);
        for c in 0..effective_c {
            for z in 0..meta.size_z.max(1) {
                planes.push(crate::common::ome_metadata::OmePlane {
                    the_z: z,
                    the_c: c,
                    the_t: t,
                    delta_t,
                    exposure_time,
                    position_x: None,
                    position_y: None,
                    position_z: None,
                    position_x_unit: None,
                    position_y_unit: None,
                    position_z_unit: None,
                });
            }
        }
    }
    planes
}

fn liflim_ome_rois(meta: &ImageMetadata) -> Vec<Vec<(f64, f64)>> {
    let mut rois: BTreeMap<usize, BTreeMap<usize, String>> = BTreeMap::new();
    for (key, value) in &meta.series_metadata {
        let Some(rest) = key.strip_prefix("ROI: ROI") else {
            continue;
        };
        let Some((roi_text, point_text)) = rest.split_once(" - p") else {
            continue;
        };
        let (Ok(roi_index), Ok(point_index)) =
            (roi_text.parse::<usize>(), point_text.parse::<usize>())
        else {
            continue;
        };
        let Some(text) = liflim_metadata_string(value) else {
            continue;
        };
        rois.entry(roi_index)
            .or_default()
            .insert(point_index, text.replace(' ', ","));
    }

    rois.into_values()
        .filter_map(|points| {
            let parsed: Vec<(f64, f64)> = points
                .into_values()
                .filter_map(|point| {
                    let values: Vec<f64> = point
                        .split(',')
                        .filter(|v| !v.is_empty())
                        .filter_map(|v| v.parse::<f64>().ok())
                        .collect();
                    values.first().copied().zip(values.get(1).copied())
                })
                .collect();
            (parsed.len() >= 2).then_some(parsed)
        })
        .collect()
}

fn liflim_metadata_string(value: &MetadataValue) -> Option<String> {
    match value {
        MetadataValue::String(v) => Some(v.clone()),
        MetadataValue::Int(v) => Some(v.to_string()),
        MetadataValue::Float(v) => Some(v.to_string()),
        MetadataValue::Bool(v) => Some(v.to_string()),
        MetadataValue::Bytes(_) => None,
    }
}

#[cfg(test)]
mod liflim_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_liflim_{nanos}_{name}"))
    }

    fn write_liflim(path: &Path, header: &str, payload: &[u8]) {
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(b"{END}");
        bytes.extend_from_slice(payload);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn liflim_gzip_planes_stream_forward_and_reopen_backwards_like_java() {
        use std::io::Write;
        let path = temp_path("gz.fli");
        let header = "\
[FLIMIMAGE: INFO]
version=1.0
compression=1
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=3
y=2
z=1
phases=1
frequencies=1
timestamps=3
";
        let mut payload = Vec::new();
        for value in 1u16..=18 {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&payload).unwrap();
        write_liflim(&path, header, &gz.finish().unwrap());

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        for no in [1usize, 2, 0, 2] {
            assert_eq!(
                reader.open_bytes(no as u32).unwrap(),
                payload[no * 12..(no + 1) * 12].to_vec(),
                "plane {no}"
            );
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_reads_uncompressed_version1_planes_and_regions() {
        let path = temp_path("raw.fli");
        let header = "\
[FLIMIMAGE: INFO]
version=1.0
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=3
y=2
z=1
phases=1
frequencies=1
timestamps=2
";
        let mut payload = Vec::new();
        for value in 1u16..=12 {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        write_liflim(&path, header, &payload);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(
            (
                meta.size_x,
                meta.size_y,
                meta.size_z,
                meta.size_c,
                meta.size_t
            ),
            (3, 2, 1, 1, 2)
        );
        assert_eq!(meta.pixel_type, PixelType::Uint16);
        assert_eq!(meta.image_count, 2);

        assert_eq!(reader.open_bytes(1).unwrap(), payload[12..24].to_vec());
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 2, 1).unwrap(),
            vec![8, 0, 9, 0]
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_expands_uint12_lsb_payloads_like_java() {
        let path = temp_path("uint12.fli");
        let header = "\
[FLIMIMAGE: INFO]
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT12
packing=lsb
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=1
";
        write_liflim(&path, header, &[0xbc, 0x3a, 0x12]);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().bits_per_pixel, 12);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0xbc, 0x0a, 0x23, 0x01]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_surfaces_ini_keys_including_background_table() {
        let path = temp_path("background.fli");
        let header = "\
[FLIMIMAGE: INFO]
version=1.0
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=1
hasDarkImage=0
[FLIMIMAGE: BACKGROUND]
datatype=UINT16
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=1
";
        let mut payload = Vec::new();
        for value in 1u16..=2 {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        write_liflim(&path, header, &payload);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        let md = &reader.metadata().series_metadata;

        // Background-table keys are surfaced under Java's "<header> - <key>" form.
        match md.get("FLIMIMAGE: BACKGROUND - datatype") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "UINT16"),
            other => panic!("missing background datatype metadata: {other:?}"),
        }
        match md.get("FLIMIMAGE: BACKGROUND - channels") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "1"),
            other => panic!("missing background channels metadata: {other:?}"),
        }
        // The layout/info keys are surfaced too (e.g. hasDarkImage, version).
        match md.get("FLIMIMAGE: LAYOUT - hasDarkImage") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "0"),
            other => panic!("missing hasDarkImage metadata: {other:?}"),
        }
        match md.get("FLIMIMAGE: INFO - version") {
            Some(MetadataValue::String(v)) => assert_eq!(v, "1.0"),
            other => panic!("missing version metadata: {other:?}"),
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_exposes_background_table_as_second_series() {
        let path = temp_path("background_series.fli");
        let header = "\
[FLIMIMAGE: INFO]
version=1.0
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=1
hasDarkImage=0
[FLIMIMAGE: BACKGROUND]
datatype=UINT8
channels=1
x=3
y=1
z=1
phases=1
frequencies=1
timestamps=1
";
        let mut payload = Vec::new();
        payload.extend_from_slice(&10u16.to_le_bytes());
        payload.extend_from_slice(&20u16.to_le_bytes());
        payload.extend_from_slice(&[7, 8, 9]);
        write_liflim(&path, header, &payload);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![10, 0, 20, 0]);

        reader.set_series(1).unwrap();
        let meta = reader.metadata();
        assert_eq!(
            (meta.size_x, meta.size_y, meta.size_c, meta.size_t),
            (3, 1, 1, 1)
        );
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7, 8, 9]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_exposes_dark_image_as_trailing_series() {
        let path = temp_path("dark_series.fli");
        let header = "\
[FLIMIMAGE: INFO]
version=1.0
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=2
hasDarkImage=1
";
        let mut payload = Vec::new();
        for value in [1u16, 2, 3, 4, 99, 100] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        write_liflim(&path, header, &payload);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![3, 0, 4, 0]);

        reader.set_series(1).unwrap();
        let meta = reader.metadata();
        assert_eq!(
            (
                meta.size_x,
                meta.size_y,
                meta.size_z,
                meta.size_c,
                meta.size_t,
                meta.image_count
            ),
            (2, 1, 1, 1, 1, 1)
        );
        assert_eq!(reader.open_bytes(0).unwrap(), vec![99, 0, 100, 0]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_ome_metadata_projects_java_image_planes_and_roi_polygon() {
        let path = temp_path("ome.fli");
        let header = "\
ExposureTime=25 ms
[FLIMIMAGE: INFO]
version=1.0
compression=0
[FLIMIMAGE: LAYOUT]
datatype=UINT16
packing=lsb
channels=1
x=2
y=1
z=1
phases=1
frequencies=1
timestamps=2
hasDarkImage=1
[FLIMIMAGE: TIMESTAMPS]
t0=0 0
t1=0 20000
[ROI: INFO]
numregions=1
[ROI: ROI0]
name=cell
p0=1 2
p1=3 4
";
        let mut payload = Vec::new();
        for value in [1u16, 2, 3, 4, 99, 100] {
            payload.extend_from_slice(&value.to_le_bytes());
        }
        write_liflim(&path, header, &payload);

        let mut reader = LiFlimReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().expect("LI-FLIM OME metadata");
        let file_name = path.file_name().unwrap().to_str().unwrap();
        let primary_name = format!("{file_name} Primary Image #1");
        let background_name = format!("{file_name} Background Image #1");

        assert_eq!(ome.images.len(), 2);
        assert_eq!(ome.images[0].name.as_deref(), Some(primary_name.as_str()));
        assert_eq!(
            ome.images[1].name.as_deref(),
            Some(background_name.as_str())
        );
        assert_eq!(ome.images[0].channels.len(), 1);
        assert_eq!(ome.images[0].planes.len(), 2);
        assert_eq!(ome.images[0].planes[0].delta_t, Some(0.0));
        assert_eq!(ome.images[0].planes[1].delta_t, Some(0.002));
        assert_eq!(ome.images[0].planes[0].exposure_time, Some(0.025));

        assert_eq!(ome.rois.len(), 1);
        match &ome.rois[0].shapes[0] {
            crate::common::ome_metadata::OmeShape::Polygon { points, .. } => {
                assert_eq!(points, &vec![(1.0, 2.0), (3.0, 4.0)]);
            }
            other => panic!("expected LI-FLIM ROI polygon, got {other:?}"),
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn liflim_uint12_msb_helper_matches_java_byte_order() {
        assert_eq!(
            liflim_convert12_to_16_msb(&[0xab, 0xc1, 0x23]),
            vec![0xbc, 0x0a, 0x23, 0x01]
        );
        assert_eq!(liflim_convert12_to_16_lsb(&[1, 2]), vec![0, 0]);
    }
}
