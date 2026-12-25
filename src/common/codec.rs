use super::error::{BioFormatsError, Result};

/// Decompress LZW-encoded data (TIFF variant — horizontal differencing applied separately).
///
/// Like Java's ome-codecs `LZWCodec`, a stream that ends without an
/// end-of-information code (or is truncated) yields the samples decoded so
/// far; callers pad the strip. Old-style (pre-TIFF 5.0, LSB-first, no early
/// code-width change) streams are recognised as libtiff does: they start with
/// a clear code read LSB-first, so the first byte is 0 and the second is odd.
pub fn decompress_lzw(data: &[u8]) -> Result<Vec<u8>> {
    use weezl::{decode::Decoder, BitOrder};
    let mut decoder = if data.len() >= 2 && data[0] == 0 && data[1] & 1 != 0 {
        Decoder::new(BitOrder::Lsb, 8)
    } else {
        Decoder::with_tiff_size_switch(BitOrder::Msb, 8)
    };
    let mut out = Vec::new();
    decoder
        .into_vec(&mut out)
        .decode(data)
        .status
        .map_err(|e| BioFormatsError::Codec(e.to_string()))?;
    Ok(out)
}

/// Decompress Deflate/Zlib data (TIFF compression 8 = Deflate, 32946 = deflate without header).
pub fn decompress_deflate(data: &[u8]) -> Result<Vec<u8>> {
    use flate2::read::ZlibDecoder;
    use std::io::Read;
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(BioFormatsError::Io)?;
    Ok(out)
}

/// Decompress a bzip2 stream.
///
/// The input is a complete, standard bzip2 stream including the leading "BZh"
/// magic. Note: Java's `OMEXMLReader` strips the first two bytes before feeding
/// the data to Apache Ant's `CBZip2InputStream` (a quirk of that constructor);
/// a standard decoder like this one must NOT strip them.
///
/// Uses the `bzip2` crate with its default pure-Rust `libbz2-rs-sys` backend,
/// which correctly decodes multi-block streams (real pixel planes span many
/// blocks). The pure-Rust `bzip2-rs` crate was tried first but only ever
/// decodes the first block, failing with "huffman bitstream truncated" on
/// anything larger than one block (~900 KB).
pub fn decompress_bzip2(data: &[u8]) -> Result<Vec<u8>> {
    use bzip2::read::BzDecoder;
    use std::io::Read;
    let mut decoder = BzDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(BioFormatsError::Io)?;
    Ok(out)
}

/// Decompress raw Deflate (no zlib header).
pub fn decompress_deflate_raw(data: &[u8]) -> Result<Vec<u8>> {
    use flate2::read::DeflateDecoder;
    use std::io::Read;
    let mut decoder = DeflateDecoder::new(data);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(BioFormatsError::Io)?;
    Ok(out)
}

/// Decompress PackBits run-length encoding (TIFF compression 32773).
pub fn decompress_packbits(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let header = data[i] as i8;
        i += 1;
        if header >= 0 {
            // Copy (header+1) literal bytes
            let count = (header as usize) + 1;
            if i + count > data.len() {
                return Err(BioFormatsError::InvalidData(
                    "PackBits: literal run overruns input".into(),
                ));
            }
            out.extend_from_slice(&data[i..i + count]);
            i += count;
        } else if header != -128 {
            // Repeat next byte (-header+1) times
            let count = (-header as usize) + 1;
            if i >= data.len() {
                return Err(BioFormatsError::InvalidData(
                    "PackBits: repeat run missing byte".into(),
                ));
            }
            let byte = data[i];
            i += 1;
            out.resize(out.len() + count, byte);
        }
        // header == -128: NOP
    }
    Ok(out)
}

pub(crate) struct JpegInfo {
    pub width: u16,
    pub height: u16,
    pub components: u8,
    pub precision: u8,
    sof: u8,
    ycbcr: bool,
}

/// Read the frame layout and apply the ImageIO marker rules without decoding pixels.
pub(crate) fn jpeg_info(data: &[u8]) -> Result<JpegInfo> {
    let data = jpeg_payload(data);
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err(BioFormatsError::Codec("JPEG: missing SOI".into()));
    }
    let (mut jfif, mut adobe_transform, mut first_saved_marker) = (false, None, None);
    let mut frame = None;
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        // Match jdmarker.c next_marker in the entropy decoder below.
        if data[pos] != 0xff || data[pos + 1] == 0xff {
            pos += 1;
            continue;
        }
        let marker = data[pos + 1];
        if matches!(marker, 0x00 | 0x01 | 0xd0..=0xd8) {
            pos += 2;
            continue;
        }
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let length = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if length < 2 {
            break;
        }
        let segment = &data[pos + 4..(pos + 2 + length).min(data.len())];
        // ImageIO saves COM and APPn markers; IS_EXIF tests the first one.
        if matches!(marker, 0xe0..=0xef | 0xfe) && first_saved_marker.is_none() {
            first_saved_marker = Some(marker);
        }
        match marker {
            // libjpeg examine_app0 / examine_app14 minimum lengths.
            0xe0 if segment.len() >= 14 && segment.starts_with(b"JFIF\0") => jfif = true,
            0xee if segment.len() >= 12 && segment.starts_with(b"Adobe") => {
                adobe_transform = Some(segment[11])
            }
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) && segment.len() >= 6 => {
                let descriptors = segment
                    .get(6..6 + 3 * usize::from(segment[5]))
                    .ok_or_else(|| BioFormatsError::Codec("JPEG: truncated frame header".into()))?;
                let components: Vec<_> = descriptors
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|c| (c[0], c[1]))
                    .collect();
                frame = Some((
                    marker,
                    segment[0],
                    components,
                    u16::from_be_bytes([segment[3], segment[4]]),
                    u16::from_be_bytes([segment[1], segment[2]]),
                ));
            }
            _ => {}
        }
        pos += 2 + length;
    }
    let (sof, precision, components, width, height) =
        frame.ok_or_else(|| BioFormatsError::Codec("JPEG: missing frame header".into()))?;
    if width == 0 || height == 0 || components.is_empty() {
        return Err(BioFormatsError::Codec(
            "JPEG: invalid frame dimensions or components".into(),
        ));
    }
    let ids = [0, 1, 2].map(|c| components.get(c).map_or(0, |v| v.0));
    // libjpeg default_decompress_parms: true = JCS_YCbCr.
    let mut ycbcr = if jfif {
        true
    } else if let Some(transform) = adobe_transform {
        transform != 0
    } else {
        ids != *b"RGB"
    };
    // imageioJPEG.c readImageHeader, JCS_YCbCr case.
    if ycbcr {
        if let Some(transform) = adobe_transform {
            ycbcr = transform == 1;
        } else if !jfif && first_saved_marker != Some(0xe1) {
            let sampling = components.first().map_or(0, |c| c.1);
            ycbcr = ids == [1, 2, 3] || components.iter().any(|c| c.1 != sampling);
        }
    }
    Ok(JpegInfo {
        width,
        height,
        components: components.len() as u8,
        precision,
        sof,
        ycbcr: if components.len() == 4 {
            adobe_transform == Some(2)
        } else {
            ycbcr
        },
    })
}

/// Decode JPEG using the ImageIO marker rules for RGB, returning interleaved samples.
pub fn decompress_jpeg(data: &[u8]) -> Result<Vec<u8>> {
    decode_jpeg(data, 1, false)
}

/// TIFF can force YCbCr conversion. VMS can request a reduced DCT block size.
pub(crate) fn decode_jpeg(data: &[u8], scale: usize, force_ycbcr: bool) -> Result<Vec<u8>> {
    let data = jpeg_payload(data);
    let info = jpeg_info(data)?;
    if !matches!(scale, 1 | 2 | 4 | 8) {
        return Err(BioFormatsError::Codec("JPEG: unsupported scale".into()));
    }
    if matches!(info.sof, 0xc0 | 0xc1) {
        // Sequential scans require at least two bits per block.
        let blocks = u64::from(info.width).div_ceil(8) * u64::from(info.height).div_ceil(8);
        if blocks > 4 * data.len() as u64 {
            return Err(BioFormatsError::Codec(format!(
                "JPEG: {}x{} frame cannot be encoded in {} bytes",
                info.width,
                info.height,
                data.len()
            )));
        }
    }
    if scale == 1 {
        if info.sof == 0xc3 {
            return decompress_lossless_jpeg(data);
        }
        if info.precision == 12 && matches!(info.sof, 0xc0 | 0xc1) {
            return decompress_jpeg_12bit(data);
        }
    }
    let ycbcr = info.ycbcr || (force_ycbcr && info.components == 3);
    if let Some(out) = decompress_jpeg_libjpeg(data, ycbcr, scale) {
        return Ok(out);
    }
    if scale == 1 {
        if let Some(out) = try_decompress_jpeg_zune(data, ycbcr) {
            return Ok(out);
        }
    }
    Err(BioFormatsError::Codec(format!(
        "JPEG: unsupported or invalid {:02x} frame ({} bits, {} components, scale 1/{scale})",
        info.sof, info.precision, info.components
    )))
}

pub(crate) fn jpeg_payload(data: &[u8]) -> &[u8] {
    data.windows(2)
        .position(|pair| pair == [0xff, 0xd8])
        .map(|start| &data[start..])
        .unwrap_or(data)
}

/// Decode an 8-bit Huffman JPEG (sequential SOF0/SOF1 or progressive SOF2)
/// with one, three or four components. Java uses ImageIO and the libjpeg 6b it
/// bundles, with `imageioJPEG.c`'s defaults (`JDCT_ISLOW`,
/// `do_fancy_upsampling`). Adapter for that library call; it follows jdhuff.c
/// `decode_mcu`, jdphuff.c, jidctint.c `jpeg_idct_islow`, jdsample.c and
/// jdcolor.c so that grayscale and RGB samples match libjpeg. `ycbcr_to_rgb` selects JCS_YCbCr →
/// JCS_RGB (`ycc_rgb_convert`) for three components, else the components are
/// copied out (`null_convert`). Returns `None` for anything else (arithmetic,
/// lossless, 12-bit, other component counts, fractional sampling, bad tables
/// or progression) so the caller can try zune-jpeg.
fn decompress_jpeg_libjpeg(data: &[u8], ycbcr_to_rgb: bool, scale: usize) -> Option<Vec<u8>> {
    let side = 8 / scale;
    // jutils.c jpeg_natural_order, with the 16 extra entries that keep a
    // corrupt run from indexing past the block.
    const NATURAL: [usize; 80] = [
        0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
        20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
        58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63, 63, 63, 63, 63, 63, 63, 63,
        63, 63, 63, 63, 63, 63, 63, 63, 63,
    ];
    // jdhuff.c d_derived_tbl: maxcode/valoffset per length, HUFF_LOOKAHEAD
    // bits of lookahead ((length << 8) | symbol, 0 = longer code).
    struct Huff {
        maxcode: [i32; 18],
        valoffset: [i32; 17],
        huffval: [u8; 256],
        look: [u16; 512],
    }
    // jdhuff.c bitread state; `real` counts the bits that came from the
    // data, the rest of `bits` are the zeros libjpeg inserts at a marker.
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        acc: u64,
        bits: u32,
        real: u32,
        unread_marker: Option<u8>,
        // Where the 0xFF of `unread_marker` starts.
        marker_pos: usize,
        insufficient: bool,
    }
    impl Bits<'_> {
        // jpeg_fill_bit_buffer
        #[inline(never)]
        fn fill(&mut self) {
            while self.bits <= 56 {
                let mut byte = 0u8;
                let mut real = false;
                if self.unread_marker.is_none() {
                    match self.data.get(self.pos) {
                        // The ImageIO source inserts EOI at the end of data.
                        None => {
                            self.unread_marker = Some(0xd9);
                            self.marker_pos = self.data.len();
                        }
                        Some(&c) => {
                            self.pos += 1;
                            byte = c;
                            real = true;
                            if c == 0xff {
                                let start = self.pos - 1;
                                let mut c = 0xff;
                                while c == 0xff {
                                    c = self.data.get(self.pos).copied().unwrap_or(0xd9);
                                    self.pos += 1;
                                }
                                if c != 0 {
                                    self.pos = self.pos.min(self.data.len());
                                    self.marker_pos = start;
                                    self.unread_marker = Some(c);
                                    byte = 0;
                                    real = false;
                                }
                            }
                        }
                    }
                }
                self.acc |= (byte as u64) << (56 - self.bits);
                self.bits += 8;
                if real {
                    self.real = self.bits;
                }
            }
        }
        #[inline(always)]
        fn consume(&mut self, n: u32) {
            if n > self.real {
                // JWRN_HIT_MARKER: the rest of the segment decodes as zeros.
                self.insufficient = true;
                self.real = 0;
            } else {
                self.real -= n;
            }
            self.acc <<= n;
            self.bits -= n;
        }
        // GET_BITS
        #[inline(always)]
        fn get(&mut self, n: u32) -> i32 {
            if n == 0 {
                return 0;
            }
            if self.bits < n {
                self.fill();
            }
            let value = (self.acc >> (64 - n)) as i32;
            self.consume(n);
            value
        }
        // HUFF_DECODE / jpeg_huff_decode
        #[inline(always)]
        fn decode(&mut self, table: &Huff) -> u8 {
            if self.bits < 17 {
                self.fill();
            }
            let look = table.look[(self.acc >> 55) as usize];
            if look != 0 {
                self.consume((look >> 8) as u32);
                return look as u8;
            }
            let mut l = 10usize;
            let mut code = (self.acc >> (64 - l)) as i32;
            while code > table.maxcode[l] {
                l += 1;
                code = (self.acc >> (64 - l)) as i32;
            }
            self.consume(l as u32);
            if l > 16 {
                // JWRN_HUFF_BAD_CODE: "fake a zero as the safest result".
                return 0;
            }
            table.huffval[((code + table.valoffset[l]) & 0xff) as usize]
        }
    }
    // HUFF_EXTEND
    let extend = |x: i32, s: u32| {
        if x < 1 << (s - 1) {
            x + ((-1) << s) + 1
        } else {
            x
        }
    };
    struct Component {
        id: u8,
        h: usize,
        v: usize,
        tq: usize,
        quant: Option<[i32; 64]>,
        // Samples in whole MCUs, `stride` wide.
        plane: Vec<u8>,
        stride: usize,
        width_in_blocks: usize,
        height_in_blocks: usize,
        downsampled_width: usize,
        downsampled_height: usize,
    }
    let mut quant: [Option<[i32; 64]>; 4] = [None; 4];
    let mut dc_tables: [Option<Box<Huff>>; 4] = Default::default();
    let mut ac_tables: [Option<Box<Huff>>; 4] = Default::default();
    let mut components: Vec<Component> = Vec::new();
    let (mut width, mut height, mut h_max, mut v_max) = (0usize, 0usize, 1usize, 1usize);
    let (mut mcus_x, mut mcus_y) = (0usize, 0usize);
    let mut restart_interval = 0usize;
    let mut scans = 0usize;
    // SOF2: jdphuff.c decodes into whole-image coefficient buffers
    // (jdcoefct.c, pre-zeroed) that are transformed after the last scan.
    let mut progressive = false;
    let mut coefficients: Vec<Vec<[i16; 64]>> = Vec::new();
    let mut pos = 2usize;
    if data.get(..2) != Some(&[0xff, 0xd8]) {
        return None;
    }
    loop {
        // jdmarker.c next_marker: skip garbage and fill bytes.
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else { break };
        pos += 1;
        match marker {
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            0xd9 => break,
            _ => {}
        }
        let length = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
        let segment = data.get(pos + 2..pos + length.max(2))?;
        pos += length.max(2);
        match marker {
            // get_dqt: stored in natural order.
            0xdb => {
                let mut s = segment;
                while !s.is_empty() {
                    let (wide, id) = (s[0] >> 4 != 0, (s[0] & 15) as usize);
                    let size = if wide { 128 } else { 64 };
                    let values = s.get(1..1 + size)?;
                    let mut table = [0i32; 64];
                    for k in 0..64 {
                        table[NATURAL[k]] = if wide {
                            u16::from_be_bytes([values[2 * k], values[2 * k + 1]]) as i32
                        } else {
                            values[k] as i32
                        };
                    }
                    *quant.get_mut(id)? = Some(table);
                    s = &s[1 + size..];
                }
            }
            // get_dht + jpeg_make_d_derived_tbl
            0xc4 => {
                let mut s = segment;
                while !s.is_empty() {
                    let (class, id) = (s[0] >> 4, (s[0] & 15) as usize);
                    let counts = s.get(1..17)?;
                    let total: usize = counts.iter().map(|&n| n as usize).sum();
                    if total > 256 || class > 1 || id > 3 {
                        return None;
                    }
                    let values = s.get(17..17 + total)?;
                    let mut table = Box::new(Huff {
                        maxcode: [-1; 18],
                        valoffset: [0; 17],
                        huffval: [0; 256],
                        look: [0; 512],
                    });
                    table.huffval[..total].copy_from_slice(values);
                    let (mut code, mut p) = (0i32, 0i32);
                    for l in 1..=16usize {
                        let n = counts[l - 1] as i32;
                        if n > 0 {
                            table.valoffset[l] = p - code;
                            for _ in 0..n {
                                if l <= 9 {
                                    let shift = 9 - l;
                                    let entry = ((l as u16) << 8) | values[p as usize] as u16;
                                    for low in 0..1usize << shift {
                                        table.look[((code as usize) << shift) | low] = entry;
                                    }
                                }
                                code += 1;
                                p += 1;
                            }
                            table.maxcode[l] = code - 1;
                        }
                        // JERR_BAD_HUFF_TABLE
                        if code >= 1 << l {
                            return None;
                        }
                        code <<= 1;
                    }
                    table.maxcode[17] = 0xfffff;
                    // DC symbols above 15 are JERR_BAD_HUFF_TABLE.
                    if class == 0 {
                        if values.iter().any(|&v| v > 15) {
                            return None;
                        }
                        dc_tables[id] = Some(table);
                    } else {
                        ac_tables[id] = Some(table);
                    }
                    s = &s[17 + total..];
                }
            }
            0xc0..=0xc2 => {
                if segment.len() < 6 || segment[0] != 8 || !components.is_empty() {
                    return None;
                }
                progressive = marker == 0xc2;
                height = u16::from_be_bytes([segment[1], segment[2]]) as usize;
                width = u16::from_be_bytes([segment[3], segment[4]]) as usize;
                let count = segment[5] as usize;
                if width == 0 || height == 0 || !matches!(count, 1 | 3 | 4) {
                    return None;
                }
                for c in 0..count {
                    let spec = segment.get(6 + 3 * c..9 + 3 * c)?;
                    let (h, v) = ((spec[1] >> 4) as usize, (spec[1] & 15) as usize);
                    if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                        return None;
                    }
                    components.push(Component {
                        id: spec[0],
                        h,
                        v,
                        tq: (spec[2] & 3) as usize,
                        quant: None,
                        plane: Vec::new(),
                        stride: 0,
                        width_in_blocks: 0,
                        height_in_blocks: 0,
                        downsampled_width: 0,
                        downsampled_height: 0,
                    });
                }
                h_max = components.iter().map(|c| c.h).max()?;
                v_max = components.iter().map(|c| c.v).max()?;
                // jdsample.c: JERR_FRACT_SAMPLE_NOTIMPL.
                if components
                    .iter()
                    .any(|c| h_max % c.h != 0 || v_max % c.v != 0)
                {
                    return None;
                }
                mcus_x = width.div_ceil(8 * h_max);
                mcus_y = height.div_ceil(8 * v_max);
                // Sequential Huffman scans spend at least two bits per block;
                // progressive EOB runs can cover thousands of blocks.
                let blocks: usize = components.iter().map(|c| mcus_x * c.h * mcus_y * c.v).sum();
                if blocks
                    > data
                        .len()
                        .saturating_mul(if progressive { 1024 } else { 4 })
                {
                    return None;
                }
                for c in components.iter_mut() {
                    // jdinput.c initial_setup
                    c.downsampled_width = (width * c.h).div_ceil(h_max * scale);
                    c.downsampled_height = (height * c.v).div_ceil(v_max * scale);
                    c.width_in_blocks = (width * c.h).div_ceil(8 * h_max);
                    c.height_in_blocks = (height * c.v).div_ceil(8 * v_max);
                    c.stride = mcus_x * c.h * side;
                    c.plane = vec![0u8; c.stride.checked_mul(mcus_y * c.v * side)?];
                    if progressive {
                        coefficients.push(vec![[0i16; 64]; mcus_x * c.h * mcus_y * c.v]);
                    }
                }
            }
            // Lossless, arithmetic, hierarchical: not handled here.
            0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return None,
            0xdd if segment.len() >= 2 => {
                restart_interval = u16::from_be_bytes([segment[0], segment[1]]) as usize;
            }
            0xda => {
                if components.is_empty() {
                    return None;
                }
                let count = *segment.first()? as usize;
                // get_sos: spectral selection and successive approximation.
                let params = segment.get(1 + 2 * count..4 + 2 * count)?;
                let (ss, se) = (params[0] as usize, params[1] as usize);
                let (ah, al) = ((params[2] >> 4) as u32, (params[2] & 15) as u32);
                if progressive {
                    // jdphuff.c start_pass_phuff: JERR_BAD_PROGRESSION.
                    let bad = if ss == 0 {
                        se != 0
                    } else {
                        se < ss || se > 63 || count != 1
                    };
                    if bad || (ah != 0 && al != ah - 1) || al > 13 {
                        return None;
                    }
                }
                // Tables each scan's decoder needs (JERR_NO_HUFF_TABLE).
                let (needs_dc, needs_ac) = if progressive {
                    (ss == 0 && ah == 0, ss != 0)
                } else {
                    (true, true)
                };
                let mut members: Vec<(usize, usize, usize)> = Vec::new();
                for i in 0..count {
                    let spec = segment.get(1 + 2 * i..3 + 2 * i)?;
                    let ci = components.iter().position(|c| c.id == spec[0])?;
                    let (td, ta) = ((spec[1] >> 4) as usize, (spec[1] & 15) as usize);
                    if td > 3 || ta > 3 {
                        return None;
                    }
                    if (needs_dc && dc_tables[td].is_none())
                        || (needs_ac && ac_tables[ta].is_none())
                    {
                        return None;
                    }
                    // jdinput.c latch_quant_tables
                    if components[ci].quant.is_none() {
                        components[ci].quant = Some(quant[components[ci].tq]?);
                    }
                    members.push((ci, td, ta));
                }
                if members.is_empty() || members.len() > 4 {
                    return None;
                }
                // Each scan's entropy data starts after its header.
                let mut reader = Bits {
                    data,
                    pos,
                    acc: 0,
                    bits: 0,
                    real: 0,
                    unread_marker: None,
                    marker_pos: 0,
                    insufficient: false,
                };
                // jdinput.c per_scan_setup: one block per MCU when
                // non-interleaved, else every component's h x v blocks.
                let interleaved = members.len() > 1;
                let (scan_mcus_x, scan_mcus_y) = if interleaved {
                    (mcus_x, mcus_y)
                } else {
                    let c = &components[members[0].0];
                    (c.width_in_blocks, c.height_in_blocks)
                };
                let mut last_dc = [0i32; 4];
                let mut eobrun = 0u32;
                let mut restarts_to_go = restart_interval;
                let mut next_restart = 0u8;
                let mut block = [0i16; 64];
                for mcu_y in 0..scan_mcus_y {
                    for mcu_x in 0..scan_mcus_x {
                        if restart_interval > 0 {
                            if restarts_to_go == 0 {
                                // process_restart: discard the buffered bits,
                                // read_restart_marker / jpeg_resync_to_restart.
                                reader.acc = 0;
                                reader.bits = 0;
                                reader.real = 0;
                                loop {
                                    let marker = match reader.unread_marker.take() {
                                        Some(m) => m,
                                        // next_marker
                                        None => {
                                            let mut p = reader.pos;
                                            let marker = loop {
                                                while p < data.len() && data[p] != 0xff {
                                                    p += 1;
                                                }
                                                reader.marker_pos = p;
                                                while p < data.len() && data[p] == 0xff {
                                                    p += 1;
                                                }
                                                match data.get(p) {
                                                    None => break 0xd9,
                                                    Some(0) => p += 1,
                                                    Some(&m) => {
                                                        p += 1;
                                                        break m;
                                                    }
                                                }
                                            };
                                            reader.pos = p.min(data.len());
                                            marker
                                        }
                                    };
                                    let desired = next_restart;
                                    let rst = |n: u8| 0xd0 + (n & 7);
                                    let action = if marker < 0xc0 {
                                        2
                                    } else if !(0xd0..=0xd7).contains(&marker) {
                                        3
                                    } else if marker == rst(desired.wrapping_add(1))
                                        || marker == rst(desired.wrapping_add(2))
                                    {
                                        3
                                    } else if marker == rst(desired.wrapping_sub(1))
                                        || marker == rst(desired.wrapping_sub(2))
                                    {
                                        2
                                    } else {
                                        1
                                    };
                                    match action {
                                        // Discard the marker and go on.
                                        1 => break,
                                        // Scan ahead to the next marker.
                                        2 => continue,
                                        // Leave the marker for later.
                                        _ => {
                                            reader.unread_marker = Some(marker);
                                            break;
                                        }
                                    }
                                }
                                next_restart = (next_restart + 1) & 7;
                                last_dc = [0; 4];
                                eobrun = 0;
                                restarts_to_go = restart_interval;
                                if reader.unread_marker.is_none() {
                                    reader.insufficient = false;
                                }
                            }
                            restarts_to_go -= 1;
                        }
                        for (slot, &(ci, td, ta)) in members.iter().enumerate() {
                            let (h, v) = if interleaved {
                                (components[ci].h, components[ci].v)
                            } else {
                                (1, 1)
                            };
                            for by in 0..v {
                                for bx in 0..h {
                                    let (bcol, brow) = if interleaved {
                                        (mcu_x * h + bx, mcu_y * v + by)
                                    } else {
                                        (mcu_x, mcu_y)
                                    };
                                    if progressive {
                                        let index = brow * mcus_x * components[ci].h + bcol;
                                        let block = coefficients[ci].get_mut(index)?;
                                        if reader.insufficient {
                                            continue;
                                        }
                                        if ss == 0 && ah == 0 {
                                            // decode_mcu_DC_first
                                            let dc = dc_tables[td].as_deref()?;
                                            let s = reader.decode(dc) as u32;
                                            let diff = if s != 0 {
                                                let r = reader.get(s);
                                                extend(r, s)
                                            } else {
                                                0
                                            };
                                            last_dc[slot] = last_dc[slot].wrapping_add(diff);
                                            block[0] = last_dc[slot].wrapping_shl(al) as i16;
                                        } else if ss == 0 {
                                            // decode_mcu_DC_refine
                                            if reader.get(1) != 0 {
                                                block[0] |= 1 << al;
                                            }
                                        } else if ah == 0 {
                                            // decode_mcu_AC_first
                                            let ac = ac_tables[ta].as_deref()?;
                                            if eobrun > 0 {
                                                eobrun -= 1;
                                                continue;
                                            }
                                            let mut k = ss;
                                            while k <= se {
                                                let rs = reader.decode(ac);
                                                let (r, s) = ((rs >> 4) as usize, (rs & 15) as u32);
                                                if s != 0 {
                                                    k += r;
                                                    let value = reader.get(s);
                                                    block[NATURAL[k]] =
                                                        extend(value, s).wrapping_shl(al) as i16;
                                                } else if r == 15 {
                                                    k += 15;
                                                } else {
                                                    eobrun = 1 << r;
                                                    if r != 0 {
                                                        eobrun += reader.get(r as u32) as u32;
                                                    }
                                                    eobrun -= 1;
                                                    break;
                                                }
                                                k += 1;
                                            }
                                        } else {
                                            // decode_mcu_AC_refine
                                            let ac = ac_tables[ta].as_deref()?;
                                            let p1 = 1i16 << al;
                                            let m1 = (-1i16) << al;
                                            let mut k = ss;
                                            if eobrun == 0 {
                                                while k <= se {
                                                    let rs = reader.decode(ac);
                                                    let mut r = (rs >> 4) as i32;
                                                    let mut s = (rs & 15) as i16;
                                                    if s != 0 {
                                                        // s != 1 is JWRN_HUFF_BAD_CODE only.
                                                        s = if reader.get(1) != 0 {
                                                            p1
                                                        } else {
                                                            m1
                                                        };
                                                    } else if r != 15 {
                                                        eobrun = 1 << r;
                                                        if r != 0 {
                                                            eobrun += reader.get(r as u32) as u32;
                                                        }
                                                        break;
                                                    }
                                                    // Advance over already-nonzero coefs and r
                                                    // still-zero coefs, appending correction bits
                                                    // to the nonzeroes.
                                                    loop {
                                                        let coef = &mut block[NATURAL[k]];
                                                        if *coef != 0 {
                                                            if reader.get(1) != 0 && *coef & p1 == 0
                                                            {
                                                                *coef = coef.wrapping_add(
                                                                    if *coef >= 0 {
                                                                        p1
                                                                    } else {
                                                                        m1
                                                                    },
                                                                );
                                                            }
                                                        } else {
                                                            r -= 1;
                                                            if r < 0 {
                                                                break;
                                                            }
                                                        }
                                                        k += 1;
                                                        if k > se {
                                                            break;
                                                        }
                                                    }
                                                    if s != 0 {
                                                        block[NATURAL[k]] = s;
                                                    }
                                                    k += 1;
                                                }
                                            }
                                            if eobrun > 0 {
                                                // Scan any remaining coefficient positions
                                                // after the end-of-band.
                                                while k <= se {
                                                    let coef = &mut block[NATURAL[k]];
                                                    if *coef != 0
                                                        && reader.get(1) != 0
                                                        && *coef & p1 == 0
                                                    {
                                                        *coef = coef.wrapping_add(if *coef >= 0 {
                                                            p1
                                                        } else {
                                                            m1
                                                        });
                                                    }
                                                    k += 1;
                                                }
                                                eobrun -= 1;
                                            }
                                        }
                                        continue;
                                    }
                                    let dc = dc_tables[td].as_deref()?;
                                    let ac = ac_tables[ta].as_deref()?;
                                    block.fill(0);
                                    // decode_mcu leaves the MCU zero once the
                                    // data has run out.
                                    if !reader.insufficient {
                                        let s = reader.decode(dc) as u32;
                                        let diff = if s != 0 {
                                            let r = reader.get(s);
                                            extend(r, s)
                                        } else {
                                            0
                                        };
                                        last_dc[slot] = last_dc[slot].wrapping_add(diff);
                                        block[0] = last_dc[slot] as i16;
                                        let mut k = 1usize;
                                        while k < 64 {
                                            let rs = reader.decode(ac);
                                            let (r, s) = ((rs >> 4) as usize, (rs & 15) as u32);
                                            if s != 0 {
                                                k += r;
                                                let value = reader.get(s);
                                                block[NATURAL[k]] = extend(value, s) as i16;
                                            } else {
                                                if r != 15 {
                                                    break;
                                                }
                                                k += 15;
                                            }
                                            k += 1;
                                        }
                                    }
                                    let component = &mut components[ci];
                                    let q = component.quant.as_ref()?;
                                    let stride = component.stride;
                                    let offset = (brow * stride + bcol) * side;
                                    let out = component.plane.get_mut(offset..)?;
                                    jpeg_idct(&block, q, out, stride, side);
                                }
                            }
                        }
                    }
                }
                scans += 1;
                // Resume the marker loop at the marker that ended the data.
                pos = if reader.unread_marker.is_some() {
                    reader.marker_pos
                } else {
                    reader.pos
                };
            }
            _ => {}
        }
    }
    if scans == 0 || components.is_empty() {
        return None;
    }
    // jdcoefct.c decompress_data: transform the final coefficients.
    for (component, blocks) in components.iter_mut().zip(&coefficients) {
        let q = component.quant.as_ref()?;
        let (stride, blocks_per_row) = (component.stride, mcus_x * component.h);
        for (index, block) in blocks.iter().enumerate() {
            let offset = (index / blocks_per_row * stride + index % blocks_per_row) * side;
            jpeg_idct(block, q, &mut component.plane[offset..], stride, side);
        }
    }
    // jdcolor.c build_ycc_rgb_table constants
    const SCALEBITS: i32 = 16;
    const ONE_HALF: i32 = 1 << (SCALEBITS - 1);
    let fix = |x: f64| (x * (1i64 << SCALEBITS) as f64 + 0.5) as i32;
    let (cr_r, cb_b) = (fix(1.40200), fix(1.77200));
    let (cr_g, cb_g) = (fix(0.71414), fix(0.34414));
    let count = components.len();
    let (width, height) = (width.div_ceil(scale), height.div_ceil(scale));
    let mut out = vec![0u8; width.checked_mul(height)?.checked_mul(count)?];
    // jdsample.c sep_upsample, one output row at a time, into `wide`.
    let mut wide: Vec<Vec<u8>> = components
        .iter()
        .map(|c| vec![0u8; (2 * c.downsampled_width).max(width)])
        .collect();
    let mut colsums = vec![0u32; components.iter().map(|c| c.downsampled_width).max()?];
    for y in 0..height {
        for (c, wide) in components.iter().zip(wide.iter_mut()) {
            let (hs, vs) = (h_max / c.h, v_max / c.v);
            let (dw, dh) = (c.downsampled_width, c.downsampled_height);
            let fancy = dw > 2;
            let row = |y: usize| &c.plane[y * c.stride..(y + 1) * c.stride];
            if hs == 1 && vs == 1 {
                // fullsize_upsample: read from the plane below.
            } else if hs == 2 && vs == 1 && fancy {
                // h2v1_fancy_upsample
                let input = &row(y)[..dw];
                wide[0] = input[0];
                wide[1] = ((input[0] as u32 * 3 + input[1] as u32 + 2) >> 2) as u8;
                for (pair, w) in wide[2..2 * dw - 2]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(input.windows(3))
                {
                    let value = w[1] as u32 * 3;
                    pair[0] = ((value + w[0] as u32 + 1) >> 2) as u8;
                    pair[1] = ((value + w[2] as u32 + 2) >> 2) as u8;
                }
                let value = input[dw - 1] as u32;
                wide[2 * dw - 2] = ((value * 3 + input[dw - 2] as u32 + 1) >> 2) as u8;
                wide[2 * dw - 1] = value as u8;
            } else if hs == 2 && vs == 2 && fancy {
                // h2v2_fancy_upsample; jdmainct.c replicates the first and
                // last sample rows as the context above and below the image.
                let inrow = y / 2;
                let input0 = &row(inrow)[..dw];
                let input1 = if y % 2 == 0 {
                    &row(inrow.saturating_sub(1))[..dw]
                } else {
                    &row((inrow + 1).min(dh - 1))[..dw]
                };
                for ((sum, &a), &b) in colsums.iter_mut().zip(input0).zip(input1) {
                    *sum = a as u32 * 3 + b as u32;
                }
                let sums = &colsums[..dw];
                wide[0] = ((sums[0] * 4 + 8) >> 4) as u8;
                wide[1] = ((sums[0] * 3 + sums[1] + 7) >> 4) as u8;
                // lastcolsum, thiscolsum, nextcolsum
                for (pair, w) in wide[2..2 * dw - 2]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(sums.windows(3))
                {
                    pair[0] = ((w[1] * 3 + w[0] + 8) >> 4) as u8;
                    pair[1] = ((w[1] * 3 + w[2] + 7) >> 4) as u8;
                }
                wide[2 * dw - 2] = ((sums[dw - 1] * 3 + sums[dw - 2] + 8) >> 4) as u8;
                wide[2 * dw - 1] = ((sums[dw - 1] * 4 + 7) >> 4) as u8;
            } else {
                // h2v1_upsample, h2v2_upsample, int_upsample: replication.
                for (chunk, &value) in wide[..width].chunks_mut(hs).zip(row(y / vs)) {
                    chunk.fill(value);
                }
            }
        }
        let mut rows: [&[u8]; 4] = [&[]; 4];
        for ((slot, c), wide) in rows.iter_mut().zip(&components).zip(&wide) {
            *slot = if c.h == h_max && c.v == v_max {
                &c.plane[y * c.stride..y * c.stride + width]
            } else {
                &wide[..width]
            };
        }
        let target = &mut out[y * width * count..(y + 1) * width * count];
        if count == 1 {
            target.copy_from_slice(rows[0]);
        } else if count == 4 {
            // Adobe CMYK stores inverted ink values. YCCK encodes the
            // first three ink values through the YCbCr transform.
            for (x, pixel) in target.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if ycbcr_to_rgb {
                    let y = i32::from(rows[0][x]);
                    let cb = i32::from(rows[1][x]) - 128;
                    let cr = i32::from(rows[2][x]) - 128;
                    for (dst, delta) in
                        pixel
                            .iter_mut()
                            .zip([cr_r * cr, -cb_g * cb - cr_g * cr, cb_b * cb])
                    {
                        *dst = (y + ((delta + ONE_HALF) >> SCALEBITS)).clamp(0, 255) as u8;
                    }
                } else {
                    for i in 0..3 {
                        pixel[i] = 255 - rows[i][x];
                    }
                }
                pixel[3] = 255 - rows[3][x];
            }
        } else if ycbcr_to_rgb {
            // jdcolor.c ycc_rgb_convert; the table entries are computed
            // in place (same integers) so that the loop vectorises.
            for (((pixel, &y), &cb), &cr) in target
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(rows[0])
                .zip(rows[1])
                .zip(rows[2])
            {
                let (y, cb, cr) = (y as i32, cb as i32 - 128, cr as i32 - 128);
                // Cr_r_tab, Cb_g_tab + Cr_g_tab, Cb_b_tab
                let r = (cr_r * cr + ONE_HALF) >> SCALEBITS;
                let g = (-cb_g * cb + ONE_HALF + -cr_g * cr) >> SCALEBITS;
                let b = (cb_b * cb + ONE_HALF) >> SCALEBITS;
                pixel[0] = (y + r).clamp(0, 255) as u8;
                pixel[1] = (y + g).clamp(0, 255) as u8;
                pixel[2] = (y + b).clamp(0, 255) as u8;
            }
        } else {
            // null_convert
            for (((pixel, &a), &b), &c) in target
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(rows[0])
                .zip(rows[1])
                .zip(rows[2])
            {
                pixel[0] = a;
                pixel[1] = b;
                pixel[2] = c;
            }
        }
    }
    Some(out)
}

/// VMS pyramid levels use the low-frequency corner of each quantized
/// block. Retain the former decoder's 12-bit fixed-point rounding for 4x4,
/// rounded 2x2 transform and truncated DC average for 1x1.
fn jpeg_idct(block: &[i16; 64], q: &[i32; 64], out: &mut [u8], stride: usize, side: usize) {
    if side == 8 {
        return jpeg_idct_islow(block, q, out, stride);
    }
    let coefficient = |i: usize| i64::from(block[i]) * i64::from(q[i]);
    if side == 1 {
        out[0] = ((coefficient(0) + 1024) / 8).clamp(0, 255) as u8;
        return;
    }
    if side == 2 {
        for y in 0..2 {
            let sign = if y == 0 { 1 } else { -1 };
            let dc = coefficient(0) + sign * coefficient(8);
            let ac = coefficient(1) + sign * coefficient(9);
            out[y * stride] = (128 + ((dc + ac + 4) >> 3)).clamp(0, 255) as u8;
            out[y * stride + 1] = (128 + ((dc - ac + 4) >> 3)).clamp(0, 255) as u8;
        }
        return;
    }
    // Separable 4-point inverse DCT, scaled by 4096. Columns keep two
    // fractional bits. The final shift also divides by the JPEG factor 8.
    let transform = |[a, b, c, d]: [i64; 4], column: bool| {
        let even = (a + c) * 4096;
        let odd = (a - c) * 4096;
        let outer = 5352 * b + 2217 * d;
        let inner = 2217 * b - 5350 * d;
        // Round the column's odd terms before subtraction. At half
        // steps, rounding the negated term would add one to the result.
        let round = |v| if column { (v + 512) >> 10 } else { v };
        let (even, odd) = (round(even), round(odd));
        let (outer, inner) = (round(outer), round(inner));
        [even + outer, odd + inner, odd - inner, even - outer]
    };
    let mut tmp = [[0i64; 4]; 4];
    for x in 0..4 {
        let column = transform(std::array::from_fn(|y| coefficient(y * 8 + x)), true);
        for y in 0..4 {
            tmp[y][x] = column[y];
        }
    }
    for (y, row) in tmp.into_iter().enumerate() {
        for (x, sample) in transform(row, false).into_iter().enumerate() {
            out[y * stride + x] = (128 + ((sample + 65536) >> 17)).clamp(0, 255) as u8;
        }
    }
}

/// jidctint.c `jpeg_idct_islow` (8-bit samples: CONST_BITS 13, PASS1_BITS 2),
/// including its zero-AC shortcuts and `range_limit[x & RANGE_MASK]` clamp.
fn jpeg_idct_islow(coef: &[i16; 64], quant: &[i32; 64], out: &mut [u8], stride: usize) {
    const CONST_BITS: i32 = 13;
    const PASS1_BITS: i32 = 2;
    const FIX_0_298631336: i32 = 2446;
    const FIX_0_390180644: i32 = 3196;
    const FIX_0_541196100: i32 = 4433;
    const FIX_0_765366865: i32 = 6270;
    const FIX_0_899976223: i32 = 7373;
    const FIX_1_175875602: i32 = 9633;
    const FIX_1_501321110: i32 = 12299;
    const FIX_1_847759065: i32 = 15137;
    const FIX_1_961570560: i32 = 16069;
    const FIX_2_053119869: i32 = 16819;
    const FIX_2_562915447: i32 = 20995;
    const FIX_3_072711026: i32 = 25172;
    #[inline(always)]
    fn descale(x: i32, n: i32) -> i32 {
        x.wrapping_add(1 << (n - 1)) >> n
    }
    // jdmaster.c prepare_range_limit_table, the post-IDCT part indexed by
    // x & RANGE_MASK (1023).
    const RANGE_LIMIT: [u8; 1024] = {
        let mut table = [0u8; 1024];
        let mut x = 0;
        while x < 1024 {
            table[x] = match x {
                0..=127 => (x + 128) as u8,
                128..=511 => 255,
                512..=895 => 0,
                _ => (x - 896) as u8,
            };
            x += 1;
        }
        table
    };
    #[inline(always)]
    fn range_limit(x: i32) -> u8 {
        RANGE_LIMIT[(x & 1023) as usize]
    }
    // The same table, branch-free for the vectorised rows: x + 128 masked
    // to 0..1023 is the sample below 256, 255 up to 639, else 0.
    #[inline(always)]
    fn range_limit_lanes(x: i32) -> u8 {
        let v = x.wrapping_add(128) & 1023;
        if v < 256 {
            v as u8
        } else if v < 640 {
            255
        } else {
            0
        }
    }
    // The even/odd butterfly shared by both passes, for eight independent
    // lanes: `x[k][lane]` is input k of each lane; returns the undescaled
    // outputs in order 0..7. Written over lanes so that it vectorises.
    #[inline(always)]
    fn butterfly(x: &[[i32; 8]; 8]) -> [[i32; 8]; 8] {
        let mut out = [[0i32; 8]; 8];
        for l in 0..8 {
            // Even part.
            let z2 = x[2][l];
            let z3 = x[6][l];
            let z1 = z2.wrapping_add(z3).wrapping_mul(FIX_0_541196100);
            let tmp2 = z1.wrapping_add(z3.wrapping_mul(-FIX_1_847759065));
            let tmp3 = z1.wrapping_add(z2.wrapping_mul(FIX_0_765366865));
            let tmp0 = x[0][l]
                .wrapping_add(x[4][l])
                .wrapping_shl(CONST_BITS as u32);
            let tmp1 = x[0][l]
                .wrapping_sub(x[4][l])
                .wrapping_shl(CONST_BITS as u32);
            let tmp10 = tmp0.wrapping_add(tmp3);
            let tmp13 = tmp0.wrapping_sub(tmp3);
            let tmp11 = tmp1.wrapping_add(tmp2);
            let tmp12 = tmp1.wrapping_sub(tmp2);
            // Odd part.
            let (mut tmp0, mut tmp1, mut tmp2, mut tmp3) = (x[7][l], x[5][l], x[3][l], x[1][l]);
            let z1 = tmp0.wrapping_add(tmp3);
            let z2 = tmp1.wrapping_add(tmp2);
            let z3 = tmp0.wrapping_add(tmp2);
            let z4 = tmp1.wrapping_add(tmp3);
            let z5 = z3.wrapping_add(z4).wrapping_mul(FIX_1_175875602);
            tmp0 = tmp0.wrapping_mul(FIX_0_298631336);
            tmp1 = tmp1.wrapping_mul(FIX_2_053119869);
            tmp2 = tmp2.wrapping_mul(FIX_3_072711026);
            tmp3 = tmp3.wrapping_mul(FIX_1_501321110);
            let z1 = z1.wrapping_mul(-FIX_0_899976223);
            let z2 = z2.wrapping_mul(-FIX_2_562915447);
            let z3 = z3.wrapping_mul(-FIX_1_961570560).wrapping_add(z5);
            let z4 = z4.wrapping_mul(-FIX_0_390180644).wrapping_add(z5);
            tmp0 = tmp0.wrapping_add(z1).wrapping_add(z3);
            tmp1 = tmp1.wrapping_add(z2).wrapping_add(z4);
            tmp2 = tmp2.wrapping_add(z2).wrapping_add(z3);
            tmp3 = tmp3.wrapping_add(z1).wrapping_add(z4);
            out[0][l] = tmp10.wrapping_add(tmp3);
            out[7][l] = tmp10.wrapping_sub(tmp3);
            out[1][l] = tmp11.wrapping_add(tmp2);
            out[6][l] = tmp11.wrapping_sub(tmp2);
            out[2][l] = tmp12.wrapping_add(tmp1);
            out[5][l] = tmp12.wrapping_sub(tmp1);
            out[3][l] = tmp13.wrapping_add(tmp0);
            out[4][l] = tmp13.wrapping_sub(tmp0);
        }
        out
    }
    // jidctint.c skips the butterfly for columns/rows whose AC terms are all
    // zero; its shortcut values (dcval << PASS1_BITS, DESCALE(wsptr[0],
    // PASS1_BITS+3)) equal what the full butterfly gives, so it is omitted.
    // A block without AC terms takes both shortcuts: every sample is
    // range_limit[DESCALE(dcval << PASS1_BITS, PASS1_BITS+3)].
    if coef[1..].iter().all(|&c| c == 0) {
        let dcval = (coef[0] as i32)
            .wrapping_mul(quant[0])
            .wrapping_shl(PASS1_BITS as u32);
        let value = range_limit(descale(dcval, PASS1_BITS + 3));
        for r in 0..8 {
            out[r * stride..r * stride + 8].fill(value);
        }
        return;
    }
    // Pass 1: process columns from input (lanes = columns), store into work
    // array scaled up by 2**PASS1_BITS.
    let mut x = [[0i32; 8]; 8];
    for k in 0..8 {
        for c in 0..8 {
            x[k][c] = (coef[8 * k + c] as i32).wrapping_mul(quant[8 * k + c]);
        }
    }
    let pass1 = butterfly(&x);
    // Transpose so that pass 2's lanes are the rows.
    for k in 0..8 {
        for r in 0..8 {
            x[k][r] = descale(pass1[r][k], CONST_BITS - PASS1_BITS);
        }
    }
    let pass2 = butterfly(&x);
    let mut samples = [[0u8; 8]; 8];
    for k in 0..8 {
        for r in 0..8 {
            samples[r][k] = range_limit_lanes(descale(pass2[k][r], CONST_BITS + PASS1_BITS + 3));
        }
    }
    for (r, row) in samples.iter().enumerate() {
        out[r * stride..r * stride + 8].copy_from_slice(row);
    }
}

/// Decode a 12-bit sequential Huffman (SOF0/SOF1) single-component JPEG, the
/// DICOM extended process 2/4 grayscale case, to little-endian u16 samples.
/// Neither Rust crate (nor Java's 8-bit ImageIO) decodes 12-bit DCT data.
fn decompress_jpeg_12bit(data: &[u8]) -> Result<Vec<u8>> {
    const NATURAL: [usize; 64] = [
        0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
        20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
        58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
    ];
    let error = |message: &str| BioFormatsError::Codec(format!("12-bit JPEG: {message}"));
    // Huffman table per F.2.2.3: (huffval, mincode, maxcode, valptr) by length.
    type Table = (Vec<u8>, [i32; 17], [i32; 17], [i32; 17]);
    let mut tables: [[Option<Table>; 4]; 2] = Default::default();
    // Entropy-coded segment bit reader (F.2.2.4/F.2.2.5); zeros past a marker.
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        buffer: u32,
        bits: u32,
        at_marker: bool,
    }
    impl Bits<'_> {
        fn bit(&mut self) -> i32 {
            if self.bits == 0 {
                self.buffer = 0;
                if !self.at_marker && self.pos < self.data.len() {
                    if self.data[self.pos] != 0xff {
                        self.buffer = self.data[self.pos] as u32;
                        self.pos += 1;
                    } else if self.data.get(self.pos + 1) == Some(&0) {
                        self.buffer = 0xff;
                        self.pos += 2;
                    } else {
                        self.at_marker = true;
                    }
                }
                self.bits = 8;
            }
            self.bits -= 1;
            ((self.buffer >> self.bits) & 1) as i32
        }
        // DECODE (F.2.2.3)
        fn decode(&mut self, table: &Table) -> Option<u8> {
            let mut code = self.bit();
            let mut l = 1;
            while code > table.2[l] {
                l += 1;
                if l > 16 {
                    return None;
                }
                code = (code << 1) | self.bit();
            }
            table
                .0
                .get((table.3[l] + code - table.1[l]) as usize)
                .copied()
        }
        // RECEIVE and EXTEND (F.2.2.1)
        fn receive_extend(&mut self, size: u8) -> i32 {
            if size == 0 {
                return 0;
            }
            let value = (0..size).fold(0, |v, _| (v << 1) | self.bit());
            if value < 1 << (size - 1) {
                value - (1 << size) + 1
            } else {
                value
            }
        }
    }
    let mut quant = [[0i32; 64]; 4];
    let (mut width, mut height, mut quant_index) = (0usize, 0usize, 0usize);
    let mut restart_interval = 0usize;
    let mut out: Vec<u16> = Vec::new();
    // cosines[x][u] = C(u)/2 * cos((2x+1)uπ/16)
    let mut cosines = [[0f64; 8]; 8];
    for (x, row) in cosines.iter_mut().enumerate() {
        for (u, value) in row.iter_mut().enumerate() {
            let c = if u == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            *value = c / 2.0 * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos();
        }
    }
    let mut pos = 0usize;
    loop {
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else { break };
        pos += 1;
        match marker {
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            0xd9 => break,
            _ => {}
        }
        let length = data
            .get(pos..pos + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
            .filter(|&l| l >= 2)
            .ok_or_else(|| error("bad segment length"))?;
        let segment = data
            .get(pos + 2..pos + length)
            .ok_or_else(|| error("truncated segment"))?;
        pos += length;
        match marker {
            0xdb => {
                let mut s = segment;
                while !s.is_empty() {
                    let (wide, id) = (s[0] >> 4 != 0, (s[0] & 3) as usize);
                    let size = if wide { 128 } else { 64 };
                    let values = s.get(1..1 + size).ok_or_else(|| error("truncated DQT"))?;
                    for (k, q) in quant[id].iter_mut().enumerate() {
                        *q = if wide {
                            u16::from_be_bytes([values[2 * k], values[2 * k + 1]]) as i32
                        } else {
                            values[k] as i32
                        };
                    }
                    s = &s[1 + size..];
                }
            }
            0xc4 => {
                let mut s = segment;
                while s.len() >= 17 {
                    let (class, id) = ((s[0] >> 4).min(1) as usize, (s[0] & 3) as usize);
                    let counts = &s[1..17];
                    let total: usize = counts.iter().map(|&n| n as usize).sum();
                    let huffval = s
                        .get(17..17 + total)
                        .ok_or_else(|| error("truncated DHT"))?;
                    let (mut mincode, mut maxcode, mut valptr) = ([0; 17], [-1; 17], [0; 17]);
                    let (mut code, mut k) = (0i32, 0i32);
                    for l in 1..=16 {
                        let n = counts[l - 1] as i32;
                        if n > 0 {
                            valptr[l] = k;
                            mincode[l] = code;
                            code += n;
                            k += n;
                            maxcode[l] = code - 1;
                        }
                        code <<= 1;
                    }
                    tables[class][id] = Some((huffval.to_vec(), mincode, maxcode, valptr));
                    s = &s[17 + total..];
                }
            }
            0xc0 | 0xc1 => {
                if segment.len() < 9 || segment[0] != 12 || segment[5] != 1 {
                    return Err(error("only single-component 12-bit frames are supported"));
                }
                height = u16::from_be_bytes([segment[1], segment[2]]) as usize;
                width = u16::from_be_bytes([segment[3], segment[4]]) as usize;
                quant_index = (segment[8] & 3) as usize;
                // Every block costs at least two bits; refuse sizes the data
                // cannot hold before allocating.
                if width.div_ceil(8) * height.div_ceil(8) > data.len() * 4 {
                    return Err(error("frame larger than the data"));
                }
                out = vec![0u16; width * height];
            }
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                return Err(error("only sequential Huffman frames are supported"));
            }
            0xdd if segment.len() >= 2 => {
                restart_interval = u16::from_be_bytes([segment[0], segment[1]]) as usize;
            }
            0xda => {
                if width == 0 || height == 0 || segment.len() < 6 || segment[0] != 1 {
                    return Err(error("unsupported scan"));
                }
                let dc = tables[0][(segment[2] >> 4 & 3) as usize]
                    .as_ref()
                    .ok_or_else(|| error("missing DC table"))?;
                let ac = tables[1][(segment[2] & 3) as usize]
                    .as_ref()
                    .ok_or_else(|| error("missing AC table"))?;
                let q = quant[quant_index];
                let mut reader = Bits {
                    data,
                    pos,
                    buffer: 0,
                    bits: 0,
                    at_marker: false,
                };
                let (blocks_x, blocks_y) = (width.div_ceil(8), height.div_ceil(8));
                let mut predictor = 0i32;
                for block in 0..blocks_x * blocks_y {
                    if restart_interval > 0 && block > 0 && block % restart_interval == 0 {
                        // Resynchronise after the RSTn marker (F.2.2.5); reset the predictor.
                        let mut p = reader.pos;
                        while p + 1 < data.len()
                            && !(data[p] == 0xff && (0xd0..=0xd7).contains(&data[p + 1]))
                        {
                            p += 1;
                        }
                        reader = Bits {
                            data,
                            pos: (p + 2).min(data.len()),
                            buffer: 0,
                            bits: 0,
                            at_marker: false,
                        };
                        predictor = 0;
                    }
                    let mut coefficients = [0i32; 64];
                    let size = reader.decode(dc).filter(|&s| s <= 16);
                    let size = size.ok_or_else(|| error("bad DC code"))?;
                    predictor = predictor.wrapping_add(reader.receive_extend(size));
                    coefficients[0] = predictor.wrapping_mul(q[0]);
                    let mut k = 1;
                    while k < 64 {
                        let rs = reader.decode(ac).ok_or_else(|| error("bad AC code"))?;
                        let (run, size) = ((rs >> 4) as usize, rs & 15);
                        if size == 0 {
                            if run != 15 {
                                break;
                            }
                            k += 16;
                            continue;
                        }
                        k += run;
                        if k > 63 {
                            return Err(error("coefficient index out of range"));
                        }
                        coefficients[NATURAL[k]] = reader.receive_extend(size).wrapping_mul(q[k]);
                        k += 1;
                    }
                    // Separable float IDCT (A.3.3), level shift, clamp to 12 bits.
                    let mut rows = [[0f64; 8]; 8];
                    for v in 0..8 {
                        for x in 0..8 {
                            rows[v][x] = (0..8)
                                .map(|u| cosines[x][u] * coefficients[v * 8 + u] as f64)
                                .sum();
                        }
                    }
                    let (bx, by) = (block % blocks_x * 8, block / blocks_x * 8);
                    for y in 0..8.min(height - by) {
                        for x in 0..8.min(width - bx) {
                            let value: f64 = (0..8).map(|v| cosines[y][v] * rows[v][x]).sum();
                            out[(by + y) * width + bx + x] =
                                (value.round() + 2048.0).clamp(0.0, 4095.0) as u16;
                        }
                    }
                }
                pos = reader.pos;
            }
            _ => {}
        }
    }
    if out.is_empty() {
        return Err(error("no image data"));
    }
    Ok(out.iter().flat_map(|v| v.to_le_bytes()).collect())
}

/// Decode a lossless (process 14, SOF3) Huffman JPEG to interleaved samples:
/// one byte per sample up to 8 bits of precision, else little-endian u16.
///
/// Follows ome-codecs `LosslessJPEGCodec.decompress` (marker loop over
/// DHT/SOF3/SOS, Huffman-coded differences added to a per-sample prediction),
/// which Java's `JPEGCodec` uses when ImageIO rejects SOF3. Where Java departs
/// from ITU-T T.81 H.1.2 this follows the standard and libjpeg: the point
/// transform is applied, predictor 4 is Ra + Rb - Rc and 5/6 shift
/// arithmetically, restart intervals (DRI/RSTn) reset the prediction, every
/// table in a DHT segment is read, and components may be coded in separate
/// scans. `jpeg-decoder` (used before) gets the point transform, restarts and
/// separate scans wrong.
fn decompress_lossless_jpeg(data: &[u8]) -> Result<Vec<u8>> {
    let error = |message: &str| BioFormatsError::Codec(format!("lossless JPEG: {message}"));
    // DC Huffman table: 9-bit lookahead (length, value), then F.2.2.3 tables
    // (huffval, mincode, maxcode, valptr) for longer codes.
    type Table = (Vec<(u8, u8)>, Vec<u8>, [i32; 17], [i32; 17], [i32; 17]);
    let mut tables: [Option<Table>; 4] = Default::default();
    // Entropy-coded segment reader (F.2.2.4/F.2.2.5): bits are left-aligned
    // in `buffer`; byte stuffing is removed and zeros are fed past a marker.
    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        buffer: u64,
        count: u32,
        at_marker: bool,
    }
    impl Bits<'_> {
        fn fill(&mut self) {
            while self.count <= 56 {
                let mut byte = 0u8;
                if !self.at_marker && self.pos < self.data.len() {
                    if self.data[self.pos] != 0xff {
                        byte = self.data[self.pos];
                        self.pos += 1;
                    } else if self.data.get(self.pos + 1) == Some(&0) {
                        byte = 0xff;
                        self.pos += 2;
                    } else {
                        self.at_marker = true;
                    }
                }
                self.buffer |= (byte as u64) << (56 - self.count);
                self.count += 8;
            }
        }
        fn take(&mut self, n: u32) -> i32 {
            let value = (self.buffer >> (64 - n)) as i32;
            self.buffer <<= n;
            self.count -= n;
            value
        }
        // DECODE (F.2.2.3)
        fn decode(&mut self, table: &Table) -> Option<u8> {
            self.fill();
            let (length, value) = table.0[(self.buffer >> 55) as usize];
            if length > 0 {
                self.take(length as u32);
                return Some(value);
            }
            for l in 10..=16 {
                let code = (self.buffer >> (64 - l)) as i32;
                if code <= table.3[l] {
                    self.take(l as u32);
                    return table
                        .1
                        .get((table.4[l] + code - table.2[l]) as usize)
                        .copied();
                }
            }
            None
        }
    }
    let (mut width, mut height, mut precision, mut sampling) = (0usize, 0usize, 0u32, 0u8);
    let mut component_ids: Vec<u8> = Vec::new();
    let mut planes: Vec<Vec<u16>> = Vec::new();
    let mut point_transforms: Vec<u32> = Vec::new();
    let mut restart_interval = 0usize;
    let mut pos = 0usize;
    loop {
        while pos < data.len() && data[pos] != 0xff {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xff {
            pos += 1;
        }
        let Some(&marker) = data.get(pos) else { break };
        pos += 1;
        match marker {
            0x00 | 0x01 | 0xd0..=0xd8 => continue,
            0xd9 => break,
            _ => {}
        }
        let length = data
            .get(pos..pos + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]) as usize)
            .filter(|&l| l >= 2)
            .ok_or_else(|| error("bad segment length"))?;
        let segment = data
            .get(pos + 2..pos + length)
            .ok_or_else(|| error("truncated segment"))?;
        pos += length;
        match marker {
            0xc4 => {
                let mut s = segment;
                while s.len() >= 17 {
                    let (class, id) = (s[0] >> 4, (s[0] & 3) as usize);
                    let counts = &s[1..17];
                    let total: usize = counts.iter().map(|&n| n as usize).sum();
                    let huffval = s
                        .get(17..17 + total)
                        .ok_or_else(|| error("truncated DHT"))?;
                    s = &s[17 + total..];
                    if class != 0 {
                        continue;
                    }
                    let mut lookahead = vec![(0u8, 0u8); 512];
                    let (mut mincode, mut maxcode, mut valptr) = ([0; 17], [-1; 17], [0; 17]);
                    let (mut code, mut k) = (0i32, 0i32);
                    for l in 1..=16 {
                        let n = counts[l - 1] as i32;
                        if n > 0 {
                            valptr[l] = k;
                            mincode[l] = code;
                            maxcode[l] = code + n - 1;
                            if l <= 9 {
                                for c in code..(code + n).min(1 << l) {
                                    let value = huffval[(k + c - code) as usize];
                                    let shift = 9 - l;
                                    let first = (c as usize) << shift;
                                    lookahead[first..first + (1 << shift)].fill((l as u8, value));
                                }
                            }
                            code += n;
                            k += n;
                        }
                        code <<= 1;
                    }
                    tables[id] = Some((lookahead, huffval.to_vec(), mincode, maxcode, valptr));
                }
            }
            0xc3 => {
                if segment.len() < 6 {
                    return Err(error("truncated SOF3"));
                }
                precision = segment[0] as u32;
                height = u16::from_be_bytes([segment[1], segment[2]]) as usize;
                width = u16::from_be_bytes([segment[3], segment[4]]) as usize;
                let n = segment[5] as usize;
                let specs = segment
                    .get(6..6 + 3 * n)
                    .ok_or_else(|| error("truncated SOF3"))?;
                if !(2..=16).contains(&precision) || width == 0 || height == 0 || n == 0 {
                    return Err(error("unsupported frame header"));
                }
                // Equal sampling keeps every component at full size.
                if specs.chunks(3).any(|c| c[1] != specs[1]) {
                    return Err(error("subsampled components are not supported"));
                }
                // Every sample costs at least one bit; refuse sizes the data
                // cannot hold before allocating.
                if width * height * n > data.len().saturating_mul(8) {
                    return Err(error("frame larger than the data"));
                }
                sampling = specs[1];
                component_ids = specs.chunks(3).map(|c| c[0]).collect();
                planes = vec![vec![0u16; width * height]; n];
                point_transforms = vec![0; n];
            }
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                return Err(error("only lossless Huffman frames are supported"));
            }
            0xdd if segment.len() >= 2 => {
                restart_interval = u16::from_be_bytes([segment[0], segment[1]]) as usize;
            }
            0xda => {
                let ns = segment.first().copied().unwrap_or(0) as usize;
                // An interleaved MCU holds H x V samples per component.
                if planes.is_empty()
                    || ns == 0
                    || segment.len() < 4 + 2 * ns
                    || (ns > 1 && sampling != 0x11)
                {
                    return Err(error("unsupported scan"));
                }
                let mut scan = Vec::with_capacity(ns);
                for spec in segment[1..1 + 2 * ns].chunks(2) {
                    let index = component_ids
                        .iter()
                        .position(|&id| id == spec[0])
                        .ok_or_else(|| error("scan names an unknown component"))?;
                    let table = tables[(spec[1] >> 4 & 3) as usize]
                        .as_ref()
                        .ok_or_else(|| error("missing DC table"))?;
                    scan.push((index, table));
                }
                let predictor = segment[1 + 2 * ns];
                let point_transform = (segment[3 + 2 * ns] & 0xf) as u32;
                if predictor > 7 || point_transform >= precision {
                    return Err(error("bad predictor or point transform"));
                }
                for &(component, _) in &scan {
                    point_transforms[component] = point_transform;
                }
                let initial = 1i32 << (precision - point_transform - 1);
                let mut reader = Bits {
                    data,
                    pos,
                    buffer: 0,
                    count: 0,
                    at_marker: false,
                };
                // H.1.2.1: the first sample of the image and of each restart
                // interval is predicted from 2^(P-Pt-1), the rest of that line
                // from Ra, the first sample of other lines from Rb.
                let (mut restart_row, mut restart_index) = (0usize, 0usize);
                for index in 0..width * height {
                    let (row, col) = (index / width, index % width);
                    if restart_interval > 0 && index > 0 && index % restart_interval == 0 {
                        // Resynchronise after the RSTn marker (F.2.2.5).
                        let mut p = reader.pos;
                        while p + 1 < data.len()
                            && !(data[p] == 0xff && (0xd0..=0xd7).contains(&data[p + 1]))
                        {
                            p += 1;
                        }
                        reader = Bits {
                            data,
                            pos: (p + 2).min(data.len()),
                            buffer: 0,
                            count: 0,
                            at_marker: false,
                        };
                        (restart_row, restart_index) = (row, index);
                    }
                    for &(component, table) in &scan {
                        let size = reader.decode(table).ok_or_else(|| error("bad code"))?;
                        let difference = match size {
                            0 => 0,
                            1..=15 => {
                                let value = reader.take(size as u32);
                                if value < 1 << (size - 1) {
                                    value - (1 << size) + 1
                                } else {
                                    value
                                }
                            }
                            16 => 32768,
                            _ => return Err(error("bad difference category")),
                        };
                        let plane = &mut planes[component];
                        let prediction = if index == restart_index {
                            initial
                        } else if row == restart_row {
                            plane[index - 1] as i32
                        } else if col == 0 {
                            plane[index - width] as i32
                        } else {
                            let a = plane[index - 1] as i32;
                            let b = plane[index - width] as i32;
                            let c = plane[index - width - 1] as i32;
                            match predictor {
                                1 => a,
                                2 => b,
                                3 => c,
                                4 => a + b - c,
                                5 => a + ((b - c) >> 1),
                                6 => b + ((a - c) >> 1),
                                7 => (a + b) >> 1,
                                _ => 0,
                            }
                        };
                        plane[index] = (prediction + difference) as u16;
                    }
                }
                pos = reader.pos;
            }
            _ => {}
        }
    }
    if planes.is_empty() {
        return Err(error("no image data"));
    }
    let bytes = if precision <= 8 { 1 } else { 2 };
    let mut out = Vec::with_capacity(width * height * planes.len() * bytes);
    for index in 0..width * height {
        for (plane, &shift) in planes.iter().zip(&point_transforms) {
            let value = plane[index] << shift;
            if bytes == 1 {
                out.push(value as u8);
            } else {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    Ok(out)
}

/// Alternate decoder for 8-bit grayscale and three-component JPEGs.
fn try_decompress_jpeg_zune(data: &[u8], ycbcr_to_rgb: bool) -> Option<Vec<u8>> {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;

    let mut decoder = zune_jpeg::JpegDecoder::new(ZCursor::new(data));
    if decoder.decode_headers().is_err() {
        return None;
    }
    let info = decoder.info()?;
    let out_colorspace = match (decoder.input_colorspace()?, info.components) {
        (ColorSpace::Luma, 1) => ColorSpace::Luma,
        (ColorSpace::YCbCr, 3) if ycbcr_to_rgb => ColorSpace::RGB,
        // Output colour space == input colour space: zune-jpeg's
        // copy_removing_padding, no conversion.
        (ColorSpace::YCbCr, 3) => ColorSpace::YCbCr,
        (ColorSpace::RGB, 3) if !ycbcr_to_rgb => ColorSpace::RGB,
        _ => return None,
    };
    decoder.set_options(DecoderOptions::default().jpeg_set_out_colorspace(out_colorspace));
    decoder.decode().ok()
}

/// Decompress Zstd data.
pub fn decompress_zstd(data: &[u8]) -> Result<Vec<u8>> {
    zstd_decode_all(data)
}

/// Decompress a Zstd frame using the pure-Rust `zstd-pure-rs` backend.
///
/// Mirrors `zstd::decode_all` for the single-frame payloads produced by the
/// formats we support (TIFF Zstd tiles, CZI Zstd/Zstd_1).
pub(crate) fn zstd_decode_all(data: &[u8]) -> Result<Vec<u8>> {
    use zstd_pure_rs::prelude::*;
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let bound = ZSTD_decompressBound(data);
    if bound == ZSTD_CONTENTSIZE_ERROR || bound == ZSTD_CONTENTSIZE_UNKNOWN {
        return Err(BioFormatsError::Codec(
            "zstd: unable to determine decompressed size".into(),
        ));
    }
    let mut out = vec![0u8; bound as usize];
    let n = ZSTD_decompress(&mut out, data);
    if ERR_isError(n) {
        return Err(BioFormatsError::Codec(format!(
            "zstd decompress failed: {}",
            ZSTD_getErrorName(n)
        )));
    }
    out.truncate(n);
    Ok(out)
}

/// Compress data with Zstd using the pure-Rust `zstd-pure-rs` backend.
#[cfg(test)]
#[cfg(feature = "gpl")]
pub(crate) fn zstd_encode_all(data: &[u8], level: i32) -> Result<Vec<u8>> {
    use zstd_pure_rs::prelude::*;
    let mut dst = vec![0u8; ZSTD_compressBound(data.len())];
    let n = ZSTD_compress(&mut dst, data, level);
    if ERR_isError(n) {
        return Err(BioFormatsError::Codec(format!(
            "zstd compress failed: {}",
            ZSTD_getErrorName(n)
        )));
    }
    dst.truncate(n);
    Ok(dst)
}

/// Decode an in-memory PNG payload to interleaved raw pixel bytes.
///
/// Mirrors the Java cellSens `APNGReader` path used for ETS PNG tiles
/// (CellSensReader.java:1198-1210). Pixel bytes are returned little-endian and
/// channel-interleaved (e.g. RGBRGB...), matching what the ETS tile-stitcher
/// expects. 16-bit channels are emitted as 2 little-endian bytes per sample.
pub fn decompress_png(data: &[u8]) -> Result<Vec<u8>> {
    decode_image_memory(data, image::ImageFormat::Png)
}

/// Decode an in-memory BMP payload to interleaved raw pixel bytes.
///
/// Mirrors the Java cellSens `BMPReader` path used for ETS BMP tiles
/// (CellSensReader.java:1201-1210). See [`decompress_png`] for the output byte
/// layout.
pub fn decompress_bmp(data: &[u8]) -> Result<Vec<u8>> {
    decode_image_memory(data, image::ImageFormat::Bmp)
}

/// Decode an in-memory image payload of a known format to interleaved raw pixel
/// bytes (little-endian). Shared backend for [`decompress_png`]/[`decompress_bmp`].
fn decode_image_memory(data: &[u8], format: image::ImageFormat) -> Result<Vec<u8>> {
    let img = image::load_from_memory_with_format(data, format)
        .map_err(|e| BioFormatsError::Codec(e.to_string()))?;
    Ok(match img {
        image::DynamicImage::ImageLuma8(b) => b.into_raw(),
        image::DynamicImage::ImageLumaA8(b) => b.into_raw(),
        image::DynamicImage::ImageRgb8(b) => b.into_raw(),
        image::DynamicImage::ImageRgba8(b) => b.into_raw(),
        image::DynamicImage::ImageLuma16(b) => {
            b.into_raw().iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        image::DynamicImage::ImageLumaA16(b) => {
            b.into_raw().iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        image::DynamicImage::ImageRgb16(b) => {
            b.into_raw().iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        image::DynamicImage::ImageRgba16(b) => {
            b.into_raw().iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        other => other.to_rgb8().into_raw(),
    })
}

/// Decompress JPEG 2000 data (JP2 or J2K codestream).
pub fn decompress_jpeg2000(data: &[u8]) -> Result<Vec<u8>> {
    decompress_jpeg2000_with_endianness(data, true)
}

/// Decompress JPEG 2000 data, emitting multi-byte samples in the requested byte
/// order. TIFF callers pass the IFD endianness; standalone callers keep the
/// historical little-endian output through [`decompress_jpeg2000`].
pub fn decompress_jpeg2000_with_endianness(data: &[u8], little_endian: bool) -> Result<Vec<u8>> {
    decompress_jpeg2000_with_endianness_and_reduce(data, little_endian, 0)
}

/// Decode a native JPEG 2000 wavelet level. `reduce == 0`
/// decodes full resolution; `reduce == 1` decodes dimensions divided by 2, etc.
pub fn decompress_jpeg2000_with_endianness_and_reduce(
    data: &[u8],
    little_endian: bool,
    reduce: u32,
) -> Result<Vec<u8>> {
    let format = openjp2::Format::detect(data).unwrap_or(openjp2::Format::J2k);
    let err = |e| BioFormatsError::Codec(format!("JPEG 2000: {e:?}"));
    let image = openjp2::Decoder::new()
        .format(format)
        .reduce(reduce)
        .decode(data)
        .map_err(err)?;
    pack_jpeg2000_window(&image, little_endian, 0, 0, image.width, image.height)
}

/// Decompress a rectangular JPEG 2000 region at wavelet level `reduce`
/// (`0` = full resolution). The rectangle is expressed in absolute
/// reference-grid coordinates of that level: at `reduce == 0` the
/// full-resolution codestream grid (including the SIZ image origin), at
/// `reduce == r` the reduced grid whose image area is
/// `[ceil(x0 / 2^r), ceil(x1 / 2^r))`. Callers are responsible for mapping
/// format-level tile/plane coordinates into that space. The output equals
/// [`decompress_jpeg2000_with_endianness_and_reduce`] cropped to the
/// rectangle.
pub fn decompress_jpeg2000_region_with_endianness(
    data: &[u8],
    little_endian: bool,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    reduce: u32,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(BioFormatsError::Codec(
            "JPEG 2000 region: zero-sized region".into(),
        ));
    }
    let format = openjp2::Format::detect(data).unwrap_or(openjp2::Format::J2k);
    // openjp2 takes the region on the full-resolution grid and decodes
    // `[ceil(x / 2^r), ceil((x + w) / 2^r))`. Map the reduced-grid window
    // `[x, x + w)` to its smallest full-resolution preimage
    // `[x * 2^r, (x + w - 1) * 2^r + 1)`: both endpoints round back exactly
    // and stay inside `[x0, x1)` whenever the window lies in the reduced
    // image area.
    let full_res = (reduce < 32)
        .then(|| {
            let scale = 1u64 << reduce;
            let x0 = u64::from(x) * scale;
            let y0 = u64::from(y) * scale;
            let x1 = (u64::from(x) + u64::from(width) - 1) * scale + 1;
            let y1 = (u64::from(y) + u64::from(height) - 1) * scale + 1;
            Some((
                u32::try_from(x0).ok()?,
                u32::try_from(y0).ok()?,
                u32::try_from(x1 - x0).ok()?,
                u32::try_from(y1 - y0).ok()?,
            ))
        })
        .flatten();
    // OpenJPEG's partial 9/7 (irreversible) inverse wavelet can round a
    // sample differently from the whole-image transform (C OpenJPEG 2.5
    // behaves the same), so only codestreams whose every COD/COC selects
    // the reversible 5/3 wavelet take the region path. Scan the main and
    // tile-part headers; anything unexpected counts as irreversible.
    let reversible = 'scan: {
        let mut pos = 0usize;
        if !data.starts_with(&[0xff, 0x4f]) {
            // JP2: walk the top-level boxes to the contiguous codestream.
            loop {
                let Some(header) = data.get(pos..pos.saturating_add(8)) else {
                    break 'scan false;
                };
                let size = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
                let (len, prefix) = match size {
                    0 => (data.len() - pos, 8),
                    1 => match data.get(pos + 8..pos.saturating_add(16)) {
                        Some(x) => (u64::from_be_bytes(x.try_into().unwrap()) as usize, 16),
                        None => break 'scan false,
                    },
                    _ => (size, 8),
                };
                if &header[4..] == b"jp2c" {
                    pos += prefix;
                    break;
                }
                if len < prefix {
                    break 'scan false;
                }
                pos = pos.saturating_add(len);
            }
        }
        if data.get(pos..pos + 2) != Some(&[0xff, 0x4f]) {
            break 'scan false;
        }
        pos += 2;
        let mut components = 0usize;
        let mut tile_part_start = None;
        loop {
            let Some(&[0xff, marker]) = data.get(pos..pos + 2) else {
                break 'scan false;
            };
            match marker {
                // SOD: skip the tile-part body (Psot = 0 runs to EOC).
                0x93 => match tile_part_start.take() {
                    Some((_, 0)) => break 'scan true,
                    Some((start, psot)) => {
                        pos = start + psot;
                        continue;
                    }
                    None => break 'scan false,
                },
                0xd9 => break 'scan true,
                _ => {}
            }
            let Some(len) = data
                .get(pos + 2..pos + 4)
                .map(|l| u16::from_be_bytes([l[0], l[1]]) as usize)
            else {
                break 'scan false;
            };
            let Some(body) = data.get(pos + 4..pos + 2 + len).filter(|_| len >= 2) else {
                break 'scan false;
            };
            match marker {
                0x51 if body.len() >= 36 => {
                    components = u16::from_be_bytes([body[34], body[35]]) as usize
                }
                0x90 if body.len() >= 8 => {
                    let psot = u32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                    tile_part_start = Some((pos, psot));
                }
                0x52 if body.get(9) != Some(&1) => break 'scan false,
                0x53 if body.get(if components < 257 { 6 } else { 7 }) != Some(&1) => {
                    break 'scan false
                }
                _ => {}
            }
            pos += 2 + len;
        }
    };
    if let Some((full_x, full_y, full_w, full_h)) = full_res.filter(|_| reversible) {
        if let Ok(image) = openjp2::Decoder::new()
            .format(format)
            .reduce(reduce)
            .region(full_x, full_y, full_w, full_h)
            .decode(data)
        {
            // An unaligned decode area can omit the component sample covering
            // its left/top edge. Pack that case from the full reference grid.
            // At a reduced level a component sample spans `dx` reduced-grid
            // columns, so alignment is checked on the reduced grid.
            if image.width == width
                && image.height == height
                && image
                    .components
                    .iter()
                    .all(|c| x.is_multiple_of(c.dx.max(1)) && y.is_multiple_of(c.dy.max(1)))
            {
                return pack_jpeg2000_window(&image, little_endian, 0, 0, width, height);
            }
        }
    }

    // The fallback decodes every sample of the level. As with the TIFF
    // reader's single-strip valve, refuse a level of more than 1 GiB rather
    // than decode all of it for one window (a 300-byte 9/7 header declaring
    // 40000 x 40000 took 6.6 GB and 139 s for a 256 x 256 crop).
    if let Ok(info) = openjp2::Decoder::new().format(format).inspect(data) {
        let scale = 1u64 << reduce.min(63);
        let reduced = |origin: u32, size: u32| {
            (u64::from(origin) + u64::from(size)).div_ceil(scale)
                - u64::from(origin).div_ceil(scale)
        };
        let precision = info.components.first().map_or(8, |c| c.precision);
        let level_bytes = reduced(info.x0, info.width)
            .saturating_mul(reduced(info.y0, info.height))
            .saturating_mul(info.components.len() as u64)
            .saturating_mul(u64::from(precision).div_ceil(8).next_power_of_two());
        if level_bytes > 1 << 30 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "JPEG 2000 region needs a whole-level decode of ~{} MiB; refusing to avoid exhausting memory",
                level_bytes >> 20
            )));
        }
    }
    let full = openjp2::Decoder::new()
        .format(format)
        .reduce(reduce)
        .decode(data)
        .map_err(|e| BioFormatsError::Codec(format!("JPEG 2000 region fallback: {e:?}")))?;
    // The fallback still decodes all component planes. Interleave only
    // the requested rectangle, without another full-image allocation.
    // `full.x0` / `full.y0` are already on the reduced grid.
    let x = x
        .checked_sub(full.x0)
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 region precedes image".into()))?;
    let y = y
        .checked_sub(full.y0)
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 region precedes image".into()))?;
    pack_jpeg2000_window(&full, little_endian, x, y, width, height)
}

fn pack_jpeg2000_window(
    image: &openjp2::Image,
    little_endian: bool,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let components = &image.components;
    if components.is_empty() {
        return Err(BioFormatsError::Codec("JPEG 2000: no components".into()));
    }
    let end_x = x
        .checked_add(width)
        .filter(|&v| v <= image.width)
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 region outside image width".into()))?;
    let end_y = y
        .checked_add(height)
        .filter(|&v| v <= image.height)
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 region outside image height".into()))?;
    let n_components = components.len();
    let first_precision = components[0].precision;
    let component_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| {
            BioFormatsError::Codec("JPEG 2000: component dimensions are too large".into())
        })?;

    for (idx, component) in components.iter().enumerate() {
        if component.precision != first_precision {
            return Err(BioFormatsError::Codec(format!(
                "JPEG 2000: unsupported component precision mismatch at component {idx}"
            )));
        }
        let component_width = component.width as usize;
        let component_height = component.height as usize;
        if component_width == 0 || component_height == 0 {
            return Err(BioFormatsError::Codec(format!(
                "JPEG 2000: component {idx} has zero geometry"
            )));
        }
        let own_pixels = component_width
            .checked_mul(component_height)
            .ok_or_else(|| {
                BioFormatsError::Codec(format!("JPEG 2000: component {idx} geometry is too large"))
            })?;
        if component.data.len() < own_pixels {
            return Err(BioFormatsError::Codec(format!(
                "JPEG 2000: component {idx} data is shorter than its geometry"
            )));
        }
    }

    // Determine bytes per sample from the first component's precision.
    // openjpeg2-pure-rs component samples are i32; narrow by taking the low
    // `bps` bytes of the two's-complement representation (preserving sign bits
    // for signed data), rather than casting i32 -> u16 which would silently
    // drop bits for any precision > 16 that happened to fall into the 2-byte path.
    let prec = first_precision as usize;
    let bps = if prec <= 8 {
        1
    } else if prec <= 16 {
        2
    } else {
        4
    };

    let out_len = component_pixels
        .checked_mul(n_components)
        .and_then(|v| v.checked_mul(bps))
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000: decoded image is too large".into()))?;
    let mut out = Vec::with_capacity(out_len);
    // Map reference-grid coordinates to component samples. In particular
    // a 4:2:2 chroma sample covers two adjacent luma pixels.
    let coordinate = |pos: u32, origin: u32, step: u32, count: usize| {
        let step = u64::from(step.max(1));
        let origin = u64::from(origin);
        let source = u64::from(pos) + origin;
        ((source / step).saturating_sub(origin.div_ceil(step)) as usize).min(count - 1)
    };
    // Java ome-codecs JPEG2000Codec decodes through Bio-Formats' patched
    // JAI J2KReadState.readSubsampledRaster: per tile it probes each band
    // with a full-width row read, and if that throws
    // ArrayIndexOutOfBoundsException (a subsampled component, e.g. Aperio
    // TIFF compression 33003 4:2:2 tiles, which carry no MCT) it treats
    // bands 0..2 as Y/Cb/Cr and converts them to RGB with its own
    // coefficients. Codestreams with full-size components (MCT/ICT/RCT,
    // grayscale, 33005 RGB) are untouched, as in Java.
    let ycbcr = n_components == 3 && components.iter().any(|c| c.dx > 1 || c.dy > 1);
    // Java reads Cb/Cr as raw (not DC-level-shifted) samples; openjp2 has
    // already applied the unsigned level shift, so undo it.
    let chroma_shift = if components[1 % n_components].signed {
        0
    } else {
        1i32 << (prec.max(1) - 1).min(30)
    };
    let sample = |component: &openjp2::ImageComponent, row: u32, col: u32| {
        let cw = component.width as usize;
        let ch = component.height as usize;
        let (cx, cy) = if component.width == image.width && component.height == image.height {
            (col as usize, row as usize)
        } else {
            (
                coordinate(col, image.x0, component.dx, cw),
                coordinate(row, image.y0, component.dy, ch),
            )
        };
        // openjpeg2-pure-rs `Samples`: components wider than 31 bits come back
        // as i64; truncating keeps the 32-bit sample pattern for uint32 data.
        component.data.get(cy * cw + cx).unwrap_or(0) as i32
    };
    let mut emit = |val: i32| {
        if little_endian {
            let bytes = val.to_le_bytes();
            out.extend_from_slice(&bytes[..bps]);
        } else {
            let bytes = val.to_be_bytes();
            out.extend_from_slice(&bytes[4 - bps..]);
        }
    };
    for row in y..end_y {
        for col in x..end_x {
            if ycbcr {
                let y = sample(&components[0], row, col);
                let cb = sample(&components[1], row, col) - chroma_shift;
                let cr = sample(&components[2], row, col) - chroma_shift;
                let red = (cr as f64 * 1.542 + y as f64) as i32;
                let blue = (y as f64 + 1.772 * cb as f64 - 0.886) as i32;
                let green =
                    (y as f64 - 0.34413 * cb as f64 - 0.71414 * cr as f64 - 0.1228785) as i32;
                emit(red.clamp(0, 255));
                emit(green.clamp(0, 255));
                emit(blue.clamp(0, 255));
            } else {
                for component in components {
                    emit(sample(component, row, col));
                }
            }
        }
    }
    Ok(out)
}

/// Compress an interleaved pixel plane to a lossless JPEG 2000 (`.jp2`) file.
///
/// Uses the pure-Rust `openjp2` encoder (OpenJPEG translation). Mirrors the
/// lossless output semantics of Java `JPEG2000Writer` (`irreversible = 0`,
/// single quality layer, rate 0).
///
/// `pixels` is component-interleaved (e.g. `RGBRGB…` for 3 components), little-
/// endian, with `precision` bits per sample stored in `(precision+7)/8` bytes.
/// The result is written directly to `path`.
pub fn compress_jpeg2000(
    pixels: &[u8],
    width: u32,
    height: u32,
    components: u32,
    precision: u32,
    signed: bool,
    path: &std::path::Path,
) -> Result<()> {
    let bytes = encode_jpeg2000(pixels, width, height, components, precision, signed)?;
    std::fs::write(path, bytes)?;
    Ok(())
}

pub(crate) fn encode_jpeg2000(
    pixels: &[u8],
    width: u32,
    height: u32,
    components: u32,
    precision: u32,
    signed: bool,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || components == 0 {
        return Err(BioFormatsError::Codec(
            "JPEG 2000 encode: zero-sized image".into(),
        ));
    }
    if components != 1 && components != 3 {
        return Err(BioFormatsError::Codec(format!(
            "JPEG 2000 encode: only 1 (gray) or 3 (RGB) components supported, got {components}"
        )));
    }
    if precision == 0 || precision > 32 {
        return Err(BioFormatsError::Codec(format!(
            "JPEG 2000 encode: unsupported precision {precision}"
        )));
    }

    let w = width as usize;
    let h = height as usize;
    let nc = components as usize;
    let bps = ((precision + 7) / 8) as usize;
    let npix = w
        .checked_mul(h)
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 encode: image too large".into()))?;
    let expected = npix
        .checked_mul(nc)
        .and_then(|v| v.checked_mul(bps))
        .ok_or_else(|| BioFormatsError::Codec("JPEG 2000 encode: image too large".into()))?;
    if pixels.len() < expected {
        return Err(BioFormatsError::Codec(format!(
            "JPEG 2000 encode: expected {expected} bytes, got {}",
            pixels.len()
        )));
    }

    // De-interleave the source plane into one i32 sample buffer per component,
    // sign-extending when the data is signed.
    let mut planes: Vec<Vec<i32>> = vec![vec![0i32; npix]; nc];
    for p in 0..npix {
        for c in 0..nc {
            let off = (p * nc + c) * bps;
            let mut raw: u32 = 0;
            for b in 0..bps {
                raw |= (pixels[off + b] as u32) << (8 * b);
            }
            let val = if signed && precision < 32 {
                let sign_bit = 1u32 << (precision - 1);
                if raw & sign_bit != 0 {
                    (raw | !((1u32 << precision) - 1)) as i32
                } else {
                    raw as i32
                }
            } else {
                raw as i32
            };
            planes[c][p] = val;
        }
    }

    let components = planes
        .into_iter()
        .map(|plane| {
            openjp2::ImageComponent::new(width, height, precision as u8, signed, plane)
                .map_err(|e| BioFormatsError::Codec(format!("JPEG 2000 encode: {e:?}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let image = openjp2::Image::new(
        width,
        height,
        if nc == 1 {
            openjp2::ColorSpace::Greyscale
        } else {
            openjp2::ColorSpace::Srgb
        },
        components,
    )
    .map_err(|e| BioFormatsError::Codec(format!("JPEG 2000 encode: {e:?}")))?;
    let bytes = openjp2::Encoder::new()
        .format(openjp2::Format::Jp2)
        .irreversible(false)
        .mct(false)
        .quality_layers(&[0.0])
        .encode(&image)
        .map_err(|e| BioFormatsError::Codec(format!("JPEG 2000 encode: {e:?}")))?;
    Ok(bytes)
}

/// Decompress JPEG-XR data.
///
/// Requires the `jpegxr` feature flag: `cargo build --features jpegxr`
#[cfg(feature = "jpegxr")]
pub fn decompress_jpegxr(data: &[u8]) -> Result<Vec<u8>> {
    let image = jpegxr::decode_bytes(data).map_err(|e| BioFormatsError::Codec(e.to_string()))?;
    let layout = jpegxr_layout_from_format(image.pixel_format());
    let mut out = image.into_pixels();
    normalize_jpegxr_output(&mut out, layout);
    Ok(out)
}

#[cfg(feature = "jpegxr")]
fn jpegxr_layout_from_format(format: jpegxr::PixelFormat) -> JpegxrPixelLayout {
    if format.channel_order() == jpegxr::ChannelOrder::Bgr {
        match (format.bits_per_pixel(), format.has_alpha()) {
            (24, _) => JpegxrPixelLayout::Bgr8,
            (32, true) => JpegxrPixelLayout::Bgra8,
            (32, false) => JpegxrPixelLayout::Bgrx8,
            (bits_per_pixel, _) => JpegxrPixelLayout::Other { bits_per_pixel },
        }
    } else {
        JpegxrPixelLayout::Other {
            bits_per_pixel: format.bits_per_pixel(),
        }
    }
}

/// Placeholder for JPEG-XR when the feature is not enabled.
#[cfg(not(feature = "jpegxr"))]
pub fn decompress_jpegxr(_data: &[u8]) -> Result<Vec<u8>> {
    Err(BioFormatsError::UnsupportedFormat(
        "JPEG-XR support requires the 'jpegxr' feature: cargo build --features jpegxr".into(),
    ))
}

#[cfg(any(feature = "jpegxr", test))]
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JpegxrPixelLayout {
    Bgr8,
    Bgrx8,
    Bgra8,
    Other { bits_per_pixel: usize },
}

#[cfg(any(feature = "jpegxr", test))]
#[allow(dead_code)]
impl JpegxrPixelLayout {
    fn bits_per_pixel(self) -> usize {
        match self {
            JpegxrPixelLayout::Bgr8 => 24,
            JpegxrPixelLayout::Bgrx8 => 32,
            JpegxrPixelLayout::Bgra8 => 32,
            JpegxrPixelLayout::Other { bits_per_pixel } => bits_per_pixel,
        }
    }

    fn row_bytes(self, width: usize) -> Option<usize> {
        width
            .checked_mul(self.bits_per_pixel())?
            .checked_add(7)
            .map(|bits| bits / 8)
    }
}

#[cfg(any(feature = "jpegxr", test))]
fn normalize_jpegxr_output(buf: &mut [u8], layout: JpegxrPixelLayout) {
    match layout {
        JpegxrPixelLayout::Bgr8 => {
            for px in buf.as_chunks_mut::<3>().0 {
                px.swap(0, 2);
            }
        }
        JpegxrPixelLayout::Bgrx8 => {
            for px in buf.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        JpegxrPixelLayout::Bgra8 => {
            for px in buf.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        JpegxrPixelLayout::Other { .. } => {}
    }
}

// ---- CCITT fax compression ----

/// Decompress CCITT Group 3 (T.4) 1-bit fax compression.
///
/// `t4_options` is the TIFF T4Options tag (292; 0 when absent). Bit 0 selects
/// 2-dimensional Modified READ coding, where every row is preceded by an EOL
/// and a one-bit 1D/2D tag; otherwise rows are 1-dimensional Modified Huffman
/// with optional EOLs. EOLs are recognised with or without fill bits (bit 2),
/// as libtiff does. Bits are read most-significant-bit first (TIFF FillOrder
/// 1), and output pixels are packed one bit per pixel with white as 0 and
/// black as 1.
pub fn decompress_ccitt_group3(
    data: &[u8],
    width: u32,
    height: u32,
    t4_options: u32,
) -> Result<Vec<u8>> {
    let mode = if t4_options & 1 != 0 {
        CcittMode::Group3TwoD
    } else {
        CcittMode::Group3OneD
    };
    decompress_ccitt(data, width, height, mode)
}

/// Decompress TIFF Compression 2 (CCITT modified Huffman RLE): 1D T.4 rows
/// without EOL codes, each row starting on a byte boundary.
pub fn decompress_ccitt_rle(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    decompress_ccitt(data, width, height, CcittMode::Rle)
}

/// Decompress CCITT Group 4 (T.6) 1-bit fax compression.
///
/// This implements the two-dimensional T.6 mode used by TIFF Group 4 strips.
/// Bits are read most-significant-bit first (TIFF FillOrder 1), and output
/// pixels are packed one bit per pixel with white as 0 and black as 1.
pub fn decompress_ccitt_group4(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    decompress_ccitt(data, width, height, CcittMode::Group4)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CcittMode {
    /// T.4 Modified Huffman rows, optional (fill-bit padded) EOLs.
    Group3OneD,
    /// T.4 Modified READ: every row is preceded by EOL + 1D/2D tag bit.
    Group3TwoD,
    /// TIFF Compression 2: Modified Huffman rows aligned to bytes, no EOLs.
    Rle,
    /// T.6: every row is 2D coded against the previous row, no EOLs.
    Group4,
}

fn decompress_ccitt(data: &[u8], width: u32, height: u32, mode: CcittMode) -> Result<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }

    let row_bytes = width.div_ceil(8);
    let mut out = vec![0u8; row_bytes * height];
    let mut bits = MsbBitReader::new(data);
    // The reference line above the first row is all white (T.4 4.2.1.3.4).
    let mut reference = vec![false; width];

    for row in 0..height {
        let two_d_row = match mode {
            CcittMode::Group4 => true,
            CcittMode::Group3OneD | CcittMode::Rle => {
                bits.skip_ccitt_eols(false);
                false
            }
            CcittMode::Group3TwoD => match bits.skip_ccitt_eols(true) {
                // Tag bit 1: next row is 1D coded; 0: next row is 2D coded.
                Some(one_d) => !one_d,
                None => {
                    return Err(BioFormatsError::InvalidData(
                        "CCITT Group 3 2D: missing EOL before row".into(),
                    ))
                }
            },
        };
        if two_d_row && mode == CcittMode::Group3TwoD && row == 0 {
            return Err(BioFormatsError::InvalidData(
                "CCITT Group 3 2D: first row is not 1D coded".into(),
            ));
        }

        let mut coding = vec![false; width];
        let mut x = 0usize;
        let mut black = false;

        if !two_d_row {
            while x < width {
                let run = decode_ccitt_run_length(&mut bits, black, "CCITT Group 3")?;
                if run > width - x {
                    return Err(BioFormatsError::InvalidData(
                        "CCITT Group 3: run exceeds row width".into(),
                    ));
                }
                if black {
                    coding[x..x + run].fill(true);
                }
                x += run;
                black = !black;
            }
            if mode == CcittMode::Rle {
                bits.bit_pos = bits.bit_pos.div_ceil(8) * 8;
            }
        } else {
            // a0 starts on an imaginary white element just before the row, so
            // b1 may be at column 0; afterwards b1 must lie strictly right of a0.
            let mut row_start = true;
            while x < width {
                match decode_group4_mode(&mut bits)? {
                    Group4Mode::Pass => {
                        let (_, b2) =
                            group4_reference_changing_elements(&reference, x, row_start, black);
                        if black {
                            coding[x..b2].fill(true);
                        }
                        x = b2;
                    }
                    Group4Mode::Horizontal => {
                        let run1 = decode_ccitt_run_length(&mut bits, black, "CCITT Group 4")?;
                        let mid = x.checked_add(run1).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "CCITT Group 4: horizontal run overflows".into(),
                            )
                        })?;
                        if mid > width {
                            return Err(BioFormatsError::InvalidData(
                                "CCITT Group 4: horizontal run exceeds row width".into(),
                            ));
                        }
                        if black {
                            coding[x..mid].fill(true);
                        }

                        let run2 = decode_ccitt_run_length(&mut bits, !black, "CCITT Group 4")?;
                        let next = mid.checked_add(run2).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "CCITT Group 4: horizontal run overflows".into(),
                            )
                        })?;
                        if next > width {
                            return Err(BioFormatsError::InvalidData(
                                "CCITT Group 4: horizontal run exceeds row width".into(),
                            ));
                        }
                        if !black {
                            coding[mid..next].fill(true);
                        }
                        if next == x {
                            return Err(BioFormatsError::InvalidData(
                                "CCITT Group 4: horizontal mode made no progress".into(),
                            ));
                        }
                        x = next;
                    }
                    Group4Mode::Vertical(offset) => {
                        let (b1, _) =
                            group4_reference_changing_elements(&reference, x, row_start, black);
                        let a1 = b1 as isize + offset as isize;
                        if a1 < x as isize || a1 > width as isize {
                            return Err(BioFormatsError::InvalidData(
                                "CCITT Group 4: vertical run exceeds row width".into(),
                            ));
                        }
                        let next = a1 as usize;
                        if black {
                            coding[x..next].fill(true);
                        }
                        x = next;
                        black = !black;
                    }
                    Group4Mode::Extension => {
                        return Err(BioFormatsError::UnsupportedFormat(
                            "CCITT: uncompressed mode extension is not supported".into(),
                        ));
                    }
                }
                row_start = false;
            }
        }

        for (px, &is_black) in coding.iter().enumerate() {
            if is_black {
                out[row * row_bytes + px / 8] |= 0x80 >> (px % 8);
            }
        }
        reference = coding;
    }

    Ok(out)
}

// ---- Video codec stubs ----

const MAX_VIDEO_DECODE_BYTES: usize = 512 * 1024 * 1024;

fn checked_video_output_len(
    codec: &str,
    width: usize,
    height: usize,
    channels: usize,
) -> Result<usize> {
    let len = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(channels))
        .ok_or_else(|| {
            BioFormatsError::InvalidData(format!("{codec}: output byte count overflows"))
        })?;
    if len > MAX_VIDEO_DECODE_BYTES {
        return Err(BioFormatsError::InvalidData(format!(
            "{codec}: decoded frame is too large"
        )));
    }
    Ok(len)
}

/// Microsoft RLE8 video codec for indexed 8-bit AVI/BMP frames.
pub fn decompress_msrle(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    decompress_msrle_frame(data, width, height, None)
}

/// AVI delta commands leave skipped pixels from the previous frame intact.
pub(crate) fn decompress_msrle_frame(
    data: &[u8],
    width: u32,
    height: u32,
    previous: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Err(BioFormatsError::InvalidData(
            "MSRLE: width and height must be non-zero".into(),
        ));
    }

    let output_len = checked_video_output_len("MSRLE", width, height, 1)?;
    let mut out = match previous {
        Some(prev) if prev.len() == output_len => prev.to_vec(),
        _ => vec![0u8; output_len],
    };
    let mut x = 0usize;
    let mut y = height - 1;
    let mut i = 0usize;

    while i + 1 < data.len() {
        let count = data[i] as usize;
        let value = data[i + 1];
        i += 2;

        if count != 0 {
            if x + count > width {
                return Err(BioFormatsError::InvalidData(
                    "MSRLE: encoded run exceeds row width".into(),
                ));
            }
            let row = y * width;
            for px in &mut out[row + x..row + x + count] {
                *px = value;
            }
            x += count;
            continue;
        }

        match value {
            0 => {
                x = 0;
                if y == 0 {
                    break;
                }
                y -= 1;
            }
            1 => break,
            2 => {
                if i + 1 >= data.len() {
                    return Err(BioFormatsError::InvalidData(
                        "MSRLE: delta command missing offsets".into(),
                    ));
                }
                let dx = data[i] as usize;
                let dy = data[i + 1] as usize;
                i += 2;
                x = x.checked_add(dx).ok_or_else(|| {
                    BioFormatsError::InvalidData("MSRLE: delta x overflows".into())
                })?;
                y = y.checked_sub(dy).ok_or_else(|| {
                    BioFormatsError::InvalidData("MSRLE: delta y moves before first row".into())
                })?;
                if x > width {
                    return Err(BioFormatsError::InvalidData(
                        "MSRLE: delta moves past row width".into(),
                    ));
                }
            }
            n => {
                let n = n as usize;
                if i + n > data.len() {
                    return Err(BioFormatsError::InvalidData(
                        "MSRLE: absolute run overruns input".into(),
                    ));
                }
                if x + n > width {
                    return Err(BioFormatsError::InvalidData(
                        "MSRLE: absolute run exceeds row width".into(),
                    ));
                }
                let row = y * width;
                out[row + x..row + x + n].copy_from_slice(&data[i..i + n]);
                x += n;
                i += n;
                if n & 1 == 1 {
                    if i >= data.len() {
                        return Err(BioFormatsError::InvalidData(
                            "MSRLE: absolute run missing pad byte".into(),
                        ));
                    }
                    i += 1;
                }
            }
        }
    }

    Ok(out)
}

/// Microsoft Video 1 (MSVC / CRAM) codec.
///
/// Line-by-line port of `ome.codecs.MSVideoCodec.decompress` (wrapped by Java
/// `loci.formats.codec.MSVideoCodec`). Arguments mirror the Java
/// `CodecOptions` fields used there: `width`, `height`, `bitsPerSample` and
/// `previousImage`.
///
/// The image is divided into 4x4 blocks stored bottom-up. Each block is skip
/// (copied from `previous_image`; left black when there is none), 1-color,
/// 2-color or 8-color (each 2x2 quadrant has its own color pair).
///
/// Output (same shape as Java):
/// * 8 bits per sample: a top-down width*height palette-index plane.
/// * 16 bits per sample (RGB555): three top-down width*height planes (not
///   interleaved, matching AVIReader's `interleaved = bmpBitsPerPixel != 16`).
///   Deviation from Java, which returns the raw 5-bit values in B,G,R plane
///   order: planes are R,G,B and each 5-bit value is expanded to 8 bits as
///   `(v << 3) | (v >> 2)` (the RGB555->RGB24 expansion FFmpeg uses), so the
///   UINT8 samples cover the full 0..255 range.
///
/// `previous_image` is the previous decoded frame in this function's own
/// output layout (Java `options.previousImage`).
pub fn decompress_msvideo(
    data: &[u8],
    width: u32,
    height: u32,
    bits_per_sample: u32,
    previous_image: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Err(BioFormatsError::InvalidData(
            "MSVideo: width and height must be non-zero".into(),
        ));
    }
    if bits_per_sample != 8 && bits_per_sample != 16 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "MSVideo: unsupported bit depth {bits_per_sample} (only 8-bit and 16-bit are supported)"
        )));
    }
    let plane = checked_video_output_len("MSVideo", width, height, 1)?;
    checked_video_output_len("MSVideo", width, height, 3)?;
    let channels = if bits_per_sample == 8 { 1 } else { 3 };
    // A previous frame of the wrong size cannot be referenced.
    let previous_image = previous_image.filter(|p| p.len() >= plane * channels);

    let mut fp = 0usize; // in.getFilePointer()
    let overrun = || BioFormatsError::InvalidData("MSVideo: block data overruns input".into());
    let read_short = |fp: &mut usize| -> Result<u16> {
        let v = data
            .get(*fp..*fp + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .ok_or_else(overrun)?;
        *fp += 2;
        Ok(v)
    };

    // `x` and `y` are the lower-left corner of the current block; rows are
    // stored bottom-up, so `y` counts from the bottom of the image.
    let mut x = 0usize;
    let mut y = 0usize;
    // Write directly to the top-down output. Previously the 8-bit and
    // RGB555 scratch frames were both allocated and then flipped.
    let mut out = vec![0; plane * channels];
    let write = |out: &mut [u8], ndx: usize, color: u16| {
        if bits_per_sample == 8 {
            out[ndx] = color as u8;
        } else {
            for c in 0..3 {
                let v = ((color >> (10 - c * 5)) & 31) as u8;
                out[ndx + c * plane] = (v << 3) | (v >> 2);
            }
        }
    };

    while fp < data.len() && x < width && y < height {
        let a = data[fp] as u16;
        let b = data.get(fp + 1).copied().unwrap_or(0xff) as u16;
        fp += 2;
        if a == 0 && b == 0 && fp >= data.len() {
            break;
        }

        if (0x84..0x88).contains(&b) {
            // indicates that we are skipping some blocks
            let skip = (b - 0x84) as usize * 256 + a as usize;
            for _ in 0..skip {
                if let Some(prev) = previous_image {
                    let n = 4.min(width - x);
                    for row in y..(y + 4).min(height) {
                        let pos = (height - 1 - row) * width + x;
                        for c in 0..channels {
                            let start = c * plane + pos;
                            out[start..start + n].copy_from_slice(&prev[start..start + n]);
                        }
                    }
                }
                x += 4;
                if x >= width {
                    x = 0;
                    y += 4;
                }
            }
            continue;
        } else if b < 0x80 {
            // 2-color (or, for 16-bit, 8-color when bit 15 of the first color
            // is set) block; `b`/`a` hold the flag bits for the top/bottom rows.
            let mut colors = [0u16; 8];
            let eight_color = if bits_per_sample == 8 {
                let s = data.get(fp..fp + 2).ok_or_else(overrun)?;
                colors[0] = s[0] as u16;
                colors[1] = s[1] as u16;
                fp += 2;
                false
            } else {
                colors[0] = read_short(&mut fp)?;
                colors[1] = read_short(&mut fp)?;
                if colors[0] & 0x8000 == 0x8000 {
                    for c in colors.iter_mut().skip(2) {
                        *c = read_short(&mut fp)?;
                    }
                    true
                } else {
                    false
                }
            };
            for i in 0..4usize {
                for j in (0..4usize).rev() {
                    // Columns past the right edge are clipped (Java would wrap
                    // into the next row; MS Video 1 widths are multiples of 4).
                    if x + j >= width || y + 3 - i >= height {
                        continue;
                    }
                    let ndx = width * (height - 1 - (y + 3 - i)) + x + j;
                    let (first, second) = if !eight_color {
                        (colors[0], colors[1])
                    } else if j < 2 {
                        if i < 2 {
                            (colors[4], colors[5])
                        } else {
                            (colors[0], colors[1])
                        }
                    } else if i < 2 {
                        (colors[6], colors[7])
                    } else {
                        (colors[2], colors[3])
                    };
                    let flag = if i < 2 { b } else { a };
                    let bit = 1 << (4 - 4 * (i % 2) + j);
                    let color = if flag & bit == bit { first } else { second };
                    write(&mut out, ndx, color);
                }
            }
        } else if bits_per_sample == 8 && 0x90 <= b {
            // 8-bit 8-color block: four 2x2 quadrants, each with a color pair.
            // Java MSVideoCodec tests `0x90 < b`, treating 0x90 as a solid
            // block and desynchronising the rest of the frame; FFmpeg
            // (msvideo1.c) and the format use `byte_b >= 0x90`.
            let colors = data.get(fp..fp + 8).ok_or_else(overrun)?;
            fp += 8;
            for i in 0..4usize {
                for j in (0..4usize).rev() {
                    if x + j >= width || y + 3 - i >= height {
                        continue;
                    }
                    let ndx = width * (height - 1 - (y + 3 - i)) + x + j;
                    let (first, second) = if i < 2 {
                        if j < 2 {
                            (colors[4], colors[5])
                        } else {
                            (colors[6], colors[7])
                        }
                    } else if j < 2 {
                        (colors[0], colors[1])
                    } else {
                        (colors[2], colors[3])
                    };
                    let flag = if i < 2 { b } else { a };
                    let bit = 1 << (4 - 4 * (i % 2) + j);
                    out[ndx] = if flag & bit == bit { first } else { second };
                }
            }
        } else {
            // 1-color block: `a` (8-bit) or `b:a` (16-bit RGB555) fills it.
            for i in 0..4usize {
                for j in 0..4usize {
                    if x + j >= width || y + 3 - i >= height {
                        continue;
                    }
                    let ndx = width * (height - 1 - (y + 3 - i)) + x + j;
                    write(&mut out, ndx, (b << 8) | a);
                }
            }
        }
        x += 4;
        if x >= width {
            x = 0;
            y += 4;
        }
    }

    Ok(out)
}

/// Motion JPEG-B codec.
pub fn decompress_mjpb(_data: &[u8]) -> Result<Vec<u8>> {
    Err(BioFormatsError::UnsupportedFormat(
        "Motion JPEG-B codec not implemented: this checkout has no MJPB bitstream parser, ome-codecs source, or known-output fixture".into(),
    ))
}

/// QuickTime Animation/RLE codec.
///
/// This implements the byte-oriented packet form used by 8-bit indexed and
/// 16/24/32-bit RGB QuickTime Animation frames: a big-endian chunk header,
/// optional changed-line window, then per-line skip/literal/repeat opcodes.
/// Interframe unchanged pixels are returned as zero because this stateless
/// helper has no previous frame buffer.
pub fn decompress_qtrle(data: &[u8], width: u32, height: u32, bpp: u32) -> Result<Vec<u8>> {
    let (encoded_bytes_per_pixel, output_bytes_per_pixel) = match bpp {
        8 => (1usize, 1usize),
        16 => (2usize, 3usize),
        24 => (3usize, 3usize),
        32 => (4usize, 3usize),
        _ => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "QuickTime RLE: unsupported {bpp} bpp; only 8, 16, 24, and 32 bpp are implemented"
            )));
        }
    };

    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }

    let row_bytes = width.checked_mul(output_bytes_per_pixel).ok_or_else(|| {
        BioFormatsError::InvalidData("QuickTime RLE: row byte count overflows".into())
    })?;
    let out_len = row_bytes.checked_mul(height).ok_or_else(|| {
        BioFormatsError::InvalidData("QuickTime RLE: output byte count overflows".into())
    })?;

    if data.len() < 6 {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: chunk header is truncated".into(),
        ));
    }

    let chunk_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if chunk_size < 6 || chunk_size > data.len() {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: invalid chunk size".into(),
        ));
    }

    let mut i = 4usize;
    let header = read_qtrle_be_u16(data, &mut i)?;
    if header & !0x0008 != 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "QuickTime RLE: unsupported header flags 0x{header:04x}"
        )));
    }

    let (start_line, changed_lines) = if header & 0x0008 != 0 {
        let start_line = read_qtrle_be_u16(data, &mut i)? as usize;
        i = i.checked_add(2).ok_or_else(|| {
            BioFormatsError::InvalidData("QuickTime RLE: header offset overflows".into())
        })?;
        if i > chunk_size {
            return Err(BioFormatsError::InvalidData(
                "QuickTime RLE: changed-line header is truncated".into(),
            ));
        }
        let changed_lines = read_qtrle_be_u16(data, &mut i)? as usize;
        i = i.checked_add(2).ok_or_else(|| {
            BioFormatsError::InvalidData("QuickTime RLE: header offset overflows".into())
        })?;
        if i > chunk_size {
            return Err(BioFormatsError::InvalidData(
                "QuickTime RLE: changed-line header is truncated".into(),
            ));
        }
        (start_line, changed_lines)
    } else {
        (0, height)
    };

    let end_line = start_line.checked_add(changed_lines).ok_or_else(|| {
        BioFormatsError::InvalidData("QuickTime RLE: changed-line range overflows".into())
    })?;
    if end_line > height {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: changed-line range exceeds image height".into(),
        ));
    }

    let mut out = vec![0u8; out_len];
    for y in start_line..end_line {
        let initial_skip = read_qtrle_u8(data, &mut i, chunk_size)? as usize;
        if initial_skip == 0 {
            break; // end of frame, including an unchanged seven-byte packet
        }
        let mut x = initial_skip - 1;

        loop {
            let opcode = read_qtrle_i8(data, &mut i, chunk_size)?;
            match opcode {
                -1 => break,
                0 => {
                    let skip = read_qtrle_u8(data, &mut i, chunk_size)? as usize;
                    if skip == 0 {
                        return Err(BioFormatsError::InvalidData(
                            "QuickTime RLE: skip opcode underflows".into(),
                        ));
                    }
                    x = x.checked_add(skip - 1).ok_or_else(|| {
                        BioFormatsError::InvalidData("QuickTime RLE: skip overflows".into())
                    })?;
                    if x > width {
                        return Err(BioFormatsError::InvalidData(
                            "QuickTime RLE: skip exceeds row width".into(),
                        ));
                    }
                }
                n if n < 0 => {
                    let count = n.unsigned_abs() as usize;
                    let pixel = read_qtrle_pixel(data, &mut i, chunk_size, bpp)?;
                    write_qtrle_pixels(
                        &mut out,
                        y,
                        &mut x,
                        width,
                        row_bytes,
                        output_bytes_per_pixel,
                        count,
                        &pixel,
                    )?;
                }
                n => {
                    let count = n as usize;
                    let encoded_byte_count =
                        count.checked_mul(encoded_bytes_per_pixel).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "QuickTime RLE: literal byte count overflows".into(),
                            )
                        })?;
                    if i + encoded_byte_count > chunk_size {
                        return Err(BioFormatsError::InvalidData(
                            "QuickTime RLE: literal run overruns input".into(),
                        ));
                    }
                    let output_byte_count =
                        count.checked_mul(output_bytes_per_pixel).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "QuickTime RLE: literal byte count overflows".into(),
                            )
                        })?;
                    if x + count > width {
                        return Err(BioFormatsError::InvalidData(
                            "QuickTime RLE: literal run exceeds row width".into(),
                        ));
                    }
                    if bpp == 8 || bpp == 24 {
                        let dst = y * row_bytes + x * output_bytes_per_pixel;
                        out[dst..dst + output_byte_count]
                            .copy_from_slice(&data[i..i + encoded_byte_count]);
                        i += encoded_byte_count;
                        x += count;
                    } else {
                        for _ in 0..count {
                            let pixel = read_qtrle_pixel(data, &mut i, chunk_size, bpp)?;
                            write_qtrle_pixels(
                                &mut out,
                                y,
                                &mut x,
                                width,
                                row_bytes,
                                output_bytes_per_pixel,
                                1,
                                &pixel,
                            )?;
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Apple RPZA video codec.
///
/// RPZA stores RGB555 pixels in 4x4 blocks. QuickTime sample payloads begin
/// with a one-byte chunk marker followed by a 24-bit chunk length.
pub fn decompress_rpza(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    decompress_rpza_frame(data, width, height, &[])
}

pub(crate) fn decompress_rpza_frame(
    data: &[u8],
    width: u32,
    height: u32,
    prev: &[u8],
) -> Result<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    if data.len() < 4 {
        return Err(BioFormatsError::InvalidData(
            "RPZA: chunk header is truncated".into(),
        ));
    }

    let chunk_len = ((data[1] as usize) << 16) | ((data[2] as usize) << 8) | data[3] as usize;
    if chunk_len > data.len() {
        return Err(BioFormatsError::InvalidData(
            "RPZA: chunk length exceeds input".into(),
        ));
    }

    let output_len = checked_video_output_len("RPZA", width, height, 3)?;
    let mut out = if prev.len() == output_len {
        prev.to_vec()
    } else {
        vec![0u8; output_len]
    };
    let blocks_wide = width.div_ceil(4);
    let blocks_high = height.div_ceil(4);
    let total_blocks = blocks_wide
        .checked_mul(blocks_high)
        .ok_or_else(|| BioFormatsError::InvalidData("RPZA: block count overflows".into()))?;
    let mut block = 0usize;
    let mut i = 4usize;
    let end = chunk_len.max(4);

    while block < total_blocks && i < end {
        // An unprefixed block starts with a 15-bit color. The high bit
        // of the second color distinguishes indexed from literal pixels.
        let mut opcode = data[i];
        if opcode >= 0x80 {
            i += 1;
        } else if i + 2 < end && data[i + 2] & 0x80 != 0 {
            opcode = 0xc0;
        } else {
            if i + 32 > end {
                return Err(BioFormatsError::InvalidData(
                    "RPZA: literal block overruns input".into(),
                ));
            }
            let mut colors = [0u16; 16];
            for color in &mut colors {
                *color = read_rpza_be_u16(data, &mut i, end)?;
            }
            rpza_write_literal_block(&mut out, width, height, blocks_wide, block, &colors);
            block += 1;
            continue;
        }

        let count = ((opcode & 0x1f) as usize) + 1;
        if block + count > total_blocks {
            return Err(BioFormatsError::InvalidData(
                "RPZA: block run exceeds frame".into(),
            ));
        }

        match opcode & 0xe0 {
            0x80 => {
                block += count;
            }
            0xa0 => {
                let color = read_rpza_be_u16(data, &mut i, end)?;
                for _ in 0..count {
                    rpza_write_solid_block(&mut out, width, height, blocks_wide, block, color);
                    block += 1;
                }
            }
            0xc0 => {
                let color_a = read_rpza_be_u16(data, &mut i, end)?;
                let color_b = read_rpza_be_u16(data, &mut i, end)?;
                let colors = rpza_four_color_table(color_a, color_b);
                for _ in 0..count {
                    if i + 4 > end {
                        return Err(BioFormatsError::InvalidData(
                            "RPZA: four-color block overruns input".into(),
                        ));
                    }
                    let indices = [data[i], data[i + 1], data[i + 2], data[i + 3]];
                    i += 4;
                    rpza_write_indexed_block(
                        &mut out,
                        width,
                        height,
                        blocks_wide,
                        block,
                        &colors,
                        &indices,
                    );
                    block += 1;
                }
            }
            _ => {
                return Err(BioFormatsError::InvalidData(format!(
                    "RPZA: unsupported opcode 0x{opcode:02x}"
                )));
            }
        }
    }

    Ok(out)
}

// ---- Niche codec stubs ----

/// Nikon NEF compression.
pub fn decompress_nikon(data: &[u8], width: u32, height: u32, bpp: u32) -> Result<Vec<u8>> {
    Err(BioFormatsError::UnsupportedFormat(format!(
        "Nikon NEF compression 34713 requires Nikon maker-note IFD tag 150 metadata \
         (vPredictor, curve, split, lossless flag, and compressed strip byte count/maxBytes) \
         plus a dedicated decoder; generic TIFF strip geometry is insufficient for \
         {width}x{height} at {bpp} bpp with {} compressed bytes",
        data.len()
    )))
}

/// LZO1X decompression.
///
/// This decodes the raw LZO1X block format used inside container codecs. It
/// does not parse lzop file headers.
pub fn decompress_lzo(data: &[u8]) -> Result<Vec<u8>> {
    decompress_lzo_with_consumed(data).map(|(out, _)| out)
}

/// LZO1X decompression that also reports how many input bytes were consumed.
///
/// Returns the decoded bytes plus the number of bytes read from `data` up to
/// and including the LZO1X end marker. This is needed by container formats
/// (e.g. Volocity clipping planes) that pack multiple raw LZO1X blocks
/// back-to-back and must advance the input cursor past each decoded block.
pub fn decompress_lzo_with_consumed(data: &[u8]) -> Result<(Vec<u8>, usize)> {
    let mut decoder = Lzo1xDecoder::new(data);
    let out = decoder.decode()?;
    Ok((out, decoder.ip))
}

/// Standard Base64 decoding.
pub fn codec_base64_decode(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => continue,
        };
        buf = (buf << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// Standalone Huffman codec.
pub fn decompress_huffman(_data: &[u8]) -> Result<Vec<u8>> {
    Err(BioFormatsError::UnsupportedFormat(
        "Standalone Huffman codec not yet implemented".into(),
    ))
}

fn read_qtrle_be_u16(data: &[u8], i: &mut usize) -> Result<u16> {
    if *i + 2 > data.len() {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: truncated 16-bit field".into(),
        ));
    }
    let value = u16::from_be_bytes([data[*i], data[*i + 1]]);
    *i += 2;
    Ok(value)
}

fn read_qtrle_u8(data: &[u8], i: &mut usize, limit: usize) -> Result<u8> {
    if *i >= limit {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: packet overruns chunk".into(),
        ));
    }
    let value = data[*i];
    *i += 1;
    Ok(value)
}

fn read_qtrle_i8(data: &[u8], i: &mut usize, limit: usize) -> Result<i8> {
    Ok(read_qtrle_u8(data, i, limit)? as i8)
}

fn read_qtrle_pixel(data: &[u8], i: &mut usize, limit: usize, bpp: u32) -> Result<[u8; 3]> {
    match bpp {
        8 => Ok([read_qtrle_u8(data, i, limit)?, 0, 0]),
        16 => {
            let value = read_qtrle_be_u16_limited(data, i, limit)?;
            Ok(rpza_rgb555_to_rgb24(value))
        }
        24 => {
            if *i + 3 > limit {
                return Err(BioFormatsError::InvalidData(
                    "QuickTime RLE: pixel overruns chunk".into(),
                ));
            }
            let pixel = [data[*i], data[*i + 1], data[*i + 2]];
            *i += 3;
            Ok(pixel)
        }
        32 => {
            if *i + 4 > limit {
                return Err(BioFormatsError::InvalidData(
                    "QuickTime RLE: pixel overruns chunk".into(),
                ));
            }
            let pixel = [data[*i + 1], data[*i + 2], data[*i + 3]];
            *i += 4;
            Ok(pixel)
        }
        _ => unreachable!("validated QTRLE depth"),
    }
}

fn read_qtrle_be_u16_limited(data: &[u8], i: &mut usize, limit: usize) -> Result<u16> {
    if *i + 2 > limit {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: pixel overruns chunk".into(),
        ));
    }
    let value = u16::from_be_bytes([data[*i], data[*i + 1]]);
    *i += 2;
    Ok(value)
}

struct Lzo1xDecoder<'a> {
    input: &'a [u8],
    ip: usize,
    output: Vec<u8>,
}

impl<'a> Lzo1xDecoder<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            ip: 0,
            output: Vec::new(),
        }
    }

    // Control flow of lzo1x_decompress (lzo1x_d.ch), as ported by Java's
    // LZOCodec: a token below 16 is a literal run only at the top of the
    // loop; after a literal run it is a 3-byte match 0x801+ back, and after
    // a match with trailing literals it is a 2-byte M1 match.
    fn decode(&mut self) -> Result<Vec<u8>> {
        enum State {
            Loop,
            FirstLiteralRun,
            Match(usize),
            MatchDone,
            MatchNext(usize),
        }
        if self.input.is_empty() {
            return Ok(Vec::new());
        }

        let mut state = State::Loop;
        if self.input[0] > 17 {
            self.ip = 1;
            let t = self.input[0] as usize - 17;
            if t < 4 {
                state = State::MatchNext(t);
            } else {
                self.copy_literals(t)?;
                state = State::FirstLiteralRun;
            }
        }

        loop {
            state = match state {
                State::Loop => {
                    let t = self.read_u8()? as usize;
                    if t >= 16 {
                        State::Match(t)
                    } else {
                        let len = if t == 0 { self.extended_len(15)? } else { t } + 3;
                        self.copy_literals(len)?;
                        State::FirstLiteralRun
                    }
                }
                State::FirstLiteralRun => {
                    let t = self.read_u8()? as usize;
                    if t >= 16 {
                        State::Match(t)
                    } else {
                        let offset = 0x0801 + (t >> 2) + ((self.read_u8()? as usize) << 2);
                        self.copy_match(offset, 3)?;
                        State::MatchDone
                    }
                }
                State::Match(t) => {
                    let (offset, len) = if t >= 64 {
                        let offset = 1 + ((t >> 2) & 0x07) + ((self.read_u8()? as usize) << 3);
                        (offset, (t >> 5) + 1)
                    } else if t >= 32 {
                        let len = t & 0x1f;
                        let len = if len == 0 {
                            self.extended_len(31)?
                        } else {
                            len
                        } + 2;
                        (1 + (self.read_le_u16()? as usize >> 2), len)
                    } else if t >= 16 {
                        let len = t & 0x07;
                        let len = if len == 0 { self.extended_len(7)? } else { len } + 2;
                        let offset = ((t & 0x08) << 11) + (self.read_le_u16()? as usize >> 2);
                        if offset == 0 {
                            // End-of-stream marker (0x11 0x00 0x00). The stream is
                            // complete; stop here and leave `ip` positioned just past
                            // the marker regardless of any trailing bytes, so callers
                            // that pack blocks back-to-back (e.g. Volocity clipping
                            // planes, which skip a 4-byte trailer between blocks) can
                            // resume decoding from `decoder.ip`. Java's LZOCodec also
                            // terminates at the marker and ignores trailing input.
                            return Ok(std::mem::take(&mut self.output));
                        }
                        (offset + 0x4000, len)
                    } else {
                        (1 + (t >> 2) + ((self.read_u8()? as usize) << 2), 2)
                    };
                    self.copy_match(offset, len)?;
                    State::MatchDone
                }
                State::MatchDone => match self.input[self.ip - 2] & 0x03 {
                    0 => State::Loop,
                    t => State::MatchNext(t as usize),
                },
                State::MatchNext(t) => {
                    self.copy_literals(t)?;
                    State::Match(self.read_u8()? as usize)
                }
            };
        }
    }

    fn read_u8(&mut self) -> Result<u8> {
        if self.ip >= self.input.len() {
            return Err(BioFormatsError::InvalidData(
                "LZO1X: truncated input".into(),
            ));
        }
        let value = self.input[self.ip];
        self.ip += 1;
        Ok(value)
    }

    fn read_le_u16(&mut self) -> Result<u16> {
        if self.ip + 2 > self.input.len() {
            return Err(BioFormatsError::InvalidData(
                "LZO1X: truncated 16-bit match offset".into(),
            ));
        }
        let value = u16::from_le_bytes([self.input[self.ip], self.input[self.ip + 1]]);
        self.ip += 2;
        Ok(value)
    }

    fn extended_len(&mut self, base: usize) -> Result<usize> {
        let mut len = base;
        while self.ip < self.input.len() && self.input[self.ip] == 0 {
            len = len.checked_add(255).ok_or_else(|| {
                BioFormatsError::InvalidData("LZO1X: length overflows usize".into())
            })?;
            self.ip += 1;
        }
        let extra = self.read_u8()? as usize;
        len.checked_add(extra)
            .ok_or_else(|| BioFormatsError::InvalidData("LZO1X: length overflows usize".into()))
    }

    fn copy_literals(&mut self, len: usize) -> Result<()> {
        if self.ip + len > self.input.len() {
            return Err(BioFormatsError::InvalidData(
                "LZO1X: literal run overruns input".into(),
            ));
        }
        self.output
            .extend_from_slice(&self.input[self.ip..self.ip + len]);
        self.ip += len;
        Ok(())
    }

    fn copy_match(&mut self, offset: usize, len: usize) -> Result<()> {
        if offset == 0 || offset > self.output.len() {
            return Err(BioFormatsError::InvalidData(
                "LZO1X: invalid match back-reference".into(),
            ));
        }
        let start = self.output.len() - offset;
        if len <= offset {
            self.output.extend_from_within(start..start + len);
        } else {
            for i in 0..len {
                let value = self.output[start + i];
                self.output.push(value);
            }
        }
        Ok(())
    }
}

fn write_qtrle_pixels(
    out: &mut [u8],
    y: usize,
    x: &mut usize,
    width: usize,
    row_bytes: usize,
    bytes_per_pixel: usize,
    count: usize,
    pixel: &[u8],
) -> Result<()> {
    if *x + count > width {
        return Err(BioFormatsError::InvalidData(
            "QuickTime RLE: repeat run exceeds row width".into(),
        ));
    }

    let mut dst = y * row_bytes + *x * bytes_per_pixel;
    for _ in 0..count {
        out[dst..dst + bytes_per_pixel].copy_from_slice(&pixel[..bytes_per_pixel]);
        dst += bytes_per_pixel;
    }
    *x += count;
    Ok(())
}

fn read_rpza_be_u16(data: &[u8], i: &mut usize, limit: usize) -> Result<u16> {
    if *i + 2 > limit {
        return Err(BioFormatsError::InvalidData(
            "RPZA: truncated 16-bit color".into(),
        ));
    }
    let value = u16::from_be_bytes([data[*i], data[*i + 1]]);
    *i += 2;
    Ok(value)
}

fn rpza_rgb555_to_rgb24(color: u16) -> [u8; 3] {
    let r = ((color >> 10) & 0x1f) as u8;
    let g = ((color >> 5) & 0x1f) as u8;
    let b = (color & 0x1f) as u8;
    [
        (r << 3) | (r >> 2),
        (g << 3) | (g >> 2),
        (b << 3) | (b >> 2),
    ]
}

fn rpza_four_color_table(color_a: u16, color_b: u16) -> [[u8; 3]; 4] {
    let mut colors = [[0u8; 3]; 4];
    colors[3] = rpza_rgb555_to_rgb24(color_a);
    colors[0] = rpza_rgb555_to_rgb24(color_b);

    for component in 0..3 {
        let shift = 10 - component * 5;
        let a = ((color_a >> shift) & 0x1f) as u32;
        let b = ((color_b >> shift) & 0x1f) as u32;
        let c1 = ((11 * a + 21 * b) >> 5) as u8;
        let c2 = ((21 * a + 11 * b) >> 5) as u8;
        colors[1][component] = (c1 << 3) | (c1 >> 2);
        colors[2][component] = (c2 << 3) | (c2 >> 2);
    }

    colors
}

fn rpza_write_rgb(
    out: &mut [u8],
    width: usize,
    height: usize,
    block_x: usize,
    block_y: usize,
    px: usize,
    py: usize,
    rgb: [u8; 3],
) {
    let x = block_x * 4 + px;
    let y = block_y * 4 + py;
    if x >= width || y >= height {
        return;
    }
    let offset = (y * width + x) * 3;
    out[offset..offset + 3].copy_from_slice(&rgb);
}

fn rpza_write_solid_block(
    out: &mut [u8],
    width: usize,
    height: usize,
    blocks_wide: usize,
    block: usize,
    color: u16,
) {
    let block_x = block % blocks_wide;
    let block_y = block / blocks_wide;
    let rgb = rpza_rgb555_to_rgb24(color);
    for py in 0..4 {
        for px in 0..4 {
            rpza_write_rgb(out, width, height, block_x, block_y, px, py, rgb);
        }
    }
}

fn rpza_write_literal_block(
    out: &mut [u8],
    width: usize,
    height: usize,
    blocks_wide: usize,
    block: usize,
    colors: &[u16; 16],
) {
    let block_x = block % blocks_wide;
    let block_y = block / blocks_wide;
    for py in 0..4 {
        for px in 0..4 {
            let rgb = rpza_rgb555_to_rgb24(colors[py * 4 + px]);
            rpza_write_rgb(out, width, height, block_x, block_y, px, py, rgb);
        }
    }
}

fn rpza_write_indexed_block(
    out: &mut [u8],
    width: usize,
    height: usize,
    blocks_wide: usize,
    block: usize,
    colors: &[[u8; 3]; 4],
    indices: &[u8; 4],
) {
    let block_x = block % blocks_wide;
    let block_y = block / blocks_wide;
    for (py, &row) in indices.iter().enumerate() {
        for px in 0..4 {
            let index = ((row >> (6 - px * 2)) & 0x03) as usize;
            rpza_write_rgb(out, width, height, block_x, block_y, px, py, colors[index]);
        }
    }
}

#[derive(Clone)]
struct MsbBitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> MsbBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u16> {
        if self.bit_pos >= self.data.len() * 8 {
            return Err(BioFormatsError::InvalidData(
                "CCITT Group 3: truncated bitstream".into(),
            ));
        }
        let byte = self.data[self.bit_pos / 8];
        let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
        self.bit_pos += 1;
        Ok(bit as u16)
    }

    fn peek_bits(&self, len: usize) -> Option<u16> {
        if self.bit_pos + len > self.data.len() * 8 {
            return None;
        }
        let mut code = 0u16;
        for bit in 0..len {
            let pos = self.bit_pos + bit;
            let byte = self.data[pos / 8];
            code = (code << 1) | ((byte >> (7 - (pos % 8))) & 1) as u16;
        }
        Some(code)
    }

    fn skip_bits(&mut self, len: usize) {
        self.bit_pos += len;
    }

    /// Skip any EOL codes (11 or more zero bits, so fill bits are accepted,
    /// followed by a one bit). With `two_d`, each EOL is followed by a 1D/2D
    /// tag bit. Returns the last tag bit (true = 1D; always true without
    /// `two_d`), or `None` when no EOL was present.
    fn skip_ccitt_eols(&mut self, two_d: bool) -> Option<bool> {
        let mut tag = None;
        loop {
            let mut zeros = 0usize;
            while self.peek_bits_at(zeros) == Some(0) {
                zeros += 1;
            }
            if zeros < 11 || self.peek_bits_at(zeros).is_none() {
                return tag;
            }
            if two_d {
                match self.peek_bits_at(zeros + 1) {
                    Some(bit) => {
                        self.skip_bits(zeros + 2);
                        tag = Some(bit == 1);
                    }
                    None => return tag,
                }
            } else {
                self.skip_bits(zeros + 1);
                tag = Some(true);
            }
        }
    }

    fn peek_bits_at(&self, offset: usize) -> Option<u8> {
        let pos = self.bit_pos + offset;
        if pos >= self.data.len() * 8 {
            return None;
        }
        Some((self.data[pos / 8] >> (7 - (pos % 8))) & 1)
    }
}

enum CcittCode {
    Run(u16),
    Eol,
}

enum Group4Mode {
    Pass,
    Horizontal,
    Vertical(i8),
    Extension,
}

fn decode_group4_mode(bits: &mut MsbBitReader<'_>) -> Result<Group4Mode> {
    if bits.peek_bits(1) == Some(0b1) {
        bits.skip_bits(1);
        return Ok(Group4Mode::Vertical(0));
    }
    if bits.peek_bits(3) == Some(0b011) {
        bits.skip_bits(3);
        return Ok(Group4Mode::Vertical(1));
    }
    if bits.peek_bits(3) == Some(0b010) {
        bits.skip_bits(3);
        return Ok(Group4Mode::Vertical(-1));
    }
    if bits.peek_bits(3) == Some(0b001) {
        bits.skip_bits(3);
        return Ok(Group4Mode::Horizontal);
    }
    if bits.peek_bits(4) == Some(0b0001) {
        bits.skip_bits(4);
        return Ok(Group4Mode::Pass);
    }
    if bits.peek_bits(6) == Some(0b000011) {
        bits.skip_bits(6);
        return Ok(Group4Mode::Vertical(2));
    }
    if bits.peek_bits(6) == Some(0b000010) {
        bits.skip_bits(6);
        return Ok(Group4Mode::Vertical(-2));
    }
    if bits.peek_bits(7) == Some(0b0000011) {
        bits.skip_bits(7);
        return Ok(Group4Mode::Vertical(3));
    }
    if bits.peek_bits(7) == Some(0b0000010) {
        bits.skip_bits(7);
        return Ok(Group4Mode::Vertical(-3));
    }
    if bits.peek_bits(7) == Some(0b0000001) {
        bits.skip_bits(7);
        return Ok(Group4Mode::Extension);
    }

    Err(BioFormatsError::InvalidData(
        "CCITT Group 4: invalid two-dimensional mode code".into(),
    ))
}

/// Find b1 (first changing element of the reference line right of a0 = `x`
/// with the colour opposite to a0's) and b2 (the next changing element after
/// b1). At the start of a row a0 is the imaginary element before column 0, so
/// a changing element at column 0 itself is eligible.
fn group4_reference_changing_elements(
    reference: &[bool],
    x: usize,
    row_start: bool,
    current_black: bool,
) -> (usize, usize) {
    let start = if row_start { x } else { x + 1 };
    let b1 = group4_next_transition_to(reference, start, !current_black);
    let b2 = if b1 >= reference.len() {
        reference.len()
    } else {
        group4_next_transition_to(reference, b1 + 1, current_black)
    };
    (b1, b2)
}

fn group4_next_transition_to(reference: &[bool], start: usize, color: bool) -> usize {
    if start >= reference.len() {
        return reference.len();
    }

    let mut previous = if start == 0 {
        false
    } else {
        reference[start - 1]
    };
    for (offset, &pixel) in reference[start..].iter().enumerate() {
        if pixel != previous && pixel == color {
            return start + offset;
        }
        previous = pixel;
    }
    reference.len()
}

fn decode_ccitt_run_length(
    bits: &mut MsbBitReader<'_>,
    black: bool,
    context: &str,
) -> Result<usize> {
    let mut run = 0usize;
    loop {
        match decode_ccitt_run(bits, black)? {
            CcittCode::Run(len) => {
                run += len as usize;
                if len < 64 {
                    return Ok(run);
                }
            }
            CcittCode::Eol => {
                return Err(BioFormatsError::InvalidData(format!(
                    "{context}: unexpected EOL code"
                )));
            }
        }
    }
}

fn decode_ccitt_run(bits: &mut MsbBitReader<'_>, black: bool) -> Result<CcittCode> {
    let table = if black {
        CCITT_BLACK_CODES
    } else {
        CCITT_WHITE_CODES
    };
    let mut code = 0u16;
    for len in 1..=13 {
        code = (code << 1) | bits.read_bit()?;
        if len == 12 && code == 0b0000_0000_0001 {
            return Ok(CcittCode::Eol);
        }
        if let Some((_, _, run)) = table
            .iter()
            .find(|(code_len, table_code, _)| *code_len == len && *table_code == code)
        {
            return Ok(CcittCode::Run(*run));
        }
    }

    Err(BioFormatsError::InvalidData(
        "CCITT Group 3: invalid Huffman code".into(),
    ))
}

const CCITT_WHITE_CODES: &[(u8, u16, u16)] = &[
    (8, 0b00110101, 0),
    (6, 0b000111, 1),
    (4, 0b0111, 2),
    (4, 0b1000, 3),
    (4, 0b1011, 4),
    (4, 0b1100, 5),
    (4, 0b1110, 6),
    (4, 0b1111, 7),
    (5, 0b10011, 8),
    (5, 0b10100, 9),
    (5, 0b00111, 10),
    (5, 0b01000, 11),
    (6, 0b001000, 12),
    (6, 0b000011, 13),
    (6, 0b110100, 14),
    (6, 0b110101, 15),
    (6, 0b101010, 16),
    (6, 0b101011, 17),
    (7, 0b0100111, 18),
    (7, 0b0001100, 19),
    (7, 0b0001000, 20),
    (7, 0b0010111, 21),
    (7, 0b0000011, 22),
    (7, 0b0000100, 23),
    (7, 0b0101000, 24),
    (7, 0b0101011, 25),
    (7, 0b0010011, 26),
    (7, 0b0100100, 27),
    (7, 0b0011000, 28),
    (8, 0b00000010, 29),
    (8, 0b00000011, 30),
    (8, 0b00011010, 31),
    (8, 0b00011011, 32),
    (8, 0b00010010, 33),
    (8, 0b00010011, 34),
    (8, 0b00010100, 35),
    (8, 0b00010101, 36),
    (8, 0b00010110, 37),
    (8, 0b00010111, 38),
    (8, 0b00101000, 39),
    (8, 0b00101001, 40),
    (8, 0b00101010, 41),
    (8, 0b00101011, 42),
    (8, 0b00101100, 43),
    (8, 0b00101101, 44),
    (8, 0b00000100, 45),
    (8, 0b00000101, 46),
    (8, 0b00001010, 47),
    (8, 0b00001011, 48),
    (8, 0b01010010, 49),
    (8, 0b01010011, 50),
    (8, 0b01010100, 51),
    (8, 0b01010101, 52),
    (8, 0b00100100, 53),
    (8, 0b00100101, 54),
    (8, 0b01011000, 55),
    (8, 0b01011001, 56),
    (8, 0b01011010, 57),
    (8, 0b01011011, 58),
    (8, 0b01001010, 59),
    (8, 0b01001011, 60),
    (8, 0b00110010, 61),
    (8, 0b00110011, 62),
    (8, 0b00110100, 63),
    (5, 0b11011, 64),
    (5, 0b10010, 128),
    (6, 0b010111, 192),
    (7, 0b0110111, 256),
    (8, 0b00110110, 320),
    (8, 0b00110111, 384),
    (8, 0b01100100, 448),
    (8, 0b01100101, 512),
    (8, 0b01101000, 576),
    (8, 0b01100111, 640),
    (9, 0b011001100, 704),
    (9, 0b011001101, 768),
    (9, 0b011010010, 832),
    (9, 0b011010011, 896),
    (9, 0b011010100, 960),
    (9, 0b011010101, 1024),
    (9, 0b011010110, 1088),
    (9, 0b011010111, 1152),
    (9, 0b011011000, 1216),
    (9, 0b011011001, 1280),
    (9, 0b011011010, 1344),
    (9, 0b011011011, 1408),
    (9, 0b010011000, 1472),
    (9, 0b010011001, 1536),
    (9, 0b010011010, 1600),
    (6, 0b011000, 1664),
    (9, 0b010011011, 1728),
    // Extended make-up codes shared by white and black runs (T.4 Table 3b).
    (11, 0b00000001000, 1792),
    (11, 0b00000001100, 1856),
    (11, 0b00000001101, 1920),
    (12, 0b000000010010, 1984),
    (12, 0b000000010011, 2048),
    (12, 0b000000010100, 2112),
    (12, 0b000000010101, 2176),
    (12, 0b000000010110, 2240),
    (12, 0b000000010111, 2304),
    (12, 0b000000011100, 2368),
    (12, 0b000000011101, 2432),
    (12, 0b000000011110, 2496),
    (12, 0b000000011111, 2560),
];

const CCITT_BLACK_CODES: &[(u8, u16, u16)] = &[
    (10, 0b0000110111, 0),
    (3, 0b010, 1),
    (2, 0b11, 2),
    (2, 0b10, 3),
    (3, 0b011, 4),
    (4, 0b0011, 5),
    (4, 0b0010, 6),
    (5, 0b00011, 7),
    (6, 0b000101, 8),
    (6, 0b000100, 9),
    (7, 0b0000100, 10),
    (7, 0b0000101, 11),
    (7, 0b0000111, 12),
    (8, 0b00000100, 13),
    (8, 0b00000111, 14),
    (9, 0b000011000, 15),
    (10, 0b0000010111, 16),
    (10, 0b0000011000, 17),
    (10, 0b0000001000, 18),
    (11, 0b00001100111, 19),
    (11, 0b00001101000, 20),
    (11, 0b00001101100, 21),
    (11, 0b00000110111, 22),
    (11, 0b00000101000, 23),
    (11, 0b00000010111, 24),
    (11, 0b00000011000, 25),
    (12, 0b000011001010, 26),
    (12, 0b000011001011, 27),
    (12, 0b000011001100, 28),
    (12, 0b000011001101, 29),
    (12, 0b000001101000, 30),
    (12, 0b000001101001, 31),
    (12, 0b000001101010, 32),
    (12, 0b000001101011, 33),
    (12, 0b000011010010, 34),
    (12, 0b000011010011, 35),
    (12, 0b000011010100, 36),
    (12, 0b000011010101, 37),
    (12, 0b000011010110, 38),
    (12, 0b000011010111, 39),
    (12, 0b000001101100, 40),
    (12, 0b000001101101, 41),
    (12, 0b000011011010, 42),
    (12, 0b000011011011, 43),
    (12, 0b000001010100, 44),
    (12, 0b000001010101, 45),
    (12, 0b000001010110, 46),
    (12, 0b000001010111, 47),
    (12, 0b000001100100, 48),
    (12, 0b000001100101, 49),
    (12, 0b000001010010, 50),
    (12, 0b000001010011, 51),
    (12, 0b000000100100, 52),
    (12, 0b000000110111, 53),
    (12, 0b000000111000, 54),
    (12, 0b000000100111, 55),
    (12, 0b000000101000, 56),
    (12, 0b000001011000, 57),
    (12, 0b000001011001, 58),
    (12, 0b000000101011, 59),
    (12, 0b000000101100, 60),
    (12, 0b000001011010, 61),
    (12, 0b000001100110, 62),
    (12, 0b000001100111, 63),
    (10, 0b0000001111, 64),
    (12, 0b000011001000, 128),
    (12, 0b000011001001, 192),
    (12, 0b000001011011, 256),
    (12, 0b000000110011, 320),
    (12, 0b000000110100, 384),
    (12, 0b000000110101, 448),
    (13, 0b0000001101100, 512),
    (13, 0b0000001101101, 576),
    (13, 0b0000001001010, 640),
    (13, 0b0000001001011, 704),
    (13, 0b0000001001100, 768),
    (13, 0b0000001001101, 832),
    (13, 0b0000001110010, 896),
    (13, 0b0000001110011, 960),
    (13, 0b0000001110100, 1024),
    (13, 0b0000001110101, 1088),
    (13, 0b0000001110110, 1152),
    (13, 0b0000001110111, 1216),
    (13, 0b0000001010010, 1280),
    (13, 0b0000001010011, 1344),
    (13, 0b0000001010100, 1408),
    (13, 0b0000001010101, 1472),
    (13, 0b0000001011010, 1536),
    (13, 0b0000001011011, 1600),
    (13, 0b0000001100100, 1664),
    (13, 0b0000001100101, 1728),
    (11, 0b00000001000, 1792),
    (11, 0b00000001100, 1856),
    (11, 0b00000001101, 1920),
    (12, 0b000000010010, 1984),
    (12, 0b000000010011, 2048),
    (12, 0b000000010100, 2112),
    (12, 0b000000010101, 2176),
    (12, 0b000000010110, 2240),
    (12, 0b000000010111, 2304),
    (12, 0b000000011100, 2368),
    (12, 0b000000011101, 2432),
    (12, 0b000000011110, 2496),
    (12, 0b000000011111, 2560),
];

/// Apply TIFF horizontal differencing predictor (predictor = 2).
/// Modifies `data` in-place. `samples_per_pixel` is the number of components.
pub fn undo_horizontal_differencing(data: &mut [u8], samples_per_pixel: usize) {
    if samples_per_pixel == 0 || data.len() < samples_per_pixel * 2 {
        return;
    }
    for i in samples_per_pixel..data.len() {
        data[i] = data[i].wrapping_add(data[i - samples_per_pixel]);
    }
}

/// Apply TIFF horizontal differencing predictor for 16-bit samples.
pub fn undo_horizontal_differencing_u16(data: &mut [u16], samples_per_pixel: usize) {
    if samples_per_pixel == 0 || data.len() < samples_per_pixel * 2 {
        return;
    }
    for i in samples_per_pixel..data.len() {
        data[i] = data[i].wrapping_add(data[i - samples_per_pixel]);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Cinepak ("cvid") video codec
// ───────────────────────────────────────────────────────────────────────────

/// One Cinepak codebook (256 entries). Each entry holds a decoded 4x4 block's
/// four corner colors as RGB (V4) or the single replicated color (V1).
#[derive(Clone)]
struct CinepakCodebook {
    /// Per-entry RGB for the four sub-quadrants: [tl, tr, bl, br], each [r,g,b].
    entries: Vec<[[u8; 3]; 4]>,
}

impl CinepakCodebook {
    fn new() -> Self {
        CinepakCodebook {
            entries: vec![[[0u8; 3]; 4]; 256],
        }
    }
}

#[inline]
fn cinepak_yuv_to_rgb(y: u8, u: i8, v: i8) -> [u8; 3] {
    // YUV -> RGB per the FFmpeg/Bio-Formats Cinepak convention.
    let y = y as i32;
    let u = u as i32;
    let v = v as i32;
    let r = (y + (v * 2)).clamp(0, 255) as u8;
    let g = (y - (u / 2) - v).clamp(0, 255) as u8;
    let b = (y + (u * 2)).clamp(0, 255) as u8;
    [r, g, b]
}

#[inline]
fn rd_be_u16(data: &[u8], i: usize) -> Result<u16> {
    data.get(i..i + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| BioFormatsError::Codec("Cinepak: truncated stream".into()))
}

/// Decode a codebook chunk. `is_v4` selects 6-byte (luma+chroma) entries; when
/// `grayscale` only the 4 luma bytes are present (V1 uses 6 or 4 likewise).
/// `detail` (0x2200/0x2300) chunks update only entries flagged in a bit vector.
fn cinepak_read_codebook(
    book: &mut CinepakCodebook,
    data: &[u8],
    mut pos: usize,
    end: usize,
    grayscale: bool,
    detail: bool,
) -> Result<()> {
    let entry_size = if grayscale { 4 } else { 6 };
    let mut index = 0usize;
    let mut flag = 0u32;
    let mut flag_bits = 0u32;
    while index < 256 && pos < end {
        let update = if detail {
            if flag_bits == 0 {
                if pos + 4 > end {
                    break;
                }
                flag = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                pos += 4;
                flag_bits = 32;
            }
            flag_bits -= 1;
            (flag >> flag_bits) & 1 == 1
        } else {
            true
        };

        if update {
            if pos + entry_size > end {
                break;
            }
            let y = [data[pos], data[pos + 1], data[pos + 2], data[pos + 3]];
            let (u, v) = if grayscale {
                (0i8, 0i8)
            } else {
                (data[pos + 4] as i8, data[pos + 5] as i8)
            };
            pos += entry_size;
            book.entries[index] = [
                cinepak_yuv_to_rgb(y[0], u, v),
                cinepak_yuv_to_rgb(y[1], u, v),
                cinepak_yuv_to_rgb(y[2], u, v),
                cinepak_yuv_to_rgb(y[3], u, v),
            ];
        }
        index += 1;
    }
    Ok(())
}

/// Write a single 4x4 macroblock from a V1 codebook entry (one color upscaled
/// to the four 2x2 quadrants). `mb_x`,`mb_y` are pixel coordinates of the top-
/// left corner.
#[allow(clippy::too_many_arguments)]
fn cinepak_put_v1(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    mb_x: usize,
    mb_y: usize,
    e: &[[u8; 3]; 4],
) {
    // V1: each of the four codebook colors fills a 2x2 quadrant.
    for q in 0..4 {
        let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
        let rgb = e[q];
        for dy in 0..2usize {
            for dx in 0..2usize {
                cinepak_set_pixel(
                    out,
                    width,
                    height,
                    channels,
                    mb_x + qx + dx,
                    mb_y + qy + dy,
                    rgb,
                );
            }
        }
    }
}

/// Write a single 4x4 macroblock from a V4 codebook entry (each color maps to
/// one 2x2 quadrant, no upscaling).
#[allow(clippy::too_many_arguments)]
fn cinepak_put_v4(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    mb_x: usize,
    mb_y: usize,
    e0: &[[u8; 3]; 4],
    e1: &[[u8; 3]; 4],
    e2: &[[u8; 3]; 4],
    e3: &[[u8; 3]; 4],
) {
    // V4: four codebook entries, one per 2x2 quadrant; within each quadrant the
    // four corner colors map to the four pixels.
    let books = [e0, e1, e2, e3];
    for q in 0..4 {
        let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
        let e = books[q];
        cinepak_set_pixel(out, width, height, channels, mb_x + qx, mb_y + qy, e[0]);
        cinepak_set_pixel(out, width, height, channels, mb_x + qx + 1, mb_y + qy, e[1]);
        cinepak_set_pixel(out, width, height, channels, mb_x + qx, mb_y + qy + 1, e[2]);
        cinepak_set_pixel(
            out,
            width,
            height,
            channels,
            mb_x + qx + 1,
            mb_y + qy + 1,
            e[3],
        );
    }
}

#[inline]
fn cinepak_set_pixel(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    x: usize,
    y: usize,
    rgb: [u8; 3],
) {
    if x >= width || y >= height {
        return;
    }
    let off = (y * width + x) * channels;
    if channels == 1 {
        if off < out.len() {
            out[off] = rgb[0];
        }
    } else if off + 2 < out.len() {
        out[off] = rgb[0];
        out[off + 1] = rgb[1];
        out[off + 2] = rgb[2];
    }
}

/// Cinepak permits selective V1/V4 codebook updates in each strip.
/// Retain the tables with the reader's reference frame.
#[derive(Default)]
pub(crate) struct CinepakState {
    strips: Vec<(CinepakCodebook, CinepakCodebook)>,
}

/// Decode a Cinepak ("cvid") compressed frame.
///
/// Ported to match the Bio-Formats `CinepakCodec` algorithm (strip / macroblock
/// structure with V1 and V4 codebooks of 4x4 blocks). `bpp` is the source bits
/// per pixel (8 -> single-channel grayscale output, otherwise 24-bit RGB).
/// `prev` is the previously decoded frame (same layout) used for inter-coded
/// strips; pass an empty slice for keyframes.
pub fn decompress_cinepak(
    data: &[u8],
    width: u32,
    height: u32,
    bpp: u32,
    prev: &[u8],
) -> Result<Vec<u8>> {
    decompress_cinepak_frame(data, width, height, bpp, prev, &mut CinepakState::default())
}

pub(crate) fn decompress_cinepak_frame(
    data: &[u8],
    width: u32,
    height: u32,
    bpp: u32,
    prev: &[u8],
    state: &mut CinepakState,
) -> Result<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Err(BioFormatsError::InvalidData(
            "Cinepak: width and height must be non-zero".into(),
        ));
    }
    let grayscale = bpp == 8;
    let channels = if grayscale { 1 } else { 3 };
    let output_len = checked_video_output_len("Cinepak", width, height, channels)?;

    let mut out = vec![0u8; output_len];
    if prev.len() == output_len {
        out.copy_from_slice(prev);
    }

    if data.len() < 10 {
        return Err(BioFormatsError::Codec(
            "Cinepak: frame header too short".into(),
        ));
    }
    // Frame header: flags(1), length(3), width(2 BE), height(2 BE), strips(2 BE).
    let num_strips = rd_be_u16(data, 8)? as usize;
    let mut pos = 10usize;

    if prev.is_empty() {
        state.strips.clear();
    }
    let mut strip_y0 = 0usize;
    for index in 0..num_strips.min(height.div_ceil(4)) {
        if pos + 12 > data.len() {
            break;
        }
        // One-byte strip id (0x10 intra, 0x11 inter) and a 24-bit size.
        let strip_size =
            u32::from_be_bytes([0, data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let top = rd_be_u16(data, pos + 4)? as usize;
        let _left = rd_be_u16(data, pos + 6)? as usize;
        let bottom = rd_be_u16(data, pos + 8)? as usize;
        let _right = rd_be_u16(data, pos + 10)? as usize;
        let strip_data_start = pos + 12;
        let strip_end = (pos + strip_size).min(data.len()).max(strip_data_start);
        pos = strip_data_start;

        // FFmpeg cinepak_decode_frame: a zero top edge means the strip is
        // relative (y1 = previous strip's y2, y2 = y1 + height, as FFmpeg's
        // encoder writes), otherwise top and bottom are absolute rows.
        let (strip_top, strip_bottom) = if top == 0 {
            (strip_y0, strip_y0 + bottom)
        } else {
            (top, bottom)
        };

        // A clear frame flag inherits the preceding strip's tables.
        // Otherwise use this strip's tables from the previous frame.
        if index == state.strips.len() {
            state
                .strips
                .push((CinepakCodebook::new(), CinepakCodebook::new()));
        }
        if index > 0 && data[0] & 1 == 0 {
            let (before, current) = state.strips.split_at_mut(index);
            current[0]
                .0
                .entries
                .clone_from(&before[index - 1].0.entries);
            current[0]
                .1
                .entries
                .clone_from(&before[index - 1].1.entries);
        }
        let (v1, v4) = &mut state.strips[index];
        cinepak_decode_strip(
            &mut out,
            width,
            height,
            channels,
            prev,
            v1,
            v4,
            data,
            pos,
            strip_end,
            strip_top,
            strip_bottom,
        )?;

        strip_y0 = strip_bottom;
        pos = strip_end;
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn cinepak_decode_strip(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    prev: &[u8],
    v1: &mut CinepakCodebook,
    v4: &mut CinepakCodebook,
    data: &[u8],
    mut pos: usize,
    strip_end: usize,
    strip_top: usize,
    strip_bottom: usize,
) -> Result<()> {
    let mb_per_row = width.div_ceil(4);
    // FFmpeg cinepak_decode_vectors walks y1..y2 in 4-row steps.
    let strip_mb_rows = strip_bottom.saturating_sub(strip_top).div_ceil(4);
    while pos + 4 <= strip_end {
        // FFmpeg cinepak.c: a one-byte chunk id and a 24-bit size.
        let chunk_id = data[pos];
        let chunk_size =
            u32::from_be_bytes([0, data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let chunk_data = pos + 4;
        let chunk_end = (pos + chunk_size).min(strip_end).max(chunk_data);
        pos = chunk_end;

        // Codebooks: bit 0x02 selects V1 (else V4), 0x01 a selective update,
        // 0x04 4-byte luma-only entries.
        match chunk_id {
            0x20..=0x27 => cinepak_read_codebook(
                if chunk_id & 0x02 != 0 {
                    &mut *v1
                } else {
                    &mut *v4
                },
                data,
                chunk_data,
                chunk_end,
                chunk_id & 0x04 != 0,
                chunk_id & 0x01 != 0,
            )?,
            // Intra-coded vectors (0x30) and inter-coded (0x31).
            0x30 | 0x31 => {
                let inter = chunk_id == 0x31;
                cinepak_decode_vectors(
                    out,
                    width,
                    height,
                    channels,
                    prev,
                    v1,
                    v4,
                    data,
                    chunk_data,
                    chunk_end,
                    strip_top,
                    strip_mb_rows,
                    mb_per_row,
                    inter,
                )?;
            }
            // V1-only vectors (no selector flags).
            0x32 => {
                cinepak_decode_v1_only(
                    out,
                    width,
                    height,
                    channels,
                    v1,
                    data,
                    chunk_data,
                    chunk_end,
                    strip_top,
                    strip_mb_rows,
                    mb_per_row,
                )?;
            }
            _ => {
                // Unknown chunk: skip.
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cinepak_decode_vectors(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    prev: &[u8],
    v1: &CinepakCodebook,
    v4: &CinepakCodebook,
    data: &[u8],
    mut pos: usize,
    end: usize,
    strip_top: usize,
    strip_mb_rows: usize,
    mb_per_row: usize,
    inter: bool,
) -> Result<()> {
    let mut mb_index = 0usize;
    let total_mb = mb_per_row * strip_mb_rows;

    let mut flag = 0u32;
    let mut flag_bits = 0u32;
    let mut next_flag = |pos: &mut usize| -> Option<bool> {
        if flag_bits == 0 {
            if *pos + 4 > end {
                return None;
            }
            flag = u32::from_be_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]]);
            *pos += 4;
            flag_bits = 32;
        }
        flag_bits -= 1;
        Some((flag >> flag_bits) & 1 == 1)
    };

    while pos < end && mb_index < total_mb {
        let mb_x = (mb_index % mb_per_row) * 4;
        let mb_y = strip_top + (mb_index / mb_per_row) * 4;
        if mb_y >= height {
            break;
        }

        // For inter frames, a top-level flag says whether this MB is coded.
        let coded = if inter {
            match next_flag(&mut pos) {
                Some(b) => b,
                None => break,
            }
        } else {
            true
        };

        if !coded {
            // Unchanged pixels were copied to the output before decoding.
            if prev.len() != out.len() {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Cinepak: delta frame without a previous frame".into(),
                ));
            }
            mb_index += 1;
            continue;
        }

        // V1 vs V4 selector flag.
        let is_v4 = match next_flag(&mut pos) {
            Some(b) => b,
            None => break,
        };

        if is_v4 {
            if pos + 4 > end {
                break;
            }
            let i0 = data[pos] as usize;
            let i1 = data[pos + 1] as usize;
            let i2 = data[pos + 2] as usize;
            let i3 = data[pos + 3] as usize;
            pos += 4;
            cinepak_put_v4(
                out,
                width,
                height,
                channels,
                mb_x,
                mb_y,
                &v4.entries[i0],
                &v4.entries[i1],
                &v4.entries[i2],
                &v4.entries[i3],
            );
        } else {
            if pos >= end {
                break;
            }
            let i = data[pos] as usize;
            pos += 1;
            cinepak_put_v1(out, width, height, channels, mb_x, mb_y, &v1.entries[i]);
        }
        mb_index += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cinepak_decode_v1_only(
    out: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    v1: &CinepakCodebook,
    data: &[u8],
    mut pos: usize,
    end: usize,
    strip_top: usize,
    strip_mb_rows: usize,
    mb_per_row: usize,
) -> Result<()> {
    let mut mb_index = 0usize;
    while pos < end && mb_index < mb_per_row * strip_mb_rows {
        let mb_x = (mb_index % mb_per_row) * 4;
        let mb_y = strip_top + (mb_index / mb_per_row) * 4;
        if mb_y >= height {
            break;
        }
        let i = data[pos] as usize;
        pos += 1;
        cinepak_put_v1(out, width, height, channels, mb_x, mb_y, &v1.entries[i]);
        mb_index += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Solid (200, 50, 100) 16x16 JPEG from the `image` encoder (JFIF, ids
    /// 1/2/3), with the JFIF segment removed and `patch` applied to the
    /// segment list before SOS.
    fn patched_rgb_jpeg(patch: impl Fn(&mut Vec<u8>, &mut Vec<u8>)) -> Vec<u8> {
        let pixels: Vec<u8> = [200u8, 50, 100].repeat(256);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&pixels, 16, 16, image::ExtendedColorType::Rgb8)
            .unwrap();
        let (mut header, mut sof) = (vec![0xff, 0xd8], Vec::new());
        let mut pos = 2;
        while jpeg[pos + 1] != 0xda {
            let len = u16::from_be_bytes([jpeg[pos + 2], jpeg[pos + 3]]) as usize;
            match jpeg[pos + 1] {
                0xe0 => {}
                0xc0 => sof.extend_from_slice(&jpeg[pos..pos + 2 + len]),
                _ => header.extend_from_slice(&jpeg[pos..pos + 2 + len]),
            }
            pos += 2 + len;
        }
        patch(&mut header, &mut sof);
        header.extend_from_slice(&sof);
        let mut scan = jpeg[pos..].to_vec();
        // Keep the scan's component selectors in step with the frame.
        for c in 0..3 {
            scan[5 + 2 * c] = sof[10 + 3 * c];
        }
        header.extend_from_slice(&scan);
        header
    }

    #[test]
    fn jpeg_color_space_follows_imageio_markers() {
        let ycbcr = [101i32, 128, 199];
        let near = |out: &[u8], want: [i32; 3]| {
            out[..3]
                .iter()
                .zip(want)
                .all(|(&a, b)| (a as i32 - b).abs() <= 2)
        };
        let set_ids = |sof: &mut Vec<u8>, ids: [u8; 3], sampling: u8| {
            for (c, id) in ids.into_iter().enumerate() {
                sof[10 + 3 * c] = id;
                sof[11 + 3 * c] = sampling;
            }
        };
        // Default ids 1/2/3 without markers: YCbCr, converted back to RGB.
        let plain = patched_rgb_jpeg(|_, sof| set_ids(sof, [1, 2, 3], 0x11));
        assert!(near(&decompress_jpeg(&plain).unwrap(), [200, 50, 100]));
        // Adobe APP14 transform 0: components emitted without conversion.
        let adobe = patched_rgb_jpeg(|header, sof| {
            header.extend_from_slice(b"\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00\x00");
            set_ids(sof, [1, 2, 3], 0x11);
        });
        assert!(near(&decompress_jpeg(&adobe).unwrap(), ycbcr));
        // Truncated APP14 (pydicom SC_rgb_jpeg.dcm) is ignored by libjpeg;
        // ids 0/1/2 with equal sampling are then RGB for ImageIO.
        let truncated = patched_rgb_jpeg(|header, sof| {
            header.extend_from_slice(b"\xff\xee\x00\x0cAdobe\x00\x00\x00\x00\x00");
            set_ids(sof, [0, 1, 2], 0x11);
        });
        assert!(near(&decompress_jpeg(&truncated).unwrap(), ycbcr));
        // Component ids 'R','G','B'.
        let rgb_ids = patched_rgb_jpeg(|_, sof| set_ids(sof, *b"RGB", 0x11));
        assert!(near(&decompress_jpeg(&rgb_ids).unwrap(), ycbcr));
    }

    // JPEGs written by Pillow, with FNV-1a 64 digests of the samples Java
    // ImageIO (JDK libjpeg 6b, as ome-codecs JPEGCodec uses it) decodes from
    // them, read band-interleaved from the raster.
    const JPEG_GRAY: &str = concat!(
        "ffd8ffe000104a46494600010100000100010000ffdb004300010101010101010101010101010101020201010101",
        "03020202020303040403030303040406050404050403030507050506060606060405070707060706060606ffc000",
        "0b08000d001301011100ffc4001f0000010501010101010100000000000000000102030405060708090a0bffc400",
        "b5100002010303020403050504040000017d01020300041105122131410613516107227114328191a1082342b1c1",
        "1552d1f02433627282090a161718191a25262728292a3435363738393a434445464748494a535455565758595a63",
        "6465666768696a737475767778797a838485868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6",
        "b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3f4f5f6f7f8f9faffda0008",
        "010100003f00ccf825fb287c1bf821e17f176a7f17534fd0bc27f0a750d166d5f57d13c496b77a7f86e7694bdcb4",
        "91dd5daa2c91c37f6d3a5a44eb732daca1e159a796ced5fe9ff19f8c3c55f173e1fe9de1cf85561aafc33f06246b",
        "63a55ab24ef77e23d4af2eaeed8696d6f651c9737ab75a6dce9936db6cc11ccd77f6882fd61b4913f2cbc5ff00b4",
        "dfeca7f0dfc4179e0cd7b45d1fe3b6a9a3c16c66f8aba168fa5f882cf558e681268bc9d42f246b89d218e548034a",
        "c5c793824e2bed9f869fb0ff00c3f5f1da43e21d4878aa766d3ad0df6a3a418a78ec3fb2ee1acad629639848b15a",
        "c1a22db44a58848645893cb810c327ad7fc14175bf1b7ece5fb3d689e04fd9e75eb0f87f63f12bc7767e16d5f5ed",
        "5ecef354d5f46b5bcf0ed9df4977a05ca5ec22c2f1edee2e2ca499966262937422ddc64f92fecd9fb12fc29f1b7c",
        "0ef877e26934fd23496d434791469f65a23491c6b0cf244b869272c4911824927926bfffd9",
    );
    const JPEG_YCC420: &str = concat!(
        "ffd8ffe000104a46494600010100000100010000ffdb004300010101010101010101010101010101020201010101",
        "03020202020303040403030303040406050404050403030507050506060606060405070707060706060606ffdb00",
        "43010101010101010302020306040304060606060606060606060606060606060606060606060606060606060606",
        "0606060606060606060606060606060606060606ffc0001108000d001303012200021101031101ffc4001f000001",
        "0501010101010100000000000000000102030405060708090a0bffc400b510000201030302040305050404000001",
        "7d01020300041105122131410613516107227114328191a1082342b1c11552d1f02433627282090a161718191a25",
        "262728292a3435363738393a434445464748494a535455565758595a636465666768696a737475767778797a8384",
        "85868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5",
        "d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3f4f5f6f7f8f9faffc4001f0100030101010101010101010000000000",
        "000102030405060708090a0bffc400b5110002010204040304070504040001027700010203110405213106124151",
        "0761711322328108144291a1b1c109233352f0156272d10a162434e125f11718191a262728292a35363738393a43",
        "4445464748494a535455565758595a636465666768696a737475767778797a82838485868788898a929394959697",
        "98999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae2e3e4e5e6e7e8",
        "e9eaf2f3f4f5f6f7f8f9faffda000c03010002110311003f00ccf825fb287c1bf821e17f176a7f17534fd0bc27f0",
        "a750d166d5f57d13c496b77a7f86e7694bdcb491dd5daa2c91c37f6d3a5a44eb732daca1e159a796ced5fe9ff19f",
        "8c3c55f173e1fe9de1cf85561aafc33f06246b63a55ab24ef77e23d4af2eaeed8696d6f651c9737ab75a6dce9936",
        "db6cc11ccd77f6882fd61b4913c2fe1a7ec3ff000fd7c7690f887521e2a9d9b4eb437da8e90629e3b0fecbb86b2b",
        "58a58e6122c56b0688b6d1296212191624f2e0430c9eb5ff000505d6fc6dfb397ecf5a27813f679d7ac3e1fd8fc4",
        "af1dd9f85b57d7b57b3bcd5357d1ad6f3c3b677d25de817297b08b0bc7b7b8b8b2926659898a4dd08b77193f0bc3",
        "ff00491cebc34ce32ee01e3b94b33a54ea374b1b771584a534ea3954a2dd696224a7395a515cca1c9eefb484dd6f",
        "4bc3fcfb80fc05f0ebfb62a63658fcf6af2ac254c452ab1a146bce8b507cb4ead49c9ce709b526d724dc1b94573c",
        "9fe6678bff0069bfd94fe1bf882f3c19af68ba3fc76d534782d8cdf15742d1f4bf1059eab1cd024d1793a85e48d7",
        "13a431ca9006958b8f27049c515f6cfecd9fb12fc29f1b7c0ef877e26934fd23496d434791469f65a23491c6b0cf",
        "244b869272c49118249279268afa9c67d31bf65460f193a38ce29c6aaf09353bd0c727ce9da5754f053827cc9dd4",
        "27282775194959bfe04adc53c2d85ad2a58dcfb367888b6aa72e33134e3ceb49f2c215f9211e64ed087bb15a4744",
        "8fffd9",
    );
    const JPEG_YCC422: &str = concat!(
        "ffd8ffe000104a46494600010100000100010000ffdb004300010101010101010101010101010101020201010101",
        "03020202020303040403030303040406050404050403030507050506060606060405070707060706060606ffdb00",
        "43010101010101010302020306040304060606060606060606060606060606060606060606060606060606060606",
        "0606060606060606060606060606060606060606ffc0001108000d001303012100021101031101ffc4001f000001",
        "0501010101010100000000000000000102030405060708090a0bffc400b510000201030302040305050404000001",
        "7d01020300041105122131410613516107227114328191a1082342b1c11552d1f02433627282090a161718191a25",
        "262728292a3435363738393a434445464748494a535455565758595a636465666768696a737475767778797a8384",
        "85868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5",
        "d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3f4f5f6f7f8f9faffc4001f0100030101010101010101010000000000",
        "000102030405060708090a0bffc400b5110002010204040304070504040001027700010203110405213106124151",
        "0761711322328108144291a1b1c109233352f0156272d10a162434e125f11718191a262728292a35363738393a43",
        "4445464748494a535455565758595a636465666768696a737475767778797a82838485868788898a929394959697",
        "98999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae2e3e4e5e6e7e8",
        "e9eaf2f3f4f5f6f7f8f9faffda000c03010002110311003f00ccf825fb287c1bf821e17f176a7f17534fd0bc27f0",
        "a750d166d5f57d13c496b77a7f86e7694bdcb491dd5daa2c91c37f6d3a5a44eb732daca1e159a796ced5fe9ff19f",
        "8c3c55f173e1fe9de1cf85561aafc33f06246b63a55ab24ef77e23d4af2eaeed8696d6f651c9737ab75a6dce9936",
        "db6cc11ccd77f6882fd61b4913f48fa3cf8c589fa5278118379b636789c564756a52af4ebcdcab547293a94eab8d",
        "7a9ed3d9c6855a13f6d351c342551422951a32a67a9f436fad62f87319e21f1062a9432eca17b682c452ab38d6a9",
        "2a119ae6a54a0bdb252a94ea429439eb4e55a353d94e9b842bfe5978bff69bfd94fe1bf882f3c19af68ba3fc76d5",
        "34782d8cdf15742d1f4bf1059eab1cd024d1793a85e48d713a431ca9006958b8f27049c515f711fa27fd22b388ac",
        "5d2c53c3c2afbea94b153a4e9297bca9ba71872d3704f95c23eec1ae55a23f84f0d2fa6af1461e399c31d94c6388",
        "4aaa55f26c357ac9545ce956ad8bc9ab62ab5557fde55c4d5ab88a93bceb549d47293fb67e1a7ec3ff000fd7c769",
        "0f887521e2a9d9b4eb437da8e90629e3b0fecbb86b2b58a58e6122c56b0688b6d1296212191624f2e0430c9eb5ff",
        "000505d6fc6dfb397ecf5a27813f679d7ac3e1fd8fc4af1dd9f85b57d7b57b3bcd5357d1ad6f3c3b677d25de8172",
        "97b08b0bc7b7b8b8b2926659898a4dd08b77193fe62788bc559c7863f4a7ca332c04dbc2e0ea46b4f0cdca347109",
        "52d28d55071fdcca12952a905a4a94ea429fb2e7bafee8f127c75cd6b783583ca732a1edb078974e8f245d3838fb",
        "7a75210719ca8d594634650a75611a7ece6a704e1529abdfc97f66cfd897e14f8dbe077c3bf1349a7e91a4b6a1a3",
        "c8a34fb2d11a48e358679225c3493962488c12493c93457b39dffa401c519667388c3637836357114e738d49c331",
        "95284e71935294293c1d474e32926e34dd4a8e09a8b9cadccffcf4cd7c70e34ca734ad85f6d397b29ca1772577ca",
        "dabbf77776b9ffd9",
    );
    const JPEG_RAW012: &str = concat!(
        "ffd8ffdb004300010101010101010101010101010101020201010101030202020203030404030303030404060504",
        "04050403030507050506060606060405070707060706060606ffdb00430101010101010103020203060403040606",
        "06060606060606060606060606060606060606060606060606060606060606060606060606060606060606060606",
        "0606ffc0001108000d001303001100011101021101ffc4001f000001050101010101010000000000000000010203",
        "0405060708090a0bffc400b5100002010303020403050504040000017d0102030004110512213141061351610722",
        "7114328191a1082342b1c11552d1f02433627282090a161718191a25262728292a3435363738393a434445464748",
        "494a535455565758595a636465666768696a737475767778797a838485868788898a92939495969798999aa2a3a4",
        "a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3",
        "f4f5f6f7f8f9faffc4001f0100030101010101010101010000000000000102030405060708090a0bffc400b51100",
        "020102040403040705040400010277000102031104052131061241510761711322328108144291a1b1c109233352",
        "f0156272d10a162434e125f11718191a262728292a35363738393a434445464748494a535455565758595a636465",
        "666768696a737475767778797a82838485868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7",
        "b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae2e3e4e5e6e7e8e9eaf2f3f4f5f6f7f8f9faffdd00040002ff",
        "da000c03000001110211003f00ccf825fb287c1bf821e17f176a7f17534fd0bc27f0a750d166d5f57d13c496b77a",
        "7f86e7694bdcb491dd5daa2c91c37f6d3a5a44eb732daca1e159a796ced5fe73e857fb45b89f2ee20adc05c5399e",
        "26a56cc23469e5f5b1756b4212a5423eca5439f11556170d87a30a72a8a71a5184e746ad0ab5aaca9e1e93fe55f0",
        "8b893c4bf1133fcbb07967357af8b8d654e3529ced89508ca9463fbba32ab2829c6746a62129428548cde2a34e9c",
        "713888fd3fe33f1878abe2e7c3fd3bc39f0aac355f867e0c48d6c74ab5649deefc47a95e5d5ddb0d2dadeca392e6",
        "f56eb4db9d326db6d982399aefed105fac369227f6be7be16e5196626a67d8aaf4f32f6d0f6d4ebd374e54618754",
        "6356189a75a753d84211a8a518cea3bca8c6846856a1295552ff005f320e19e07fa1970a4b8bb88b34c262732ab8",
        "8a14b0b0ad4311898ca5cd4552c3d0a54d54ab4a53ab4f114a328613195a14a14719469a850af85aff00ffd0f8fb",
        "c5ff00b4dfeca7f0dfc4179e0cd7b45d1fe3b6a9a3c16c66f8aba168fa5f882cf558e681268bc9d42f246b89d218",
        "e548034ac5c793824e2bf7f87d183e907c577c7e1a52cbe9cdb5f579d7961a54dc5b8493a14a0a9d3bca2e5682e5",
        "69f32d19fc4385cfbe9a3e24627179cd1c665d0a757138a5158ccae38cafcb4f1356945fd6734cab1598d4a528c1",
        "4b0cb1988a95a9e19d2a52e5e4e48fdb3f0d3f61ff0087ebe3b487c43a90f154ecda75a1bed4748314f1d87f65dc",
        "3595ac52c7309162b583445b6894b1090c8b12797021864fe16fa4965d82cab2ca7f558fb36dd57a28d9ca3520a7",
        "294797964eacf11ed26dae694e2e5394e72e78ff00a63e1378f7c6d9270d4b1f857183a75674dc1463ece737569c",
        "aad59c1a6a53ab3afcf3bfc5285e4e73973affd1f72ff8282eb7e36fd9cbf67ad13c09fb3cebd61f0fec7e2578ee",
        "cfc2dabebdabd9de6a9abe8d6b79e1db3be92ef40b94bd84585e3dbdc5c5949332cc4c526e845bb8c9ff003c7e87",
        "9e3371ef817e2f6619c63f112ce68c70d2ff0063c54eafd4a6e9622187a0ebd0551fb5786860e8c70fefc3929455",
        "09fb4a2a305f15e3678df82f15f8c737e14ceb0329fd5b15569539c674214e2b2fa783a95e5182c27d639f1f0cf1",
        "616ba962e74de130d5a8ce9d5fafd6943c97f66cfd897e14f8dbe077c3bf1349a7e91a4b6a1a3c8a34fb2d11a48e",
        "358679225c3493962488c12493c935fd01c67fb7cf8eb8738ab1582cdf84a9e271709be7a9471b3c35295fde8f25",
        "0961b10e1cb16a2ef5a7ccd397bbcdcabf9238a3c60e33e15e21af96ac44ea2a1270e67249c94744da51b2f45a2e",
        "892d0fffd9",
    );
    const JPEG_PROG420: &str = concat!(
        "ffd8ffe000104a46494600010100000100010000ffdb004300010101010101010101010101010101020201010101",
        "03020202020303040403030303040406050404050403030507050506060606060405070707060706060606ffdb00",
        "43010101010101010302020306040304060606060606060606060606060606060606060606060606060606060606",
        "0606060606060606060606060606060606060606ffc20011080011002103012200021101031101ffc4001b000001",
        "04030000000000000000000000000005060708010304ffc4001a0100010501000000000000000000000000000405",
        "06070809ffda000c0301000210031000000167d804289152e6ac849133c687f155c1fb72f05d8db9ec0cc931b120",
        "6f6e327fffc4001f1000010401050100000000000000000000040203050600010716333515ffda00080101000105",
        "02afc6d4a10428c7e4c533e54be04418b7b8856701da56046ec16f9051200312234b46898de3b2b969f6eb3eec77",
        "41fd79ffc4002c110001030202070901000000000000000002010311040506120007212223323710141856747594",
        "b1b4d4ffda0008010301013f01b63d4581b06bb7eb71f7bac0d8dabc480c81ac20b9ca48a40859b2ef173120cc2a",
        "6abed4dd25b9dbb56b24e65cce2c8ca9a944ef6de23cb31249c29dab39b4f12b823cde5f0c7fb34d7674ae93dba9",
        "3ef4c27d25ba7a7a8fc05d9fffc4002c110002000403040b010000000000000000010203050611000421122274b3",
        "0810143132333738435592e4ffda0008010201013f019154533cb65524b31851736900b5a39f04285a100a0d494d",
        "42eaedbc2caa556f5cd334dd55121c392e6d6244dadc5670b12fb4ab72be60673dc47c62ca4dc1c763e927f70ffb",
        "fe8c539ed3e49c1af2df0deb6ca38ecbf313abffc400321000020103020403030d00000000000000020301040511",
        "0012061321221432b31015612331353641727374759193b4d3ffda0008010100063f025cdc6eb6f631e24db526dc",
        "fe731e7898c0c0ce2472a60e4a7118dbbbe69d151da2dd501c3746920a9636896d3ad59303180956e0f29ed2ed9f",
        "2ce43acebdd34552aa5a1a48a62bcdc29ea16bb7542b6842a37cce4fede9da3043e5dd8984dda8db6e62e2b891c3",
        "34e70e47c8936726950e0f9b80cc94c8e3a774768ebe92b2fee7fefa175cdf49454e81132adaa772046730396667",
        "a77163a7c3e1aa7b3f059724a9e449ef7316e85840c17600110c1f7b17391dc1b4f767744050d89123cc461fc4af",
        "f151e1941059912218f304a8ba1ced1e933125b642e57cb21564d11ae96838597e1e9c214dda7097394cf30c34d8",
        "cc88916d32e90305b7eabaff008dbae2bfc53fea86ac1fa4547ad53ae3bfcadebd78d58fefbbd4a4f67fffc4001e",
        "1001010002020203000000000000000000011100213141102061c1f0ffda0008010100013f2188724b8fa64c1bac",
        "64ecc89072ecb2d5574a388206a5acb63a52f30aefd2788d6b6546e5e1d3abd5a830da54f9287866b310ad49db44",
        "45b065d8f835f6d2554b4142c00e121675e15b419709fc7fd7b16fc48b7fffda000c03010002000300000010cba0",
        "02880fffc4001b110100020203000000000000000000000001102100115171f0ffda0008010301013f107b64a38a",
        "95ead009a1e4ef171ee764d98280a381df0b94a1ffc4001a11010100020300000000000000000000000111002021",
        "31e1ffda0008010201013f10ead2777010803201b124f9b2ba50293111c829cf57a762dfffc4001a100101010100",
        "030000000000000000000001110021203141ffda0008010100013f100bfeb79bd556b2872a056aa0862102d0a1b3",
        "2841fbda6f12554f473def41db0a49a8c53994d3b67df41a2a83e4713512cad0dbeb30ccaa2609b9441ddbf26206",
        "eb78d73383c3dbf380e51d6a4fffd9",
    );

    #[test]
    fn jpeg_matches_imageio_bytes() {
        let unhex = |hex: &str| -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect()
        };
        let fnv = |bytes: &[u8]| {
            bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| {
                (h ^ b as u64).wrapping_mul(0x100000001b3)
            })
        };
        let cases = [
            // JFIF grayscale.
            (JPEG_GRAY, 19 * 13, 0xd59e77a0f4e99a7fu64),
            // JFIF YCbCr 4:2:0 (h2v2 fancy upsampling).
            (JPEG_YCC420, 19 * 13 * 3, 0x7a0bfd053fe0d6fdu64),
            // JFIF YCbCr 4:2:2 (h2v1 fancy upsampling).
            (JPEG_YCC422, 19 * 13 * 3, 0xca5e57c849b2f581u64),
            // No JFIF/Adobe, ids 0/1/2, equal sampling, restart interval 2:
            // ImageIO keeps the components (CellSens/Aperio photometric RGB).
            (JPEG_RAW012, 19 * 13 * 3, 0x9785a902955e87bfu64),
            // Progressive JFIF 4:2:0 with DC/AC first and refinement scans.
            (JPEG_PROG420, 33 * 17 * 3, 0x3a7ad5c61658e904u64),
        ];
        for (index, (hex, len, digest)) in cases.into_iter().enumerate() {
            let out = decompress_jpeg(&unhex(hex)).unwrap();
            assert_eq!(out.len(), len, "case {index}");
            assert_eq!(fnv(&out), digest, "case {index}");
        }
    }

    #[test]
    fn jpeg_four_component_ink_layout() {
        // Four flat, zero-DC blocks. Each Huffman table has one one-bit
        // symbol (DC difference 0 or EOB), so the scan fits in one byte.
        for (transform, expected) in [(0, [127, 127, 127, 127]), (2, [128, 128, 128, 127])] {
            let mut jpeg = b"\xff\xd8\xff\xee\x00\x0eAdobe\x00\x64\x00\x00\x00\x00".to_vec();
            jpeg.push(transform);
            jpeg.extend([0xff, 0xdb, 0, 67, 0]);
            jpeg.extend([1; 64]);
            jpeg.extend([0xff, 0xc0, 0, 20, 8, 0, 1, 0, 1, 4]);
            for id in 1..=4 {
                jpeg.extend([id, 0x11, 0]);
            }
            jpeg.extend([0xff, 0xc4, 0, 38]);
            for table in [0, 0x10] {
                jpeg.extend([table, 1]);
                jpeg.extend([0; 16]);
            }
            jpeg.extend([
                0xff, 0xda, 0, 14, 4, 1, 0, 2, 0, 3, 0, 4, 0, 0, 63, 0, 0, 0xff, 0xd9,
            ]);
            assert_eq!(decompress_jpeg(&jpeg).unwrap(), expected);
        }
    }

    #[test]
    fn jpeg_reduced_idct_rounds_before_subtracting() {
        let mut block = [0; 64];
        block[8] = 70;
        block[24] = 16;
        // The outer term is 400.5 in the first pass, rounded to 401.
        let mut out = [0; 16];
        jpeg_idct(&block, &[1; 64], &mut out, 4, 4);
        assert_eq!(&out[..4], &[141; 4]);
        assert_eq!(&out[12..], &[115; 4]);
    }

    #[test]
    fn jpeg_reduced_idct_matches_previous_vms_scaling() {
        let gray: Vec<u8> = (0..64).map(|i| (i * 31 % 251) as u8).collect();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&gray, 8, 8, image::ColorType::L8.into())
            .unwrap();
        // Captured with jpeg-decoder 0.3 before replacing its scaled path.
        assert_eq!(
            decode_jpeg(&jpeg, 2, false).unwrap(),
            [72, 65, 142, 202, 174, 33, 146, 192, 139, 35, 138, 187, 144, 25, 133, 180]
        );
        assert_eq!(decode_jpeg(&jpeg, 4, false).unwrap(), [87, 167, 99, 149]);
        assert_eq!(decode_jpeg(&jpeg, 8, false).unwrap(), [125]);
    }

    #[test]
    fn jpeg_12bit_sequential_grayscale_decodes() {
        // Two flat 8x8 blocks (3048 and 1048) in a hand-built SOF1 stream.
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend_from_slice(&[0xff, 0xdb, 0, 131, 0x10]);
        jpeg.extend(std::iter::repeat_n([0u8, 1], 64).flatten());
        jpeg.extend_from_slice(&[0xff, 0xc1, 0, 11, 12, 0, 8, 0, 16, 1, 1, 0x11, 0]);
        // DC: two 2-bit codes for categories 13 and 14. AC: one 1-bit EOB.
        jpeg.extend_from_slice(&[0xff, 0xc4, 0, 21, 0x00, 0, 2]);
        jpeg.extend_from_slice(&[0; 14]);
        jpeg.extend_from_slice(&[13, 14]);
        jpeg.extend_from_slice(&[0xff, 0xc4, 0, 20, 0x10, 1]);
        jpeg.extend_from_slice(&[0; 15]);
        jpeg.push(0);
        jpeg.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0x00, 0, 63, 0]);
        // DC 8000 (category 13), diff -16000 (category 14, 383), EOB each.
        let fields: [(u32, u32); 6] = [(0b00, 2), (8000, 13), (0, 1), (0b01, 2), (383, 14), (0, 1)];
        let (mut acc, mut n) = (0u64, 0u32);
        for (value, bits) in fields {
            acc = (acc << bits) | value as u64;
            n += bits;
        }
        let pad = 8 - n % 8;
        acc = (acc << pad) | ((1 << pad) - 1);
        n += pad;
        for i in (0..n / 8).rev() {
            let byte = (acc >> (8 * i)) as u8;
            jpeg.push(byte);
            if byte == 0xff {
                jpeg.push(0);
            }
        }
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        let out = decompress_jpeg(&jpeg).unwrap();
        let samples: Vec<u16> = out
            .chunks(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples.len(), 128);
        for (i, &v) in samples.iter().enumerate() {
            assert_eq!(v, if i % 16 < 8 { 3048 } else { 1048 }, "sample {i}");
        }
    }

    #[test]
    fn jpeg_frame_larger_than_payload_can_encode_is_rejected_before_decoding() {
        // SOI, SOF0 declaring 65535 x 65535 x 1, then a few hundred bytes.
        let mut data = vec![
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 8, 0xff, 0xff, 0xff, 0xff, 1,
        ];
        data.extend_from_slice(&[1, 0x11, 0]);
        data.extend(std::iter::repeat_n(0u8, 300));
        let err = decompress_jpeg(&data).expect_err("corrupt frame size");
        assert!(err.to_string().contains("cannot be encoded"), "{err}");
    }

    #[test]
    fn jpeg_12bit_out_of_range_coefficients_clamp_without_overflow() {
        // One 8x8 block whose 63 AC coefficients are all 32767 * 65535; the
        // IDCT sum at (0,0) exceeds i32 and must clamp to 4095, not overflow.
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend_from_slice(&[0xff, 0xdb, 0, 131, 0x10]);
        jpeg.extend(std::iter::repeat_n([0xffu8, 0xff], 64).flatten());
        jpeg.extend_from_slice(&[0xff, 0xc1, 0, 11, 12, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        // DC: category 0 is code "0". AC: run 0 / size 15 is code "0".
        let mut counts = [0u8; 16];
        counts[0] = 1;
        for (class, symbol) in [(0x00u8, 0u8), (0x10, 0x0f)] {
            jpeg.extend_from_slice(&[0xff, 0xc4, 0, 20, class]);
            jpeg.extend_from_slice(&counts);
            jpeg.push(symbol);
        }
        jpeg.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0x00, 0, 63, 0]);
        // "0" (DC), then 63 x ("0" + fifteen 1 bits), padded with 1 bits.
        let mut bits = vec![0u8];
        for _ in 0..63 {
            bits.push(0);
            bits.extend([1; 15]);
        }
        while bits.len() % 8 != 0 {
            bits.push(1);
        }
        for chunk in bits.chunks(8) {
            let byte = chunk.iter().fold(0u8, |v, &b| (v << 1) | b);
            jpeg.push(byte);
            if byte == 0xff {
                jpeg.push(0);
            }
        }
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        let out = decompress_jpeg(&jpeg).unwrap();
        assert_eq!(out.len(), 128);
        assert_eq!(u16::from_le_bytes([out[0], out[1]]), 4095);
    }

    #[test]
    fn jpeg_payload_skips_prefix_before_soi() {
        let prefixed = b"BIOFORMATS\xff\xd8jpeg";

        assert_eq!(jpeg_payload(prefixed), b"\xff\xd8jpeg");
        assert_eq!(jpeg_payload(b"not-jpeg"), b"not-jpeg");
    }

    #[test]
    fn bzip2_decompresses_standard_stream() {
        // `printf 'hello bzip2 world, hello bzip2 world!' | bzip2 -c`
        // A complete standard stream starting with the "BZh" magic.
        let data: &[u8] = &[
            0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0x73, 0x4d, 0xd1, 0x53,
            0x00, 0x00, 0x08, 0x19, 0x80, 0x60, 0x04, 0x10, 0x00, 0x16, 0x64, 0xd0, 0x90, 0x20,
            0x00, 0x20, 0xaa, 0xa6, 0x8d, 0x3d, 0x35, 0x32, 0x6d, 0x0a, 0x60, 0x00, 0x32, 0xf2,
            0xe8, 0x69, 0xeb, 0x4c, 0xbb, 0x9a, 0x6d, 0xfa, 0x0a, 0x53, 0x69, 0x53, 0x82, 0xee,
            0x48, 0xa7, 0x0a, 0x12, 0x0e, 0x69, 0xba, 0x2a, 0x60,
        ];

        let out = decompress_bzip2(data).expect("bzip2 decode");

        assert_eq!(out, b"hello bzip2 world, hello bzip2 world!");
    }

    #[test]
    fn ccitt_group3_decodes_all_white_row_with_eol() {
        let data = bits_to_bytes(
            "000000000001\
             10011",
        );

        let out = decompress_ccitt_group3(&data, 8, 1, 0).expect("CCITT Group 3 decode");

        assert_eq!(out, vec![0x00]);
    }

    #[test]
    fn ccitt_group3_decodes_mixed_runs() {
        let data = bits_to_bytes(
            "000000000001\
             0111\
             0011\
             1000",
        );

        let out = decompress_ccitt_group3(&data, 10, 1, 0).expect("CCITT Group 3 decode");

        assert_eq!(out, vec![0b0011_1110, 0x00]);
    }

    #[test]
    fn ccitt_group3_rejects_overlong_run() {
        let data = bits_to_bytes("10100");
        let err = decompress_ccitt_group3(&data, 8, 1, 0).expect_err("overlong run must fail");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("run exceeds row width")
        ));
    }

    #[test]
    fn ccitt_group4_decodes_all_white_rows_with_vertical_mode() {
        let data = bits_to_bytes("11");

        let out = decompress_ccitt_group4(&data, 8, 2).expect("CCITT Group 4 decode");

        assert_eq!(out, vec![0x00, 0x00]);
    }

    #[test]
    fn ccitt_group4_decodes_horizontal_then_vertical_mixed_rows() {
        let data = bits_to_bytes(
            "001\
             0111\
             011\
             1\
             111",
        );

        let out = decompress_ccitt_group4(&data, 10, 2).expect("CCITT Group 4 decode");

        assert_eq!(out, vec![0b0011_1100, 0x00, 0b0011_1100, 0x00]);
    }

    #[test]
    fn ccitt_group4_decodes_pass_mode() {
        let data = bits_to_bytes(
            "001\
             0111\
             011\
             1\
             0001\
             1",
        );

        let out = decompress_ccitt_group4(&data, 10, 2).expect("CCITT Group 4 decode");

        assert_eq!(out, vec![0b0011_1100, 0x00, 0x00, 0x00]);
    }

    // The CCITT fixtures below are single strips written by libtiff 4.x
    // (`tiffcp -c g4|g3:1d|g3:2d|g3:2d:fill`, Pillow `tiff_ccitt`) from known
    // bilevel images; `expected` is the stored bit data (1 = CCITT black).

    #[test]
    fn ccitt_group4_b1_lies_strictly_right_of_a0() {
        // 10x2 random image: horizontal mode ends exactly on a reference
        // changing element, which must not be taken as the next b1.
        let data = [0x26, 0xa8, 0xbe, 0x08, 0x25, 0x7b, 0x80, 0x08, 0x00, 0x80];
        let out = decompress_ccitt_group4(&data, 10, 2).expect("CCITT Group 4 decode");
        assert_eq!(out, vec![0x99, 0x40, 0x79, 0x80]);
    }

    const CCITT_RAND_13X5: [u8; 10] = [0x24, 0xd8, 0x3f, 0x48, 0x61, 0x28, 0x06, 0x28, 0x30, 0x48];

    #[test]
    fn ccitt_libtiff_fixtures_decode_odd_width_random_image() {
        let g4 = [
            0x2e, 0x8b, 0xa2, 0xf8, 0x58, 0x86, 0x15, 0xd1, 0xee, 0xc2, 0xc4, 0x25, 0xe0, 0x81,
            0x0a, 0x58, 0x00, 0x80, 0x08,
        ];
        let g3_1d = [
            0x00, 0x17, 0x4e, 0x9f, 0x1f, 0x00, 0x17, 0x21, 0xd3, 0xa0, 0x01, 0x1f, 0xb4, 0xe8,
            0x74, 0x00, 0x39, 0xc2, 0x1d, 0x00, 0x0b, 0xf8, 0x9d, 0x00,
        ];
        let g3_2d = [
            0x00, 0x1b, 0xa7, 0x4f, 0x8f, 0x80, 0x0a, 0x21, 0x85, 0x70, 0x01, 0x8f, 0xda, 0x74,
            0x3a, 0x00, 0x10, 0x84, 0xbc, 0x00, 0x6f, 0xe2, 0x74,
        ];
        let g3_2d_fill = [
            0x00, 0x01, 0xba, 0x74, 0xf8, 0xf8, 0x00, 0x01, 0x44, 0x30, 0xae, 0x00, 0x01, 0x8f,
            0xda, 0x74, 0x3a, 0x00, 0x01, 0x08, 0x4b, 0xc0, 0x01, 0xbf, 0x89, 0xd0,
        ];
        let rle = [
            0x74, 0xe9, 0xf1, 0xf0, 0x72, 0x1d, 0x3a, 0x1f, 0xb4, 0xe8, 0x74, 0xce, 0x10, 0xe8,
            0x7f, 0x13, 0xa0,
        ];

        assert_eq!(
            decompress_ccitt_group4(&g4, 13, 5).unwrap(),
            CCITT_RAND_13X5
        );
        assert_eq!(
            decompress_ccitt_group3(&g3_1d, 13, 5, 0).unwrap(),
            CCITT_RAND_13X5
        );
        assert_eq!(
            decompress_ccitt_group3(&g3_2d, 13, 5, 1).unwrap(),
            CCITT_RAND_13X5
        );
        assert_eq!(
            decompress_ccitt_group3(&g3_2d_fill, 13, 5, 5).unwrap(),
            CCITT_RAND_13X5
        );
        assert_eq!(decompress_ccitt_rle(&rle, 13, 5).unwrap(), CCITT_RAND_13X5);

        // Trailing RTC (six EOLs; each carries a tag bit in 2D coding).
        let mut g3_1d_rtc = g3_1d.to_vec();
        g3_1d_rtc.extend(bits_to_bytes(&"000000000001".repeat(6)));
        assert_eq!(
            decompress_ccitt_group3(&g3_1d_rtc, 13, 5, 0).unwrap(),
            CCITT_RAND_13X5
        );
        let mut g3_2d_rtc = g3_2d.to_vec();
        g3_2d_rtc.extend(bits_to_bytes(&"0000000000011".repeat(6)));
        assert_eq!(
            decompress_ccitt_group3(&g3_2d_rtc, 13, 5, 1).unwrap(),
            CCITT_RAND_13X5
        );
    }

    #[test]
    fn ccitt_group3_one_row_2d_strip_follows_t4_options() {
        // Last 1-row strip of a 31-wide `tiffcp -c g3:2d -r 5` image: EOL, tag
        // bit 1, then a 1D row. Read as 1D coding the same bits also decode to
        // a full row that ends cleanly, so only T4Options bit 0 tells them apart.
        let data = [0x00, 0x1c, 0x51, 0x45, 0x14, 0x43, 0x80];
        let expected = vec![0x1c, 0x71, 0xc7, 0x1c];
        assert_eq!(decompress_ccitt_group3(&data, 31, 1, 1).unwrap(), expected);
        assert_ne!(decompress_ccitt_group3(&data, 31, 1, 0).unwrap(), expected);
    }

    #[test]
    fn ccitt_decodes_extended_makeup_codes() {
        // 2600x2: row 0 = 2000 white then 600 black; row 1 = 1900 black then
        // 700 white. Runs >= 1792 need the shared extended make-up codes.
        let mut expected = vec![0u8; 2 * 325];
        for px in 2000..2600 {
            expected[px / 8] |= 0x80 >> (px % 8);
        }
        for px in 0..1900 {
            expected[325 + px / 8] |= 0x80 >> (px % 8);
        }
        let g4 = [
            0x20, 0x25, 0x50, 0x1b, 0x40, 0xb9, 0x35, 0x01, 0x80, 0xa8, 0x59, 0xd2, 0xc3, 0x70,
            0x01, 0x00, 0x10,
        ];
        let g3_1d = [
            0x00, 0x10, 0x12, 0xa8, 0x0d, 0xa0, 0x5c, 0x00, 0x4d, 0x40, 0x60, 0x2a, 0x33, 0xa5,
            0x80,
        ];
        assert_eq!(decompress_ccitt_group4(&g4, 2600, 2).unwrap(), expected);
        assert_eq!(
            decompress_ccitt_group3(&g3_1d, 2600, 2, 0).unwrap(),
            expected
        );
    }

    #[test]
    fn ccitt_group4_rejects_uncompressed_mode_extension() {
        let data = bits_to_bytes("0000001111");
        let err = decompress_ccitt_group4(&data, 8, 1).expect_err("extension must fail");
        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message) if message.contains("uncompressed mode")
        ));
    }

    #[test]
    fn msrle_decodes_encoded_absolute_delta_and_bottom_up_rows() {
        let data = [
            3, 7, // bottom row: 7 7 7
            0, 0, // EOL
            0, 3, 1, 2, 3, 0, // top row absolute: 1 2 3 plus word pad
            0, 1, // EOB
        ];

        let out = decompress_msrle(&data, 3, 2).expect("MSRLE decode");

        assert_eq!(out, vec![1, 2, 3, 7, 7, 7]);
    }

    #[test]
    fn msrle_decodes_delta_offsets() {
        let data = [
            1, 9, // bottom row x=0
            0, 2, 1, 1, // move to top row x=2
            1, 5, // top row x=2
            0, 1, // EOB
        ];

        let out = decompress_msrle(&data, 3, 2).expect("MSRLE decode");

        assert_eq!(out, vec![0, 0, 5, 9, 0, 0]);
    }

    #[test]
    fn msvideo_8bit_decodes_two_color_block() {
        // Single 4x4 block. flags = 0x000F: bits 0..3 set select color_a, which
        // in the bottom-up bit layout is the bottom display row.
        let data = [
            0x0f, 0x00, // flags (byte_b < 0x80 => 2-color)
            100,  // color_a (selected by set bits)
            200,  // color_b (selected by clear bits)
        ];
        let out = decompress_msvideo(&data, 4, 4, 8, None).expect("MSVideo 8-bit decode");
        // Rows 0..2 (top three display rows) are color_b; row 3 (bottom) is color_a.
        let mut expected = vec![200u8; 16];
        for px in expected.iter_mut().skip(12) {
            *px = 100;
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn msvideo_8bit_decodes_solid_block() {
        // 1-color block: 0x80 <= byte_b < 0x90 and byte_b < 0x90 => solid fill of byte_a.
        let data = [42u8, 0x80];
        let out = decompress_msvideo(&data, 4, 4, 8, None).expect("MSVideo 8-bit solid");
        assert_eq!(out, vec![42u8; 16]);
    }

    #[test]
    fn msvideo_8bit_byte_b_0x90_is_an_eight_color_block() {
        // FFmpeg msvideo1.c: byte_b >= 0x90 selects 8-color coding (8 bytes of
        // colours follow). Java treats 0x90 as a solid block of byte_a (0).
        // byte_a = 0 clears the bottom quadrants' flags, so they take the
        // second colour of pairs 0/1 and 2/3.
        let data = [0u8, 0x90, 1, 2, 3, 4, 5, 6, 7, 8];
        let out = decompress_msvideo(&data, 4, 4, 8, None).expect("MSVideo 8-bit 8-color");
        assert!(out.iter().all(|&v| (1..=8).contains(&v)), "{out:?}");
        assert_eq!(&out[12..16], &[2, 2, 4, 4]);
    }

    #[test]
    fn msvideo_8bit_skip_leaves_previous_frame_zero() {
        // Skip run covering the whole 4x4 frame (one block). 0x84 <= byte_b <= 0x87.
        // skip = (0x84 - 0x84) * 256 + 1 = 1 block.
        let data = [0x01u8, 0x84];
        let out = decompress_msvideo(&data, 4, 4, 8, None).expect("MSVideo 8-bit skip");
        assert_eq!(out, vec![0u8; 16]);
    }

    #[test]
    fn msvideo_16bit_decodes_solid_rgb555() {
        // 1-color 16-bit block: byte_b >= 0x80 (here 0xFF) => solid fill. Use pure white: R=G=B=31 => 0x7FFF.
        let data = [0xff, 0xff];
        let out = decompress_msvideo(&data, 4, 4, 16, None).expect("MSVideo 16-bit solid");
        assert_eq!(out.len(), 16 * 3);
        // RGB555 0x7FFF expands to (255,255,255).
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn msvideo_skip_copies_previous_frame() {
        // 8x4: block 0 is skipped (copied from the previous frame), block 1 is
        // a solid fill. Without a previous frame the skipped block stays 0.
        let data = [0x01u8, 0x84, 7, 0x80];
        let prev: Vec<u8> = (0..32).collect();
        let out = decompress_msvideo(&data, 8, 4, 8, Some(&prev)).unwrap();
        for row in 0..4 {
            assert_eq!(&out[row * 8..row * 8 + 4], &prev[row * 8..row * 8 + 4]);
            assert_eq!(&out[row * 8 + 4..row * 8 + 8], &[7u8; 4]);
        }
        let out = decompress_msvideo(&data, 8, 4, 8, None).unwrap();
        assert_eq!(&out[0..4], &[0u8; 4]);

        // 16-bit: previous planar R,G,B frame survives a skip exactly.
        let prev16: Vec<u8> = (0..48u32)
            .map(|i| {
                let v = (i * 5 % 32) as u8;
                (v << 3) | (v >> 2)
            })
            .collect();
        let out = decompress_msvideo(&[0x01, 0x84], 4, 4, 16, Some(&prev16)).unwrap();
        assert_eq!(out, prev16);
    }

    #[test]
    fn msvideo_skipped_partial_block_preserves_each_rgb_plane() {
        let prev: Vec<u8> = (0..90).collect();
        // 6 x 5: skip bottom four rows and fill the clipped top-left block red.
        let out = decompress_msvideo(&[2, 0x84, 0, 0xfc, 1, 0x84], 6, 5, 16, Some(&prev)).unwrap();
        let mut expected = prev;
        expected[..4].fill(255);
        expected[30..34].fill(0);
        expected[60..64].fill(0);
        assert_eq!(out, expected);
    }

    #[test]
    fn msvideo_16bit_output_is_planar_rgb() {
        // Solid red (RGB555 0x7C00) then solid blue (0x001F), 8x4.
        let data = [0x00, 0xfc, 0x1f, 0x80];
        let out = decompress_msvideo(&data, 8, 4, 16, None).unwrap();
        assert_eq!(out.len(), 3 * 32);
        let (r, g, b) = (&out[..32], &out[32..64], &out[64..]);
        for row in 0..4 {
            assert_eq!(&r[row * 8..row * 8 + 8], &[255, 255, 255, 255, 0, 0, 0, 0]);
            assert!(g[row * 8..row * 8 + 8].iter().all(|&v| v == 0));
            assert_eq!(&b[row * 8..row * 8 + 8], &[0, 0, 0, 0, 255, 255, 255, 255]);
        }
    }

    #[test]
    fn msvideo_rejects_unsupported_depth() {
        let err =
            decompress_msvideo(&[0, 0], 4, 4, 24, None).expect_err("unsupported depth must fail");
        assert!(matches!(err, BioFormatsError::UnsupportedFormat(_)));
    }

    #[test]
    fn msrle_rejects_overlong_runs() {
        let err = decompress_msrle(&[4, 1], 3, 1).expect_err("overlong run must fail");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("exceeds row width")
        ));
    }

    #[test]
    fn msrle_rejects_oversized_dimensions_before_allocation() {
        let err = decompress_msrle(&[0, 1], u32::MAX, u32::MAX)
            .expect_err("oversized frame must fail before allocation");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message)
                if message.contains("output byte count overflows")
                    || message.contains("decoded frame is too large")
        ));
    }

    #[test]
    fn mjpb_reports_missing_local_implementation_sources_and_fixture() {
        let err = decompress_mjpb(&[]).expect_err("MJPB remains unsupported without fixtures");

        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message)
                if message.contains("MJPB bitstream parser")
                    && message.contains("ome-codecs source")
                    && message.contains("known-output fixture")
        ));
    }

    #[test]
    fn standalone_huffman_reports_missing_decoder_contract() {
        let err = decompress_huffman(&[]).expect_err("standalone Huffman remains unsupported");

        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message)
                if message.contains("Standalone Huffman codec not yet implemented")
        ));
    }

    #[test]
    fn nikon_reports_missing_decoder_contract() {
        let err = decompress_nikon(&[], 17, 23, 36).expect_err("Nikon remains unsupported");

        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message)
                if message.contains("Nikon NEF compression 34713")
                    && message.contains("maker-note IFD tag 150")
                    && message.contains("vPredictor")
                    && message.contains("curve")
                    && message.contains("split")
                    && message.contains("lossless flag")
                    && message.contains("maxBytes")
                    && message.contains("17x23")
                    && message.contains("36 bpp")
                    && message.contains("0 compressed bytes")
        ));
    }

    #[test]
    fn lzo1x_decodes_initial_literal_run() {
        let data = [
            22, b'h', b'e', b'l', b'l', b'o', // five initial literals
            0x11, 0x00, 0x00, // end marker
        ];

        let out = decompress_lzo(&data).expect("LZO1X decode");

        assert_eq!(out, b"hello");
    }

    #[test]
    fn lzo1x_with_consumed_reports_block_length() {
        // A single "hello" literal block is 9 bytes (5 initial literals + the
        // 3-byte end marker, preceded by the token byte).
        let block = [
            22, b'h', b'e', b'l', b'l', b'o', // five initial literals
            0x11, 0x00, 0x00, // end marker
        ];

        let (out, consumed) =
            decompress_lzo_with_consumed(&block).expect("LZO1X decode with consumed");
        assert_eq!(out, b"hello");
        assert_eq!(consumed, block.len());
    }

    #[test]
    fn lzo1x_with_consumed_decodes_back_to_back_blocks() {
        // Two raw LZO1X blocks packed back-to-back, each separated from the
        // next by a 4-byte trailer (as Volocity clipping planes store them).
        let block_a = [22, b'h', b'e', b'l', b'l', b'o', 0x11, 0x00, 0x00];
        let block_b = [21, b'w', b'o', b'r', b'l', 0x11, 0x00, 0x00];
        let trailer = [0xde, 0xad, 0xbe, 0xef];

        let mut data = Vec::new();
        data.extend_from_slice(&block_a);
        data.extend_from_slice(&trailer);
        data.extend_from_slice(&block_b);

        let mut pos = 0usize;
        let mut decoded = Vec::new();
        let (out_a, consumed_a) = decompress_lzo_with_consumed(&data[pos..]).expect("first block");
        decoded.extend_from_slice(&out_a);
        assert_eq!(consumed_a, block_a.len());
        pos += consumed_a + trailer.len(); // mirror Java's skipBytes(4)

        let (out_b, consumed_b) = decompress_lzo_with_consumed(&data[pos..]).expect("second block");
        decoded.extend_from_slice(&out_b);
        assert_eq!(consumed_b, block_b.len());

        assert_eq!(decoded, b"helloworl");
    }

    #[test]
    fn lzo1x_decodes_near_match() {
        let data = [
            20, b'a', b'b', b'c', // three initial literals
            0x48, 0x00, // length 3, offset 3
            0x11, 0x00, 0x00, // end marker
        ];

        let out = decompress_lzo(&data).expect("LZO1X decode");

        assert_eq!(out, b"abcabc");
    }

    #[test]
    fn lzo1x_decodes_extended_literal_run() {
        let mut data = vec![0x00, 0x06];
        data.extend_from_slice(&[0x5a; 24]);
        data.extend_from_slice(&[0x11, 0x00, 0x00]);

        let out = decompress_lzo(&data).expect("LZO1X decode");

        assert_eq!(out, vec![0x5a; 24]);
    }

    #[test]
    fn lzo1x_rejects_invalid_back_reference() {
        let data = [
            20, b'a', b'b', b'c', // three initial literals
            0x40, 0x00, // length 3, offset 1, followed by one trailing literal
            b'd', 0x10, 0x00, 0x00, // invalid far match offset before any end marker
        ];

        let err = decompress_lzo(&data).expect_err("invalid back-reference must fail");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message)
                if message.contains("invalid match back-reference")
        ));
    }

    #[test]
    fn lzo1x_rejects_truncated_literal_run() {
        let err = decompress_lzo(&[22, b'h']).expect_err("truncated literal run must fail");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message) if message.contains("literal run overruns input")
        ));
    }

    #[test]
    fn qtrle_accepts_unchanged_frame_marker() {
        let sample = [0, 0, 0, 7, 0, 0, 0];
        assert_eq!(decompress_qtrle(&sample, 4, 2, 24).unwrap(), [0; 24]);
    }

    #[test]
    fn qtrle_decodes_8bit_literal_and_repeat_rows() {
        let data = [
            0x00, 0x00, 0x00, 0x12, // chunk size
            0x00, 0x00, // full-frame update
            1, 5, 1, 2, 3, 4, 5, 0xff, // row 0: five literal pixels
            1, 0xfb, 9, 0xff, // row 1: repeat pixel 9 five times
        ];

        let out = decompress_qtrle(&data, 5, 2, 8).expect("QTRLE decode");

        assert_eq!(out, vec![1, 2, 3, 4, 5, 9, 9, 9, 9, 9]);
    }

    #[test]
    fn qtrle_decodes_24bit_changed_line_window() {
        let data = [
            0x00, 0x00, 0x00, 0x17, // chunk size
            0x00, 0x08, // changed-line header follows
            0x00, 0x01, // start line
            0x00, 0x00, // reserved
            0x00, 0x01, // one changed line
            0x00, 0x00, // reserved
            2,    // skip pixel 0
            2,    // two literal RGB pixels
            255, 0, 0, 0, 255, 0, 0xff,
        ];

        let out = decompress_qtrle(&data, 4, 3, 24).expect("QTRLE decode");

        assert_eq!(
            out,
            vec![
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // unchanged row 0
                0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 0, // changed row 1
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // unchanged row 2
            ]
        );
    }

    #[test]
    fn qtrle_decodes_16bit_rgb555_pixels_to_rgb() {
        let data = [
            0x00, 0x00, 0x00, 0x0d, // chunk size
            0x00, 0x00, // full-frame update
            1,    // initial skip
            2,    // two literal RGB555 pixels
            0x7c, 0x00, // red
            0x03, 0xe0, // green
            0xff, // end of row
        ];

        let out = decompress_qtrle(&data, 2, 1, 16).expect("QTRLE 16-bit decode");

        assert_eq!(out, vec![255, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn qtrle_decodes_32bit_pixels_to_rgb_ignoring_leading_byte() {
        let data = [
            0x00, 0x00, 0x00, 0x11, // chunk size
            0x00, 0x00, // full-frame update
            1,    // initial skip
            2,    // two literal 32-bit pixels, leading byte ignored
            0xaa, 1, 2, 3, 0xbb, 4, 5, 6, 0xff, // end of row
        ];

        let out = decompress_qtrle(&data, 2, 1, 32).expect("QTRLE 32-bit decode");

        assert_eq!(out, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn qtrle_rejects_unsupported_depth() {
        let err = decompress_qtrle(&[0, 0, 0, 6, 0, 0], 1, 1, 12)
            .expect_err("12 bpp is outside the implemented subset");

        assert!(matches!(
            err,
            BioFormatsError::UnsupportedFormat(message)
                if message.contains("only 8, 16, 24, and 32 bpp are implemented")
        ));
    }

    #[test]
    fn rpza_decodes_solid_color_run() {
        let data = [
            0xe1, 0x00, 0x00, 0x07, // chunk marker and length
            0xa0, 0x7c, 0x00, // one RGB555 red block
        ];

        let out = decompress_rpza(&data, 4, 4).expect("RPZA decode");

        assert_eq!(out, [255, 0, 0].repeat(16));
    }

    #[test]
    fn rpza_decodes_literal_block_and_clips_edges() {
        let data = [
            0xe1, 0x00, 0x00, 0x24, // chunk marker and length
            0x7c, 0x00, 0x03, 0xe0, 0x00, 0x1f, 0x7f, 0xff, // row 0
            0x00, 0x00, 0x7c, 0x00, 0x03, 0xe0, 0x00, 0x1f, // row 1
            0x7f, 0xff, 0x00, 0x00, 0x7c, 0x00, 0x03, 0xe0, // row 2
            0x00, 0x1f, 0x7f, 0xff, 0x00, 0x00, 0x7c, 0x00, // row 3
        ];

        let out = decompress_rpza(&data, 2, 2).expect("RPZA decode");

        assert_eq!(
            out,
            vec![
                255, 0, 0, 0, 255, 0, // clipped row 0
                0, 0, 0, 255, 0, 0, // clipped row 1
            ]
        );
    }

    #[test]
    fn rpza_decodes_four_color_block() {
        let data = [
            0xe1, 0x00, 0x00, 0x0d, // chunk marker and length
            0xc0, 0x7c, 0x00, 0x00, 0x00, // red and black endpoints
            0x1b, 0x1b, 0x1b, 0x1b, // indices 0, 1, 2, 3 on every row
        ];

        let out = decompress_rpza(&data, 4, 4).expect("RPZA decode");

        assert_eq!(out, [0, 0, 0, 82, 0, 0, 165, 0, 0, 255, 0, 0].repeat(4));
        let compact = [0xe1, 0, 0, 12, 0x7c, 0, 0x80, 0, 0x1b, 0x1b, 0x1b, 0x1b];
        assert_eq!(decompress_rpza(&compact, 4, 4).unwrap(), out);
        let skip = [0xe1, 0, 0, 5, 0x80];
        assert_eq!(decompress_rpza_frame(&skip, 4, 4, &out).unwrap(), out);
    }

    #[test]
    fn rpza_decodes_skipped_blocks_as_black() {
        let data = [
            0xe1, 0x00, 0x00, 0x08, // chunk marker and length
            0xa0, 0x7c, 0x00, // one RGB555 red block
            0x80, // skip the next block
        ];

        let out = decompress_rpza(&data, 8, 4).expect("RPZA decode");
        let mut expected = Vec::new();
        for _ in 0..4 {
            expected.extend_from_slice(&[255, 0, 0].repeat(4));
            expected.extend_from_slice(&[0, 0, 0].repeat(4));
        }

        assert_eq!(out, expected);
    }

    #[test]
    fn rpza_rejects_oversized_dimensions_before_allocation() {
        let data = [0xe1, 0x00, 0x00, 0x04];
        let err = decompress_rpza(&data, u32::MAX, u32::MAX)
            .expect_err("oversized frame must fail before allocation");

        assert!(matches!(
            err,
            BioFormatsError::InvalidData(message)
                if message.contains("output byte count overflows")
                    || message.contains("decoded frame is too large")
        ));
    }

    // ── Cinepak ──────────────────────────────────────────────────────────────

    fn be16(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    /// Build a single-strip Cinepak frame with the given chunk bodies.
    fn cinepak_frame(width: u16, height: u16, chunks: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut strip_body = Vec::new();
        for (id, body) in chunks {
            strip_body.push(*id);
            strip_body.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes()[1..]);
            strip_body.extend_from_slice(body);
        }
        let strip_size = strip_body.len() + 12;
        let mut frame = Vec::new();
        frame.push(0x00); // flags (intra)
        frame.extend_from_slice(&[0, 0, 0]); // length (unused by decoder)
        frame.extend_from_slice(&be16(width));
        frame.extend_from_slice(&be16(height));
        frame.extend_from_slice(&be16(1)); // num strips
                                           // strip header
        frame.extend_from_slice(&be16(0x1000)); // intra strip id
        frame.extend_from_slice(&be16(strip_size as u16));
        frame.extend_from_slice(&be16(0)); // y0
        frame.extend_from_slice(&be16(0)); // x0
        frame.extend_from_slice(&be16(height)); // y1
        frame.extend_from_slice(&be16(width)); // x1
        frame.extend_from_slice(&strip_body);
        frame
    }

    /// FFmpeg's encoder writes every strip with top = 0 and bottom = strip
    /// height, meaning "starts where the previous strip ended". Treating
    /// that as absolute drew every strip over the first one (FFmpeg-encoded
    /// AVI frames differed in most samples; now bit-exact with FFmpeg).
    #[test]
    fn cinepak_relative_strips_stack_vertically() {
        let one = cinepak_frame(4, 4, &[(0x26, vec![10, 20, 30, 40]), (0x32, vec![0])]);
        let two = cinepak_frame(4, 4, &[(0x26, vec![50, 60, 70, 80]), (0x32, vec![0])]);
        let mut frame = one[..10].to_vec();
        frame[6..8].copy_from_slice(&be16(8)); // frame height
        frame[8..10].copy_from_slice(&be16(2)); // two strips
        frame.extend_from_slice(&one[10..]);
        frame.extend_from_slice(&two[10..]);
        let out = decompress_cinepak(&frame, 4, 8, 8, &[]).expect("decode");
        let column: Vec<u8> = (0..8).map(|y| out[y * 4]).collect();
        assert_eq!(column, [10, 10, 30, 30, 50, 50, 70, 70]);
    }

    #[test]
    fn cinepak_v1_grayscale_block_upscales_quadrants() {
        // One 4x4 grayscale block from V1 codebook entry 0 (Y = 10,20,30,40).
        let v1 = vec![10u8, 20, 30, 40]; // grayscale entry (4 bytes)
        let vectors = vec![0u8]; // one block, index 0
        let frame = cinepak_frame(4, 4, &[(0x26, v1), (0x32, vectors)]);

        let out = decompress_cinepak(&frame, 4, 4, 8, &[]).expect("decode");
        assert_eq!(out.len(), 16);
        // Expected: TL quadrant=10, TR=20, BL=30, BR=40, each 2x2.
        let px = |x: usize, y: usize| out[y * 4 + x];
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(px(x, y), 10, "TL");
                assert_eq!(px(x + 2, y), 20, "TR");
                assert_eq!(px(x, y + 2), 30, "BL");
                assert_eq!(px(x + 2, y + 2), 40, "BR");
            }
        }
    }

    #[test]
    fn cinepak_v4_rgb_block_maps_four_codebook_entries() {
        // V4 codebook entries 0..4, each a flat luma so RGB is grayscale-ish.
        // entry i: Y all = (i+1)*30, U=V=0 -> R=G=B=(i+1)*30.
        let mut v4 = Vec::new();
        for i in 0..4u8 {
            let y = (i + 1) * 30;
            v4.extend_from_slice(&[y, y, y, y, 0, 0]); // 6-byte color entry
        }
        // intra vectors chunk (0x30): selector flag word + one MB using V4.
        // flag word: first bit (MSB) = 1 -> V4 for the single macroblock.
        let mut vectors = Vec::new();
        vectors.extend_from_slice(&[0x80, 0x00, 0x00, 0x00]); // 32-bit flags, top bit set
        vectors.extend_from_slice(&[0, 1, 2, 3]); // four V4 indices
        let frame = cinepak_frame(4, 4, &[(0x20, v4), (0x30, vectors)]);

        let out = decompress_cinepak(&frame, 4, 4, 24, &[]).expect("decode");
        assert_eq!(out.len(), 4 * 4 * 3);
        // Quadrant q uses entry q -> color (q+1)*30 across its 2x2 area.
        let px = |x: usize, y: usize| out[(y * 4 + x) * 3];
        assert_eq!(px(0, 0), 30); // entry 0 quadrant TL
        assert_eq!(px(2, 0), 60); // entry 1 quadrant TR
        assert_eq!(px(0, 2), 90); // entry 2 quadrant BL
        assert_eq!(px(2, 2), 120); // entry 3 quadrant BR
    }

    #[test]
    fn cinepak_rejects_zero_dimensions() {
        let err = decompress_cinepak(&[0u8; 10], 0, 4, 24, &[]).expect_err("zero width must fail");
        assert!(matches!(err, BioFormatsError::InvalidData(_)));
    }

    #[test]
    fn cinepak_inter_frame_copies_previous_when_uncoded() {
        // Build a previous frame (solid 50 grayscale 4x4).
        let prev = vec![50u8; 16];
        // Inter strip with a 0x31 chunk whose single MB is flagged uncoded.
        // flags: top-level coded bit = 0 for the one MB -> copy from prev.
        let mut vectors = Vec::new();
        vectors.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // all flags 0
        let mut frame = cinepak_frame(4, 4, &[(0x31, vectors)]);
        // mark the strip as inter-coded (0x1100)
        frame[10] = 0x11;

        let out = decompress_cinepak(&frame, 4, 4, 8, &prev).expect("decode");
        assert_eq!(out, prev, "uncoded inter MB should copy previous frame");
    }

    /// Encode an RGB8 image to the given format in memory.
    fn encode_rgb(pixels: &[u8], w: u32, h: u32, format: image::ImageFormat) -> Vec<u8> {
        let img = image::RgbImage::from_raw(w, h, pixels.to_vec()).expect("rgb image");
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, format)
            .expect("encode");
        buf.into_inner()
    }

    #[test]
    fn png_tile_decodes_to_interleaved_rgb() {
        // 2x2 RGB image with distinct pixels.
        let pixels = vec![
            10, 20, 30, // (0,0)
            40, 50, 60, // (1,0)
            70, 80, 90, // (0,1)
            100, 110, 120, // (1,1)
        ];
        let encoded = encode_rgb(&pixels, 2, 2, image::ImageFormat::Png);
        let out = decompress_png(&encoded).expect("PNG decode");
        assert_eq!(out, pixels, "PNG tile must decode to interleaved RGB bytes");
    }

    #[test]
    fn bmp_tile_decodes_to_interleaved_rgb() {
        let pixels = vec![10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let encoded = encode_rgb(&pixels, 2, 2, image::ImageFormat::Bmp);
        let out = decompress_bmp(&encoded).expect("BMP decode");
        assert_eq!(out, pixels, "BMP tile must decode to interleaved RGB bytes");
    }

    #[test]
    fn png_decode_rejects_garbage() {
        let err = decompress_png(&[0u8; 16]).expect_err("garbage must fail");
        assert!(matches!(err, BioFormatsError::Codec(_)));
    }
    #[test]
    fn jpeg2000_roundtrip_gray8_is_lossless() {
        let w = 16u32;
        let h = 12u32;
        // Ramp pattern, one 8-bit gray component.
        let pixels: Vec<u8> = (0..(w * h)).map(|i| (i % 251) as u8).collect();
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bf_jp2_gray_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, w, h, 1, 8, false, &path).expect("encode gray JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let decoded = decompress_jpeg2000(&bytes).expect("decode JP2");
        let _ = std::fs::remove_file(&path);
        assert_eq!(decoded, pixels, "lossless grayscale JP2 must round-trip");
    }
    #[test]
    fn jpeg2000_roundtrip_rgb8_is_lossless() {
        let w = 10u32;
        let h = 8u32;
        // Interleaved RGB ramp.
        let mut pixels: Vec<u8> = Vec::with_capacity((w * h * 3) as usize);
        for i in 0..(w * h) {
            pixels.push((i % 256) as u8);
            pixels.push(((i * 3) % 256) as u8);
            pixels.push(((i * 7) % 256) as u8);
        }
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bf_jp2_rgb_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, w, h, 3, 8, false, &path).expect("encode RGB JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let decoded = decompress_jpeg2000(&bytes).expect("decode JP2");
        let _ = std::fs::remove_file(&path);
        assert_eq!(decoded, pixels, "lossless RGB JP2 must round-trip");
    }

    fn crop_interleaved(
        pixels: &[u8],
        width: u32,
        channels: usize,
        bytes_per_sample: usize,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let bytes_per_pixel = channels * bytes_per_sample;
        let row_bytes = width as usize * bytes_per_pixel;
        let crop_row_bytes = w as usize * bytes_per_pixel;
        let mut out = Vec::with_capacity(crop_row_bytes * h as usize);
        for row in y as usize..(y + h) as usize {
            let start = row * row_bytes + x as usize * bytes_per_pixel;
            out.extend_from_slice(&pixels[start..start + crop_row_bytes]);
        }
        out
    }

    #[test]
    fn jpeg2000_subsampled_window_uses_reference_grid_coordinates() {
        let luma = openjp2::ImageComponent::new(5, 2, 8, false, (0..10).collect()).unwrap();
        let mut chroma = openjp2::ImageComponent::new(3, 1, 8, false, vec![10, 20, 30]).unwrap();
        chroma.dx = 2;
        chroma.dy = 2;
        let image =
            openjp2::Image::new(5, 2, openjp2::ColorSpace::Unknown, vec![luma, chroma]).unwrap();
        let window = pack_jpeg2000_window(&image, true, 1, 1, 4, 1).unwrap();
        assert_eq!(window, [6, 10, 7, 20, 8, 20, 9, 30]);
        assert!(pack_jpeg2000_window(&image, true, 2, 1, 4, 1).is_err());
    }

    /// Java J2KReadState.readSubsampledRaster converts 3-band codestreams
    /// with subsampled chroma (Aperio TIFF compression 33003) to RGB.
    #[test]
    fn jpeg2000_subsampled_chroma_is_converted_ycbcr_to_rgb_like_jai() {
        let luma = openjp2::ImageComponent::new(4, 1, 8, false, vec![100, 100, 200, 10]).unwrap();
        let mut cb = openjp2::ImageComponent::new(2, 1, 8, false, vec![128, 200]).unwrap();
        let mut cr = openjp2::ImageComponent::new(2, 1, 8, false, vec![128, 60]).unwrap();
        cb.dx = 2;
        cr.dx = 2;
        let image =
            openjp2::Image::new(4, 1, openjp2::ColorSpace::Unknown, vec![luma, cb, cr]).unwrap();
        let out = pack_jpeg2000_window(&image, true, 0, 0, 4, 1).unwrap();
        // Neutral chroma: R = Y, B = (int)(Y - 0.886), G = (int)(Y - 0.1228785).
        // Pixel 2: Y=200, Cb=72, Cr=-68 -> R=95, G=(int)(200-24.77736+48.56152-0.1228785)=223,
        // B=(int)(200+127.584-0.886)=326 -> 255. Pixel 3: Y=10 -> R=(int)(-94.856)=-94 -> 0,
        // G=(int)(10-24.77736+48.56152-0.1228785)=33, B=(int)(136.698)=136.
        assert_eq!(out, [100, 99, 99, 100, 99, 99, 95, 223, 255, 0, 33, 136]);

        // Full-size components (e.g. 33005 RGB / MCT codestreams) are untouched.
        let comps = (0..3)
            .map(|_| openjp2::ImageComponent::new(2, 1, 8, false, vec![10, 20]).unwrap())
            .collect();
        let rgb = openjp2::Image::new(2, 1, openjp2::ColorSpace::Unknown, comps).unwrap();
        assert_eq!(
            pack_jpeg2000_window(&rgb, true, 0, 0, 2, 1).unwrap(),
            [10, 10, 10, 20, 20, 20]
        );
    }

    #[test]
    fn jpeg2000_region_decode_matches_full_decode_crop_gray8() {
        let width = 16u32;
        let height = 12u32;
        let pixels: Vec<u8> = (0..(width * height)).map(|i| (i % 251) as u8).collect();
        let path =
            std::env::temp_dir().join(format!("bf_jp2_region_gray_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, width, height, 1, 8, false, &path).expect("encode gray JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let full = decompress_jpeg2000(&bytes).expect("decode full JP2");
        let region = decompress_jpeg2000_region_with_endianness(&bytes, true, 3, 2, 7, 5, 0)
            .expect("region");
        let _ = std::fs::remove_file(&path);

        assert_eq!(
            region,
            crop_interleaved(&full, width, 1, 1, 3, 2, 7, 5),
            "region decode must match full decode plus crop"
        );
    }

    #[test]
    fn jpeg2000_region_decode_matches_full_decode_crop_rgb8() {
        let width = 10u32;
        let height = 8u32;
        let mut pixels = Vec::with_capacity((width * height * 3) as usize);
        for i in 0..(width * height) {
            pixels.push((i % 256) as u8);
            pixels.push(((i * 3) % 256) as u8);
            pixels.push(((i * 7) % 256) as u8);
        }
        let path =
            std::env::temp_dir().join(format!("bf_jp2_region_rgb_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, width, height, 3, 8, false, &path).expect("encode RGB JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let full = decompress_jpeg2000(&bytes).expect("decode full JP2");
        let region = decompress_jpeg2000_region_with_endianness(&bytes, true, 1, 1, 6, 4, 0)
            .expect("region");
        let _ = std::fs::remove_file(&path);

        assert_eq!(
            region,
            crop_interleaved(&full, width, 3, 1, 1, 1, 6, 4),
            "RGB region decode must match full decode plus crop"
        );
    }

    /// Region + reduce must equal the reduced full decode cropped, for odd
    /// sizes, nonzero origins, tiles, 9/7 and 5/3 wavelets, 8/12/16-bit
    /// signed and unsigned samples, 1/3 components, sub-sampled chroma (the
    /// unaligned fallback and JAI YCbCr conversion) and both byte orders.
    #[test]
    fn jpeg2000_region_reduce_matches_reduced_full_decode_crop() {
        let mut seed = 0x2545_f491_u32;
        let mut next = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n.max(1)
        };
        let mut checked = 0usize;
        for &(width, height) in &[(65u32, 67u32), (48, 40)] {
            for &(ox, oy) in &[(0u32, 0u32), (3, 5)] {
                for &(prec, signed, comps, sub, irreversible, tiled) in &[
                    (8u8, false, 1usize, 1u32, false, false),
                    (8, false, 3, 1, true, true),
                    (12, false, 1, 1, false, true),
                    (16, false, 1, 1, true, false),
                    (16, true, 1, 1, false, false),
                    (8, true, 3, 1, false, false),
                    (16, false, 3, 1, false, true),
                    (8, false, 3, 2, false, false),
                    (8, false, 3, 2, true, true),
                ] {
                    let max = 1i64 << prec;
                    let components = (0..comps)
                        .map(|c| {
                            let dx = if c == 0 { 1 } else { sub };
                            let cw = (ox + width).div_ceil(dx) - ox.div_ceil(dx);
                            let ch = (oy + height).div_ceil(dx) - oy.div_ceil(dx);
                            let data = (0..cw * ch)
                                .map(|i| {
                                    let v = (i64::from(i) * 37
                                        + i64::from(i / cw) * 11
                                        + c as i64 * 1000)
                                        % max;
                                    (if signed { v - max / 2 } else { v }) as i32
                                })
                                .collect();
                            openjp2::ImageComponent::new(cw, ch, prec, signed, data)
                                .unwrap()
                                .with_subsampling(dx, dx)
                        })
                        .collect();
                    let image = openjp2::Image::new(
                        width,
                        height,
                        openjp2::ColorSpace::Unknown,
                        components,
                    )
                    .unwrap()
                    .with_origin(ox, oy);
                    let mut encoder = openjp2::Encoder::new()
                        .resolutions(4)
                        .irreversible(irreversible);
                    // The encoder rejects tiled sub-sampled images with a
                    // shifted origin ("Size mismatch between tile data and
                    // image component data"); decode-side coverage is
                    // unaffected.
                    if tiled && !(sub > 1 && (ox, oy) != (0, 0)) {
                        encoder = encoder.tile_size(16, 16);
                    }
                    let bytes = encoder.encode(&image).expect("encode");
                    for reduce in 0..4u32 {
                        let scale = 1u32 << reduce;
                        let (rx0, ry0) = (ox.div_ceil(scale), oy.div_ceil(scale));
                        let rw = (ox + width).div_ceil(scale) - rx0;
                        let rh = (oy + height).div_ceil(scale) - ry0;
                        for little_endian in [true, false] {
                            let full = decompress_jpeg2000_with_endianness_and_reduce(
                                &bytes,
                                little_endian,
                                reduce,
                            )
                            .expect("reduced full decode");
                            let channels = if comps == 3 { 3 } else { 1 };
                            let bps = full.len() / (rw * rh) as usize / channels;
                            let mut windows = vec![
                                (0, 0, rw, rh),
                                (0, 0, 1, 1),
                                (rw - 1, rh - 1, 1, 1),
                                (rw - 1, 0, 1, rh),
                                (0, rh - 1, rw, 1),
                            ];
                            for _ in 0..12 {
                                let x = next(rw);
                                let y = next(rh);
                                windows.push((x, y, 1 + next(rw - x), 1 + next(rh - y)));
                            }
                            for (x, y, w, h) in windows {
                                let region = decompress_jpeg2000_region_with_endianness(
                                    &bytes,
                                    little_endian,
                                    rx0 + x,
                                    ry0 + y,
                                    w,
                                    h,
                                    reduce,
                                )
                                .expect("region decode");
                                assert_eq!(
                                    region,
                                    crop_interleaved(&full, rw, channels, bps, x, y, w, h),
                                    "{width}x{height} origin ({ox},{oy}) prec {prec} signed {signed} \
                                     comps {comps} sub {sub} irrev {irreversible} tiled {tiled} \
                                     reduce {reduce} le {little_endian} window ({x},{y},{w},{h})"
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 2000);
    }

    /// OpenJPEG's partial 9/7 inverse wavelet (C 2.5.2 and openjp2 alike)
    /// decodes sample (491, 208) of this irreversible codestream as 108
    /// where the whole-image decode gives 109. Irreversible codestreams
    /// therefore take the full decode + window path.
    #[test]
    fn jpeg2000_irreversible_region_matches_full_decode() {
        let (w, h) = (679u32, 300u32);
        let data = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                (((x * 7 + y * 3) ^ (x * y / 13)) % 256) as i32
            })
            .collect();
        let component = openjp2::ImageComponent::new(w, h, 8, false, data).unwrap();
        let image =
            openjp2::Image::new(w, h, openjp2::ColorSpace::Unknown, vec![component]).unwrap();
        let bytes = openjp2::Encoder::new()
            .irreversible(true)
            .encode(&image)
            .unwrap();
        let full = decompress_jpeg2000_with_endianness_and_reduce(&bytes, true, 0).unwrap();
        for (x, y, rw, rh) in [(491, 208, 1, 1), (365, 196, 127, 72)] {
            assert_eq!(
                decompress_jpeg2000_region_with_endianness(&bytes, true, x, y, rw, rh, 0).unwrap(),
                crop_interleaved(&full, w, 1, 1, x, y, rw, rh)
            );
        }
    }

    #[test]
    fn jpeg2000_roundtrip_gray16_is_lossless() {
        let w = 8u32;
        let h = 8u32;
        let mut pixels: Vec<u8> = Vec::with_capacity((w * h * 2) as usize);
        for i in 0..(w * h) {
            let v = ((i * 257) % 65536) as u16;
            pixels.extend_from_slice(&v.to_le_bytes());
        }
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bf_jp2_gray16_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, w, h, 1, 16, false, &path).expect("encode gray16 JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let decoded = decompress_jpeg2000(&bytes).expect("decode JP2");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            decoded, pixels,
            "lossless 16-bit grayscale JP2 must round-trip"
        );
    }
    #[test]
    fn jpeg2000_decode_can_emit_big_endian_samples() {
        let w = 4u32;
        let h = 3u32;
        let values: Vec<u16> = (0..(w * h)).map(|i| 0x0100u16 + i as u16).collect();
        let pixels: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let path = std::env::temp_dir().join(format!("bf_jp2_be16_{}.jp2", std::process::id()));
        compress_jpeg2000(&pixels, w, h, 1, 16, false, &path).expect("encode gray16 JP2");
        let bytes = std::fs::read(&path).expect("read JP2 back");
        let decoded = decompress_jpeg2000_with_endianness(&bytes, false).expect("decode JP2 as BE");
        let _ = std::fs::remove_file(&path);
        let expected: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn jpegxr_bgr_and_bgra_are_normalized_to_rgb_order() {
        let mut bgr = vec![1, 2, 3, 4, 5, 6];
        normalize_jpegxr_output(&mut bgr, JpegxrPixelLayout::Bgr8);
        assert_eq!(bgr, vec![3, 2, 1, 6, 5, 4]);

        let mut bgrx = vec![1, 2, 3, 4, 5, 6, 7, 8];
        normalize_jpegxr_output(&mut bgrx, JpegxrPixelLayout::Bgrx8);
        assert_eq!(bgrx, vec![3, 2, 1, 4, 7, 6, 5, 8]);

        let mut bgra = vec![1, 2, 3, 4, 5, 6, 7, 8];
        normalize_jpegxr_output(&mut bgra, JpegxrPixelLayout::Bgra8);
        assert_eq!(bgra, vec![3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn jpegxr_row_size_uses_declared_bit_depth() {
        assert_eq!(
            JpegxrPixelLayout::Other {
                bits_per_pixel: 128
            }
            .row_bytes(2),
            Some(32)
        );
        assert_eq!(
            JpegxrPixelLayout::Other { bits_per_pixel: 12 }.row_bytes(3),
            Some(5)
        );
    }

    // ── BP regressions ──────────────────────────────────────────────────────

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn lossless_jpeg_point_transform_restarts_and_separate_scans() {
        // 5x4 12-bit RGB, predictor 4, Pt = 2, DRI = one row, one scan per
        // component; checked against libjpeg-turbo 3.1. jpeg-decoder failed
        // ("not all components have data") and mispredicted Pt/restarts.
        let data = hex(
            "ffd8ffc400240000000000110000000000000000000000000102030405060708090a0b0c0d0e0f10\
             ffc300110c0004000503011100021100031100ffdd00040005ffda000801010004000253fe7c67c6\
             7c67c9ffd04159f19f19f21f1fffd13d83e33e43e33e3fffd24e10f914311f19f1ff00ffda000801\
             020004000253fe994a6549952929ffd04e11494a6549952928ffd14c25494a654994a655ffd24472\
             654a4a132a4cabffda00080103000400024ffce70e70e70e6fffd04699ce1ce1cd9ce7ffd13a639c\
             39b39c39cfffd249e8e6d5ce9ce1ce7fffd9",
        );
        let expected: Vec<u16> = vec![
            0, 0, 4092, 396, 1188, 3696, 792, 2380, 3300, 1188, 3572, 2904, 1588, 668, 2504, 1200,
            3600, 2892, 1596, 696, 2496, 1992, 1888, 2100, 2392, 3080, 1700, 2788, 172, 1304, 2400,
            3108, 1692, 2796, 204, 1296, 3196, 1396, 896, 3592, 2584, 500, 3988, 3776, 104, 3600,
            2616, 492, 4000, 3808, 92, 300, 900, 3792, 696, 2092, 3396, 1092, 3284, 3000,
        ];
        let out = decompress_jpeg(&data).expect("lossless JPEG decodes");
        let samples: Vec<u16> = out
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        assert_eq!(samples, expected);
    }

    #[test]
    fn lossless_jpeg_rejects_frame_larger_than_data() {
        // 65535x65535 SOF3 in a few dozen bytes must not allocate 8 GiB.
        let mut data =
            hex("ffd8ffc400140000010000000000000000000000000000000000ffc3000b10ffffffff01011100");
        data.extend_from_slice(&hex("ffda0008010100000100000000ffd9"));
        assert!(decompress_jpeg(&data).is_err());
    }

    #[test]
    fn lzw_without_end_code_returns_decoded_samples() {
        let plain: Vec<u8> = (0..3000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut encoded = weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)
            .encode(&plain)
            .unwrap();
        // Drop the end-of-information code (Java ome-codecs returns the data).
        let full = decompress_lzw(&encoded).unwrap();
        assert_eq!(full, plain);
        encoded.truncate(encoded.len() - 2);
        let out = decompress_lzw(&encoded).expect("missing EOI must not fail");
        assert!(out.len() >= plain.len() - 8 && plain.starts_with(&out));
    }

    #[test]
    fn lzw_old_style_lsb_stream_decodes() {
        let plain: Vec<u8> = (0..2000u32).map(|i| (i * 13 % 97) as u8).collect();
        let encoded = weezl::encode::Encoder::new(weezl::BitOrder::Lsb, 8)
            .encode(&plain)
            .unwrap();
        assert_eq!(&encoded[..1], &[0]);
        assert_eq!(decompress_lzw(&encoded).unwrap(), plain);
    }

    #[test]
    fn lzo1x_m1_matches_after_trailing_literals() {
        // liblzo2 lzo1x_999_compress output; the old decoder treated a token
        // below 16 after a match's trailing literals as a literal run.
        let data = hex(
            "176162636162642a170078797a090071ac01073031323334353637383932250071200603006162\
             780800110000",
        );
        let expected = b"abcabdabcabdabcabdxyzxyqabcabd012345678901234567890123456789\
qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqabxab";
        assert_eq!(decompress_lzo(&data).unwrap(), expected.to_vec());
    }

    #[test]
    fn msvideo_eight_color_set_bit_selects_first_color_and_zero_word_is_a_block() {
        // 8-bit, 4x8 (two block rows). First (bottom) block: flags 0x0000 is a
        // 2-color block (colors 1,2), not end of stream. Second (top) block:
        // 8-color, flags 0xffff -> first color of each quadrant pair.
        let data = [
            0x00, 0x00, 1, 2, // bottom block: all bits clear -> color b = 2
            0xff, 0xff, 10, 11, 20, 21, 30, 31, 40, 41, // byte_b >= 0x90: 8-color
        ];
        let out = decompress_msvideo(&data, 4, 8, 8, None).unwrap();
        // Bottom block rows 4..8 all 2.
        assert!(out[16..].iter().all(|&v| v == 2));
        // Top block: bottom-left quad (rows 2-3, cols 0-1) = 10, bottom-right 20,
        // top-left 30, top-right 40.
        assert_eq!(out[3 * 4], 10);
        assert_eq!(out[3 * 4 + 3], 20);
        assert_eq!(out[0], 30);
        assert_eq!(out[3], 40);
    }

    #[test]
    fn qtrle_repeat_code_minus_128_repeats_128_pixels() {
        // Opcode -128 negated as i8 overflowed (debug panic, release garbage).
        let mut data = vec![0, 0, 0, 0, 0, 0, 1, 0x80, 9, 8, 7, 0xff];
        let len = data.len() as u32;
        data[..4].copy_from_slice(&len.to_be_bytes());
        let out = decompress_qtrle(&data, 128, 1, 24).unwrap();
        assert_eq!(out, [9, 8, 7].repeat(128));
    }
}
