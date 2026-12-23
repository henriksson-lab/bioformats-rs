use super::ifd::Compression;
use super::nikon::{decompress_nikon as decompress_nikon_tiff, NikonCompressionOptions};
use crate::common::codec::*;
use crate::common::error::{BioFormatsError, Result};

/// How a JPEG-compressed TIFF strip/tile's stored components map to output bytes.
///
/// Java TiffParser.getTile sets `codecOptions.ycbcr` only for
/// `PhotometricInterpretation == YCbCr`; every other photometric value leaves
/// the colour space to ImageIO's JPEG marker rules (JFIF, Adobe transform,
/// component ids, sampling factors), which `decompress_jpeg` follows. Aperio
/// `Photometric == RGB` tiles (ids 0/1/2, equal sampling, no JFIF) therefore
/// stay raw, while a `Photometric == RGB` TIFF whose tiles are JFIF or carry
/// ids 1/2/3 is converted from YCbCr as in Java and tifffile (libtiff and
/// OpenSlide emit the raw YCbCr components there).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JpegColor {
    /// Follow the JPEG markers as ImageIO does (`decompress_jpeg`). Used for
    /// every `PhotometricInterpretation` except YCbCr, and for non-TIFF callers.
    Default,
    /// Convert 3-component frames from YCbCr to RGB whatever the JPEG markers
    /// say; other component counts follow `decompress_jpeg`. Used for
    /// `PhotometricInterpretation == YCbCr`.
    YCbCr,
}

/// Decode a JPEG payload, honouring `color` for the YCbCr↔RGB transform.
pub(crate) fn decompress_jpeg_color(data: &[u8], color: JpegColor) -> Result<Vec<u8>> {
    match color {
        JpegColor::Default => decompress_jpeg(data),
        JpegColor::YCbCr => {
            // PhotometricInterpretation YCbCr fixes the colour space whatever
            // the JPEG markers say: libtiff (JPEGCOLORMODE_RGB) converts, and
            // Java TiffParser's codecOptions.ycbcr converts the components
            // that ImageIO's marker rules leave untouched.
            let payload = crate::common::codec::jpeg_payload(data);
            if let Some(out) = decompress_jpeg_libjpeg(payload, true) {
                return Ok(out);
            }
            let mut decoder = jpeg_decoder::Decoder::new(payload);
            if decoder.read_info().is_ok()
                && decoder
                    .info()
                    .is_some_and(|info| {
                        info.pixel_format == jpeg_decoder::PixelFormat::RGB24
                            && info.coding_process != jpeg_decoder::CodingProcess::Lossless
                    })
            {
                if let Some(out) = try_decompress_jpeg_zune(payload, true) {
                    return Ok(out);
                }
                decoder.set_color_transform(jpeg_decoder::ColorTransform::YCbCr);
                return decoder
                    .decode()
                    .map_err(|e| BioFormatsError::Codec(e.to_string()));
            }
            // Lossless (SOF3) tiles go through decompress_jpeg, which routes
            // them to the standard-conformant lossless decoder.
            decompress_jpeg(data)
        }
    }
}

/// Decompress one strip or tile, optionally selecting a reduced JPEG-2000
/// codestream resolution for synthetic TIFF sub-resolutions.
///
/// `window`, if given, is a `(x, y, w, h)` rectangle in block-local pixels
/// of the decoded block (`row_width` x `block_height`, byte-aligned
/// samples); only that rectangle of the `expected_len` block is returned,
/// row-major. A JPEG-2000 block whose codestream has the block's geometry
/// decodes just that region (at `jpeg2000_reduce`); anything else decodes
/// the block and crops it, so the result is the same either way.
pub fn decompress_with_jpeg2000_reduce(
    data: &[u8],
    compression: Compression,
    expected_len: usize,
    predictor: u16,
    samples_per_pixel: u16,
    bits_per_sample: u16,
    row_width: u32,
    block_height: u32,
    little_endian: bool,
    jpeg_tables: Option<&[u8]>,
    nikon_options: Option<&NikonCompressionOptions>,
    jpeg_color: JpegColor,
    jpeg2000_reduce: u32,
    t4_options: u32,
    window: Option<(u32, u32, u32, u32)>,
) -> Result<Vec<u8>> {
    let bits_per_pixel = samples_per_pixel as u32 * bits_per_sample as u32;
    let window = window.filter(|&w| w != (0, 0, row_width, block_height));
    let mut out = match compression {
        Compression::None => data.to_vec(),
        Compression::Lzw => decompress_lzw(data)?,
        Compression::Deflate => decompress_deflate(data)?,
        Compression::DeflateOld => {
            decompress_deflate_raw(data).or_else(|_| decompress_deflate(data))?
        }
        Compression::PackBits => decompress_packbits(data)?,
        Compression::Jpeg | Compression::JpegNew => {
            // New-style (technote, code 7) and old-style (code 6) JPEG both store
            // the abbreviated quantization/Huffman tables in the JPEGTables tag
            // (347), spliced ahead of each tile/strip's entropy-coded scan. Mirror
            // Java TiffParser.getTile: tile = jpegTable[..len-2] + scan[2..].
            if let Some(tables) = jpeg_tables {
                let combined = merge_jpeg_tables(tables, data);
                decompress_jpeg_color(&combined, jpeg_color)?
            } else {
                decompress_jpeg_color(data, jpeg_color)?
            }
        }
        Compression::Zstd => decompress_zstd(data)?,
        Compression::Jpeg2000 => {
            // A horizontal predictor needs whole rows, and a codestream whose
            // geometry is not the block's is normalized as raw bytes below.
            if let Some((x, y, w, h)) = window.filter(|_| predictor == 1 && jpeg2000_reduce < 32)
            {
                let format = openjp2::Format::detect(data).unwrap_or(openjp2::Format::J2k);
                if let Ok(info) = openjp2::Decoder::new().format(format).inspect(data) {
                    let scale = 1u64 << jpeg2000_reduce;
                    let origin_x = u64::from(info.x0).div_ceil(scale);
                    let origin_y = u64::from(info.y0).div_ceil(scale);
                    let end_x = u64::from(info.x0) + u64::from(info.width);
                    let end_y = u64::from(info.y0) + u64::from(info.height);
                    let width = end_x.div_ceil(scale) - origin_x;
                    let height = end_y.div_ceil(scale) - origin_y;
                    let window_len = (w as usize)
                        .checked_mul(h as usize)
                        .and_then(|v| v.checked_mul(bits_per_pixel as usize / 8));
                    if (width, height) == (u64::from(row_width), u64::from(block_height)) {
                        let region = decompress_jpeg2000_region_with_endianness(
                            data,
                            little_endian,
                            (origin_x + u64::from(x)) as u32,
                            (origin_y + u64::from(y)) as u32,
                            w,
                            h,
                            jpeg2000_reduce,
                        );
                        if let Some(out) = region.ok().filter(|out| Some(out.len()) == window_len) {
                            return Ok(out);
                        }
                    }
                }
            }
            // The reader skips its single-strip 1 GiB valve for windowed
            // JPEG 2000 reads. A window that could not take the region path
            // (9/7 wavelet, other geometry, region error) would decode the
            // whole block here, so apply the valve to the block instead.
            if window.is_some() && expected_len as u64 > 1 << 30 {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "JPEG 2000 block is ~{} MiB and could not be windowed; refusing full-block decode to avoid exhausting memory",
                    expected_len >> 20
                )));
            }
            crate::common::codec::decompress_jpeg2000_with_endianness_and_reduce(
                data,
                little_endian,
                jpeg2000_reduce,
            )?
        }
        Compression::JpegXR => decompress_jpegxr(data)?,
        Compression::Ccitt => {
            if bits_per_pixel != 1 {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "CCITT 1D compression requires 1 bpp, got {bits_per_pixel} bpp"
                )));
            }
            // Compression 2 rows start on byte boundaries (libtiff
            // FAXMODE_BYTEALIGN for COMPRESSION_CCITTRLE).
            return decompress_ccitt_rle(data, row_width, block_height);
        }
        Compression::Group3Fax => {
            return decompress_ccitt_group3(data, row_width, block_height, t4_options);
        }
        Compression::Group4Fax => {
            return decompress_ccitt_group4(data, row_width, block_height);
        }
        Compression::Thunderscan => {
            return decompress_thunderscan(
                data,
                row_width,
                block_height,
                samples_per_pixel,
                bits_per_sample,
            );
        }
        Compression::Nikon => {
            return decompress_nikon_tiff_strip(
                data,
                row_width,
                block_height,
                bits_per_pixel,
                nikon_options,
            );
        }
        Compression::Unknown(c) => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Unknown TIFF compression code {}",
                c
            )))
        }
    };

    match predictor {
        1 => {}
        2 => undo_tiff_horizontal_differencing(
            &mut out,
            row_width as usize,
            samples_per_pixel as usize,
            bits_per_sample,
            little_endian,
        )?,
        // Floating-point predictor (Adobe Photoshop TIFF Technical Note 3).
        // Java TiffCompression.undifference rejects it; GDAL and tifffile
        // write it for float data. Each row stores byte-wise horizontal
        // differences of its samples split into byte planes, most
        // significant first. Rebuild samples in the IFD's byte order.
        3 if bits_per_sample % 8 == 0 && bits_per_sample > 0 => {
            let bytes_per_sample = bits_per_sample as usize / 8;
            let samples = row_width as usize * samples_per_pixel as usize;
            let row_bytes = samples * bytes_per_sample;
            if row_bytes > 0 {
                let mut plain = vec![0u8; row_bytes];
                for row in out.chunks_exact_mut(row_bytes) {
                    for i in samples_per_pixel as usize..row_bytes {
                        row[i] = row[i].wrapping_add(row[i - samples_per_pixel as usize]);
                    }
                    for sample in 0..samples {
                        for byte in 0..bytes_per_sample {
                            let target = if little_endian {
                                bytes_per_sample - 1 - byte
                            } else {
                                byte
                            };
                            plain[sample * bytes_per_sample + target] =
                                row[byte * samples + sample];
                        }
                    }
                    row.copy_from_slice(&plain);
                }
            }
        }
        other => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "TIFF predictor {} not supported",
                other
            )));
        }
    }

    // Clamp to expected output length (strips may be padded)
    if out.len() > expected_len {
        out.truncate(expected_len);
    }

    if let Some((x, y, w, h)) = window {
        // Pad like the callers' block normalization, then keep the window.
        out.resize(expected_len, 0);
        let pixel = bits_per_pixel as usize / 8;
        let row = row_width as usize * pixel;
        let len = w as usize * pixel;
        let mut cropped = Vec::with_capacity(len * h as usize);
        for r in y as usize..(y + h) as usize {
            let start = r * row + x as usize * pixel;
            cropped.extend_from_slice(out.get(start..start + len).ok_or_else(|| {
                BioFormatsError::Format("TIFF block window is outside the decoded block".into())
            })?);
        }
        return Ok(cropped);
    }

    Ok(out)
}

pub(crate) fn merge_jpeg_tables(tables: &[u8], data: &[u8]) -> Vec<u8> {
    if tables.is_empty() {
        return data.to_vec();
    }

    let table_payload = if starts_with_soi(tables) {
        strip_optional_eoi(&tables[2..])
    } else {
        strip_optional_eoi(tables)
    };
    let scan_payload = if starts_with_soi(data) {
        &data[2..]
    } else {
        data
    };
    let mut combined = Vec::with_capacity(2 + table_payload.len() + scan_payload.len());
    combined.extend_from_slice(&[0xff, 0xd8]);
    combined.extend_from_slice(table_payload);
    combined.extend_from_slice(scan_payload);
    combined
}

fn starts_with_soi(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 0xff && data[1] == 0xd8
}

fn strip_optional_eoi(data: &[u8]) -> &[u8] {
    if data.len() >= 2 && data[data.len() - 2] == 0xff && data[data.len() - 1] == 0xd9 {
        &data[..data.len() - 2]
    } else {
        data
    }
}

fn decompress_thunderscan(
    data: &[u8],
    width: u32,
    height: u32,
    samples_per_pixel: u16,
    bits_per_sample: u16,
) -> Result<Vec<u8>> {
    if bits_per_sample != 4 || samples_per_pixel != 1 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "Thunderscan compression requires one 4-bit sample per pixel, got \
             samples_per_pixel={samples_per_pixel}, bits_per_sample={bits_per_sample}"
        )));
    }

    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }

    let row_bytes = width.div_ceil(2);
    let out_len = row_bytes.checked_mul(height).ok_or_else(|| {
        BioFormatsError::InvalidData("Thunderscan output byte count overflows".into())
    })?;
    let mut out = vec![0u8; out_len];
    let mut i = 0usize;

    for row in 0..height {
        let row_start = row * row_bytes;
        let mut pixels = 0usize;
        let mut last_pixel = 0u8;

        while pixels < width {
            if i >= data.len() {
                return Err(BioFormatsError::InvalidData(format!(
                    "Thunderscan data ended before row {row} was complete"
                )));
            }
            let packet = data[i];
            i += 1;

            match packet & 0xc0 {
                0x00 => {
                    let count = (packet & 0x3f) as usize;
                    for _ in 0..count {
                        thunderscan_put_pixel(
                            &mut out[row_start..row_start + row_bytes],
                            width,
                            &mut pixels,
                            last_pixel,
                        )?;
                    }
                }
                0x40 => {
                    for shift in [4, 2, 0] {
                        let delta_code = (packet >> shift) & 0x03;
                        if delta_code != 2 {
                            last_pixel = thunderscan_add_delta(
                                last_pixel,
                                THUNDERSCAN_2BIT_DELTAS[delta_code as usize],
                            );
                            thunderscan_put_pixel(
                                &mut out[row_start..row_start + row_bytes],
                                width,
                                &mut pixels,
                                last_pixel,
                            )?;
                        }
                    }
                }
                0x80 => {
                    for shift in [3, 0] {
                        let delta_code = (packet >> shift) & 0x07;
                        if delta_code != 4 {
                            last_pixel = thunderscan_add_delta(
                                last_pixel,
                                THUNDERSCAN_3BIT_DELTAS[delta_code as usize],
                            );
                            thunderscan_put_pixel(
                                &mut out[row_start..row_start + row_bytes],
                                width,
                                &mut pixels,
                                last_pixel,
                            )?;
                        }
                    }
                }
                0xc0 => {
                    last_pixel = packet & 0x0f;
                    thunderscan_put_pixel(
                        &mut out[row_start..row_start + row_bytes],
                        width,
                        &mut pixels,
                        last_pixel,
                    )?;
                }
                _ => unreachable!(),
            }
        }
    }

    Ok(out)
}

const THUNDERSCAN_2BIT_DELTAS: [i8; 4] = [0, 1, 0, -1];
const THUNDERSCAN_3BIT_DELTAS: [i8; 8] = [0, 1, 2, 3, 0, -3, -2, -1];

fn thunderscan_add_delta(pixel: u8, delta: i8) -> u8 {
    ((pixel as i16 + delta as i16) & 0x0f) as u8
}

fn thunderscan_put_pixel(
    row: &mut [u8],
    width: usize,
    pixels: &mut usize,
    pixel: u8,
) -> Result<()> {
    if *pixels >= width {
        return Ok(());
    }
    let pixel = pixel & 0x0f;
    let byte = *pixels / 2;
    if *pixels & 1 == 0 {
        row[byte] = pixel << 4;
    } else {
        row[byte] |= pixel;
    }
    *pixels += 1;
    Ok(())
}

fn decompress_nikon_tiff_strip(
    data: &[u8],
    width: u32,
    height: u32,
    bpp: u32,
    options: Option<&NikonCompressionOptions>,
) -> Result<Vec<u8>> {
    let Some(options) = options else {
        return decompress_nikon(data, width, height, bpp);
    };

    if bpp != 12 && bpp != 14 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "Nikon NEF compression 34713 decoder is only defined for 12-bit or 14-bit RAW \
             samples; got {bpp} bpp for {width}x{height}"
        )));
    }

    let bits_per_sample = u16::try_from(bpp).map_err(|_| {
        BioFormatsError::UnsupportedFormat(format!(
            "Nikon NEF compression 34713 got unsupported {bpp} bits per pixel"
        ))
    })?;
    decompress_nikon_tiff(data, width, height, bits_per_sample, options)
}

fn undo_tiff_horizontal_differencing(
    data: &mut [u8],
    row_width: usize,
    samples_per_pixel: usize,
    bits_per_sample: u16,
    little_endian: bool,
) -> Result<()> {
    if row_width == 0 || samples_per_pixel == 0 {
        return Ok(());
    }

    // Horizontal differencing (predictor 2) operates on whole-byte samples.
    // Mirrors Java TiffCompression.undifference: each sample is treated as an
    // integer of `bytes_per_sample` bytes (respecting endianness); the previous
    // same-channel sample (one pixel, i.e. `samples_per_pixel` samples, to the
    // left) is added with wrapping overflow and repacked in place.
    let bytes_per_sample = ((bits_per_sample as usize) + 7) / 8;
    if bytes_per_sample == 0 {
        return Ok(());
    }
    if bytes_per_sample > 8 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "TIFF horizontal predictor for {bits_per_sample}-bit samples not supported"
        )));
    }

    // Stride, in samples, between a sample and its left neighbour of the same
    // channel. This is the per-channel horizontal differencing stride.
    let channel_stride = samples_per_pixel;
    let row_stride_bytes = row_width * samples_per_pixel * bytes_per_sample;
    if row_stride_bytes == 0 {
        return Ok(());
    }

    for row in data.chunks_mut(row_stride_bytes) {
        let sample_count = row.len() / bytes_per_sample;
        // Process only whole pixels so the channel stride never reads past the row.
        let usable = sample_count / samples_per_pixel * samples_per_pixel;
        for i in channel_stride..usable {
            let cur = i * bytes_per_sample;
            let prev = (i - channel_stride) * bytes_per_sample;
            add_sample(row, cur, prev, bytes_per_sample, little_endian);
        }
    }
    Ok(())
}

/// Reads the `bytes_per_sample`-wide integers at `cur` and `prev`, adds them
/// with wrapping overflow, and writes the result back at `cur`. Endianness
/// matches the byte order declared by the IFD.
fn add_sample(
    row: &mut [u8],
    cur: usize,
    prev: usize,
    bytes_per_sample: usize,
    little_endian: bool,
) {
    let read = |off: usize| -> u64 {
        let mut buf = [0u8; 8];
        if little_endian {
            buf[..bytes_per_sample].copy_from_slice(&row[off..off + bytes_per_sample]);
            u64::from_le_bytes(buf)
        } else {
            buf[8 - bytes_per_sample..].copy_from_slice(&row[off..off + bytes_per_sample]);
            u64::from_be_bytes(buf)
        }
    };

    let value = read(cur).wrapping_add(read(prev));
    let bytes = if little_endian {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    };
    if little_endian {
        row[cur..cur + bytes_per_sample].copy_from_slice(&bytes[..bytes_per_sample]);
    } else {
        row[cur..cur + bytes_per_sample].copy_from_slice(&bytes[8 - bytes_per_sample..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::error::BioFormatsError;

    fn decompress(
        data: &[u8],
        compression: Compression,
        expected_len: usize,
        predictor: u16,
        samples_per_pixel: u16,
        bits_per_sample: u16,
        row_width: u32,
        block_height: u32,
        little_endian: bool,
        jpeg_tables: Option<&[u8]>,
        nikon_options: Option<&NikonCompressionOptions>,
        jpeg_color: JpegColor,
    ) -> Result<Vec<u8>> {
        decompress_with_jpeg2000_reduce(
            data,
            compression,
            expected_len,
            predictor,
            samples_per_pixel,
            bits_per_sample,
            row_width,
            block_height,
            little_endian,
            jpeg_tables,
            nikon_options,
            jpeg_color,
            0,
            0,
            None,
        )
    }

    fn assert_unsupported(result: Result<Vec<u8>>, expected: &str) {
        match result {
            Err(BioFormatsError::UnsupportedFormat(message)) => {
                assert!(
                    message.contains(expected),
                    "expected unsupported message containing {expected:?}, got {message:?}"
                );
            }
            other => panic!("expected unsupported error, got {other:?}"),
        }
    }

    fn assert_invalid_data(result: Result<Vec<u8>>, expected: &str) {
        match result {
            Err(BioFormatsError::InvalidData(message)) => {
                assert!(
                    message.contains(expected),
                    "expected invalid-data message containing {expected:?}, got {message:?}"
                );
            }
            other => panic!("expected invalid-data error, got {other:?}"),
        }
    }

    fn bits_to_bytes(bits: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut byte = 0u8;
        let mut used = 0usize;
        for bit in bits.bytes().filter(|b| *b == b'0' || *b == b'1') {
            byte = (byte << 1) | (bit - b'0');
            used += 1;
            if used == 8 {
                out.push(byte);
                byte = 0;
                used = 0;
            }
        }
        if used != 0 {
            out.push(byte << (8 - used));
        }
        out
    }

    fn lzw_encode(data: &[u8]) -> Vec<u8> {
        use weezl::{encode::Encoder, BitOrder};

        let mut out = Vec::new();
        let mut encoder = Encoder::with_tiff_size_switch(BitOrder::Msb, 8);
        encoder
            .into_stream(&mut out)
            .encode_all(data)
            .status
            .expect("LZW fixture encode failed");
        out
    }

    #[test]
    fn tiff_horizontal_predictor_16_bit_respects_little_endian_samples() {
        let mut differenced = Vec::new();
        for sample in [0x0100u16, 0x0002, 0x0003] {
            differenced.extend_from_slice(&sample.to_le_bytes());
        }

        let out = decompress(
            &differenced,
            Compression::None,
            differenced.len(),
            2,
            1,
            16,
            3,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("predictor decode failed");

        let expected: Vec<u8> = [0x0100u16, 0x0102, 0x0105]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn tiff_horizontal_predictor_16_bit_respects_big_endian_samples() {
        let mut differenced = Vec::new();
        for sample in [0x0100u16, 0x0002, 0x0003] {
            differenced.extend_from_slice(&sample.to_be_bytes());
        }

        let out = decompress(
            &differenced,
            Compression::None,
            differenced.len(),
            2,
            1,
            16,
            3,
            1,
            false,
            None,
            None,
            JpegColor::Default,
        )
        .expect("predictor decode failed");

        let expected: Vec<u8> = [0x0100u16, 0x0102, 0x0105]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn tiff_horizontal_predictor_accepts_ceil_byte_sample_widths() {
        let differenced = [1u8, 0, 2, 0, 3, 0];

        let out = decompress(
            &differenced,
            Compression::None,
            differenced.len(),
            2,
            1,
            12,
            3,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("12-bit predictor decode failed");

        let expected: Vec<u8> = [1u16, 3, 6]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn lzw_decompression_applies_horizontal_predictor_per_row() {
        let differenced = [5u8, 2, 2, 10, 10, 10];
        let compressed = lzw_encode(&differenced);

        let out = decompress(
            &compressed,
            Compression::Lzw,
            differenced.len(),
            2,
            1,
            8,
            3,
            2,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("LZW predictor decode failed");

        assert_eq!(out, vec![5, 7, 9, 10, 20, 30]);
    }

    #[test]
    fn packbits_handles_nop_literal_and_repeat_runs() {
        let out = decompress(
            &[0x80, 0x02, 1, 2, 3, 0xfe, 9],
            Compression::PackBits,
            6,
            1,
            1,
            8,
            6,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("PackBits decode failed");

        assert_eq!(out, vec![1, 2, 3, 9, 9, 9]);
    }

    #[test]
    fn packbits_reports_truncated_literal_and_repeat_runs() {
        assert_invalid_data(
            decompress(
                &[0x02, 1, 2],
                Compression::PackBits,
                3,
                1,
                1,
                8,
                3,
                1,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "literal run overruns input",
        );
        assert_invalid_data(
            decompress(
                &[0xfe],
                Compression::PackBits,
                3,
                1,
                1,
                8,
                3,
                1,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "repeat run missing byte",
        );
    }

    #[test]
    fn old_style_jpeg_tables_are_accepted_before_tile_stream() {
        use image::{codecs::jpeg::JpegEncoder, ColorType};

        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg)
            .encode(&[12, 34, 56], 1, 1, ColorType::Rgb8.into())
            .expect("JPEG fixture encode failed");
        let comment_table = [0xff, 0xd8, 0xff, 0xfe, 0x00, 0x02, 0xff, 0xd9];

        let out = decompress(
            &jpeg,
            Compression::Jpeg,
            3,
            1,
            3,
            8,
            1,
            1,
            true,
            Some(&comment_table),
            None,
            JpegColor::Default,
        )
        .expect("old-style JPEG tables decode failed");

        assert_eq!(out.len(), 3);
    }

    #[test]
    fn ycbcr_photometric_jpeg_converts_whatever_the_component_ids() {
        use image::{codecs::jpeg::JpegEncoder, ColorType};

        // 4:4:4 stream without JFIF and with component ids 0/1/2: ImageIO
        // alone would emit the raw components, but the TIFF says YCbCr.
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&[200, 50, 100].repeat(64), 8, 8, ColorType::Rgb8.into())
            .unwrap();
        let mut stream = vec![0xff, 0xd8];
        let mut pos = 2;
        loop {
            let marker = jpeg[pos + 1];
            let len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
            let mut segment = jpeg[pos..pos + 2 + len].to_vec();
            if marker == 0xc0 {
                for c in 0..3 {
                    segment[10 + 3 * c] = c as u8;
                }
            }
            if marker == 0xda {
                for c in 0..3 {
                    segment[5 + 2 * c] = c as u8;
                }
                stream.extend_from_slice(&segment);
                stream.extend_from_slice(&jpeg[pos + 2 + len..]);
                break;
            }
            if marker != 0xe0 {
                stream.extend_from_slice(&segment);
            }
            pos += 2 + len;
        }
        let out = decompress(
            &stream,
            Compression::JpegNew,
            192,
            1,
            3,
            8,
            8,
            8,
            true,
            None,
            None,
            JpegColor::YCbCr,
        )
        .unwrap();
        for (got, want) in out[..3].iter().zip([200i32, 50, 100]) {
            assert!((*got as i32 - want).abs() <= 2, "{:?}", &out[..3]);
        }
    }

    #[test]
    fn jpeg_tables_without_soi_are_still_spliced_java_style() {
        let tables = [0xff, 0xdb, 0x00, 0x04, 0x11, 0x22, 0xff, 0xd9];
        let scan = [0xff, 0xd8, 0xff, 0xda, 0x00, 0x02, 0x33, 0xff, 0xd9];

        let merged = merge_jpeg_tables(&tables, &scan);

        assert_eq!(
            merged,
            vec![
                0xff, 0xd8, // synthetic SOI
                0xff, 0xdb, 0x00, 0x04, 0x11, 0x22, // table payload, EOI stripped
                0xff, 0xda, 0x00, 0x02, 0x33, 0xff, 0xd9, // scan payload, SOI stripped
            ]
        );
    }

    #[test]
    fn decompression_allows_short_output_for_caller_validation() {
        let out = decompress(
            &[1, 2],
            Compression::None,
            4,
            1,
            1,
            8,
            4,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("uncompressed decode failed");

        assert_eq!(out, vec![1, 2]);
    }

    #[test]
    fn old_deflate_accepts_raw_deflate_streams() {
        use flate2::write::DeflateEncoder;
        use std::io::Write;

        let pixels = b"raw-deflate-tiff-strip";
        let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(pixels).unwrap();
        let compressed = encoder.finish().unwrap();

        let out = decompress(
            &compressed,
            Compression::DeflateOld,
            pixels.len(),
            1,
            1,
            8,
            pixels.len() as u32,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("old deflate raw stream should decode");

        assert_eq!(out, pixels);
    }

    #[test]
    fn group3_fax_dispatch_decodes_one_dimensional_ccitt() {
        let data = bits_to_bytes(
            "000000000001\
             0111\
             0011\
             1000",
        );

        let out = decompress(
            &data,
            Compression::Group3Fax,
            2,
            1,
            1,
            1,
            10,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("Group 3 fax decode failed");

        assert_eq!(out, vec![0b0011_1110, 0x00]);
    }

    #[test]
    fn ccitt_dispatch_decodes_one_dimensional_modified_huffman() {
        let data = bits_to_bytes(
            "000000000001\
             0111\
             0011\
             1000",
        );

        let out = decompress(
            &data,
            Compression::Ccitt,
            2,
            1,
            1,
            1,
            10,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("CCITT 1D decode failed");

        assert_eq!(out, vec![0b0011_1110, 0x00]);
    }

    #[test]
    fn group4_fax_dispatch_decodes_two_dimensional_ccitt() {
        let data = bits_to_bytes(
            "001\
             0111\
             011\
             1\
             111",
        );

        let out = decompress(
            &data,
            Compression::Group4Fax,
            4,
            1,
            1,
            1,
            10,
            2,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("Group 4 fax decode failed");

        assert_eq!(out, vec![0b0011_1100, 0x00, 0b0011_1100, 0x00]);
    }

    #[test]
    fn floating_point_predictor_3_rebuilds_samples_in_file_byte_order() {
        // Samples 1.0 and 2.0: byte planes 3f 40 | 80 00 | 00 00 | 00 00,
        // then byte-wise horizontal differences.
        let encoded = [0x3f, 0x01, 0x40, 0x80, 0, 0, 0, 0];
        for little_endian in [true, false] {
            let out = decompress(
                &encoded,
                Compression::None,
                8,
                3,
                1,
                32,
                2,
                1,
                little_endian,
                None,
                None,
                JpegColor::Default,
            )
            .unwrap();
            let expected: Vec<u8> = if little_endian {
                [1.0f32.to_le_bytes(), 2.0f32.to_le_bytes()].concat()
            } else {
                [1.0f32.to_be_bytes(), 2.0f32.to_be_bytes()].concat()
            };
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn unsupported_tiff_compressions_return_clear_errors() {
        assert_unsupported(
            decompress(
                &[],
                Compression::Ccitt,
                0,
                1,
                3,
                8,
                17,
                23,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "CCITT 1D compression requires 1 bpp, got 24 bpp",
        );
        assert_unsupported(
            decompress(
                &[],
                Compression::Nikon,
                0,
                1,
                3,
                12,
                17,
                23,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "Nikon NEF compression 34713 requires Nikon maker-note IFD tag 150 metadata",
        );
        assert_unsupported(
            decompress(
                &[1, 2, 3, 4, 5],
                Compression::Nikon,
                0,
                1,
                3,
                12,
                17,
                23,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "compressed strip byte count/maxBytes",
        );
        assert_unsupported(
            decompress(
                &[1, 2, 3, 4, 5],
                Compression::Nikon,
                0,
                1,
                3,
                12,
                17,
                23,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "5 compressed bytes",
        );
    }

    #[test]
    fn thunderscan_decodes_raw_delta_and_run_packets() {
        let out = decompress(
            &[0xc5, 0x54, 0x99, 0x03],
            Compression::Thunderscan,
            4,
            1,
            1,
            4,
            8,
            1,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("Thunderscan decode failed");

        // ThunderScan (libtiff tif_thunder.c) decode of [0xc5, 0x54, 0x99, 0x03]
        // for an 8-pixel, 1-row strip, lastpixel resetting to 0 at row start:
        //   0xc5 -> RAW (code 0xc0): lastpixel = 5                       => [5]
        //   0x54 -> 2-bit deltas (0x40), shifts 4/2/0, table {0,1,0,-1}:
        //           +1 -> 6, +1 -> 7, +0 -> 7                            => [5,6,7,7]
        //   0x99 -> 3-bit deltas (0x80), shifts 3/0, table {0,1,2,3,0,-3,-2,-1}:
        //           +3 -> 10, +1 -> 11                                   => [5,6,7,7,10,11]
        //   0x03 -> RUN (0x00) of 3 x lastpixel(11); clamped to width 8  => [...,11,11]
        // Packed nibbles (high nibble first): 0x56, 0x77, 0xAB, 0xBB.
        assert_eq!(out, vec![0x56, 0x77, 0xAB, 0xBB]);
    }

    #[test]
    fn thunderscan_resets_predictor_each_row() {
        let out = decompress(
            &[0xc5, 0x01, 0x02],
            Compression::Thunderscan,
            2,
            1,
            1,
            4,
            2,
            2,
            true,
            None,
            None,
            JpegColor::Default,
        )
        .expect("Thunderscan decode failed");

        assert_eq!(out, vec![0x55, 0x00]);
    }

    #[test]
    fn thunderscan_rejects_non_four_bit_samples() {
        assert_unsupported(
            decompress(
                &[],
                Compression::Thunderscan,
                0,
                1,
                1,
                8,
                17,
                23,
                true,
                None,
                None,
                JpegColor::Default,
            ),
            "requires one 4-bit sample per pixel",
        );
    }

    #[test]
    fn nikon_dispatch_with_parsed_options_decodes_with_java_eof_padding() {
        let options = NikonCompressionOptions {
            lossless: true,
            v_predictor: [1, 2, 3, 4],
            curve: vec![0, 1, 2, 3],
            split: -1,
        };

        let out = decompress(
            &[1, 2, 3],
            Compression::Nikon,
            0,
            1,
            1,
            12,
            17,
            23,
            true,
            None,
            Some(&options),
            JpegColor::Default,
        )
        .expect("Nikon decoder should mirror Bio-Formats EOF bit padding");
        assert_eq!(out.len(), (17 * 23 * 12usize).div_ceil(8));
    }

    #[test]
    fn nikon_dispatch_rejects_non_raw_sample_depth_before_decoder_boundary() {
        let options = NikonCompressionOptions {
            lossless: true,
            v_predictor: [1, 2, 3, 4],
            curve: vec![0, 1, 2, 3],
            split: -1,
        };

        assert_unsupported(
            decompress(
                &[1, 2, 3],
                Compression::Nikon,
                0,
                1,
                1,
                16,
                17,
                23,
                true,
                None,
                Some(&options),
                JpegColor::Default,
            ),
            "only defined for 12-bit or 14-bit RAW samples",
        );
    }
}
