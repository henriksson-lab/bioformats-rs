//! MRC/CCP4 format reader and writer (used in electron microscopy / cryo-EM).
//!
//! Specification: MRC2014 — https://www.ccpem.ac.uk/mrc_format/mrc2014.php
//! Header is exactly 1024 bytes.

use crate::common::io::InputFile;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;
use crate::common::writer::FormatWriter;

// ---- header -----------------------------------------------------------------

const HEADER_SIZE: u64 = 1024;
const IMOD_STAMP: u32 = 1146047817; // 'IMOD' in ASCII little-endian

fn read_i32_le(data: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_u32_be(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_f32_le(data: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_i32_be(data: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}
fn read_f32_be(data: &[u8], off: usize) -> f32 {
    f32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn plausible_mode(mode: i32) -> bool {
    matches!(mode, 0 | 1 | 2 | 3 | 4 | 6 | 16)
}

fn plausible_dimension(value: i32) -> bool {
    value > 0 && value <= 1_000_000
}

fn endian_score(buf: &[u8], little_endian: bool) -> i32 {
    let read_i32 = if little_endian {
        read_i32_le
    } else {
        read_i32_be
    };
    let nx = read_i32(buf, 0);
    let ny = read_i32(buf, 4);
    let nz = read_i32(buf, 8);
    let mode = read_i32(buf, 12);
    let mapc = read_i32(buf, 64);
    let mapr = read_i32(buf, 68);
    let maps = read_i32(buf, 72);

    let mut score = 0;
    if plausible_dimension(nx) {
        score += 2;
    }
    if plausible_dimension(ny) {
        score += 2;
    }
    if plausible_dimension(nz) {
        score += 2;
    }
    if plausible_mode(mode) {
        score += 3;
    }
    if valid_axis_permutation(mapc, mapr, maps) {
        score += 2;
    }
    score
}

fn detect_little_endian(buf: &[u8]) -> bool {
    let le_score = endian_score(buf, true);
    let be_score = endian_score(buf, false);
    if le_score != be_score {
        return le_score > be_score;
    }

    // MRC2014 machine stamp, when present and not contradicted by header
    // plausibility, uses 0x44 for little-endian and 0x11 for big-endian.
    match buf[212] {
        0x11 => false,
        0x44 => true,
        _ => true,
    }
}

struct MrcHeader {
    nx: i32,
    ny: i32,
    nz: i32,
    mode: i32,
    nxstart: i32,
    nystart: i32,
    nzstart: i32,
    xlen: f32,
    ylen: f32,
    zlen: f32,
    mx: i32,
    my: i32,
    mz: i32,
    mapc: i32,
    mapr: i32,
    maps: i32,
    origin_x: f32,
    origin_y: f32,
    origin_z: f32,
    alpha: f32,
    beta: f32,
    gamma: f32,
    imod_stamp: u32,
    imod_flags: i32,
    ispg: i32,
    extended_header_size: i32,
    ext_type: String,
    min_value: f32,
    max_value: f32,
    mean_value: f32,
    little_endian: bool,
}

fn parse_header(buf: &[u8]) -> Result<MrcHeader> {
    if buf.len() < HEADER_SIZE as usize {
        return Err(BioFormatsError::Format("MRC header too short".into()));
    }

    // Some legacy MRC/IMOD files either omit the modern machine stamp or carry
    // a misleading first stamp byte. Prefer the endian interpretation that
    // yields plausible dimensions, mode, and axis metadata.
    let little_endian = detect_little_endian(buf);

    let (nx, ny, nz, mode) = if little_endian {
        (
            read_i32_le(buf, 0),
            read_i32_le(buf, 4),
            read_i32_le(buf, 8),
            read_i32_le(buf, 12),
        )
    } else {
        (
            read_i32_be(buf, 0),
            read_i32_be(buf, 4),
            read_i32_be(buf, 8),
            read_i32_be(buf, 12),
        )
    };

    // Cell dimensions (angstroms)
    let (xlen, ylen, zlen) = if little_endian {
        (
            read_f32_le(buf, 40),
            read_f32_le(buf, 44),
            read_f32_le(buf, 48),
        )
    } else {
        (
            read_f32_be(buf, 40),
            read_f32_be(buf, 44),
            read_f32_be(buf, 48),
        )
    };

    let (mx, my, mz) = if little_endian {
        (
            read_i32_le(buf, 28),
            read_i32_le(buf, 32),
            read_i32_le(buf, 36),
        )
    } else {
        (
            read_i32_be(buf, 28),
            read_i32_be(buf, 32),
            read_i32_be(buf, 36),
        )
    };

    let (nxstart, nystart, nzstart, mapc, mapr, maps) = if little_endian {
        (
            read_i32_le(buf, 16),
            read_i32_le(buf, 20),
            read_i32_le(buf, 24),
            read_i32_le(buf, 64),
            read_i32_le(buf, 68),
            read_i32_le(buf, 72),
        )
    } else {
        (
            read_i32_be(buf, 16),
            read_i32_be(buf, 20),
            read_i32_be(buf, 24),
            read_i32_be(buf, 64),
            read_i32_be(buf, 68),
            read_i32_be(buf, 72),
        )
    };

    let (origin_x, origin_y, origin_z) = if little_endian {
        (
            read_f32_le(buf, 196),
            read_f32_le(buf, 200),
            read_f32_le(buf, 204),
        )
    } else {
        (
            read_f32_be(buf, 196),
            read_f32_be(buf, 200),
            read_f32_be(buf, 204),
        )
    };

    let imod_stamp = if little_endian {
        read_u32_le(buf, 152)
    } else {
        read_u32_be(buf, 152)
    };
    let imod_flags = if little_endian {
        read_i32_le(buf, 156)
    } else {
        read_i32_be(buf, 156)
    };

    // Extended header size (bytes): at offset 92 in MRC2014
    let extended_header_size = if little_endian {
        read_i32_le(buf, 92)
    } else {
        read_i32_be(buf, 92)
    };

    // Cell angles (alpha/beta/gamma) at offsets 52/56/60, read in MRCReader.java
    // immediately after the cell dimensions.
    let (alpha, beta, gamma) = if little_endian {
        (
            read_f32_le(buf, 52),
            read_f32_le(buf, 56),
            read_f32_le(buf, 60),
        )
    } else {
        (
            read_f32_be(buf, 52),
            read_f32_be(buf, 56),
            read_f32_be(buf, 60),
        )
    };

    // Min/max/mean pixel values (DMIN/DMAX/DMEAN). Per MRCReader.java these are
    // read immediately after the 12-byte MAPC/MAPR/MAPS block (offset 76 = DMIN,
    // offset 80 = DMAX, offset 84 = DMEAN).
    let (min_value, max_value, mean_value) = if little_endian {
        (
            read_f32_le(buf, 76),
            read_f32_le(buf, 80),
            read_f32_le(buf, 84),
        )
    } else {
        (
            read_f32_be(buf, 76),
            read_f32_be(buf, 80),
            read_f32_be(buf, 84),
        )
    };

    // ISPG (space group number) at offset 88, read after DMEAN in MRCReader.java.
    let ispg = if little_endian {
        read_i32_le(buf, 88)
    } else {
        read_i32_be(buf, 88)
    };

    // Extended header type: 4-char string at offset 104 ("Extended header type").
    let ext_type = String::from_utf8_lossy(&buf[104..108])
        .trim_end_matches('\0')
        .trim()
        .to_string();

    Ok(MrcHeader {
        nx,
        ny,
        nz,
        mode,
        nxstart,
        nystart,
        nzstart,
        xlen,
        ylen,
        zlen,
        mx,
        my,
        mz,
        mapc,
        mapr,
        maps,
        origin_x,
        origin_y,
        origin_z,
        alpha,
        beta,
        gamma,
        imod_stamp,
        imod_flags,
        ispg,
        extended_header_size,
        ext_type,
        min_value,
        max_value,
        mean_value,
        little_endian,
    })
}

fn valid_axis_permutation(mapc: i32, mapr: i32, maps: i32) -> bool {
    matches!(
        (mapc, mapr, maps),
        (1, 2, 3) | (1, 3, 2) | (2, 1, 3) | (2, 3, 1) | (3, 1, 2) | (3, 2, 1)
    )
}

fn pixel_type_from_mode(mode: i32, imod_stamp: u32, imod_flags: i32) -> PixelType {
    match mode {
        0 => {
            // In IMOD, bit 0 of IMODFLAGS indicates signed
            if imod_stamp == IMOD_STAMP && (imod_flags & 1) != 0 {
                PixelType::Int8
            } else {
                PixelType::Uint8
            }
        }
        1 => PixelType::Int16,
        2 => PixelType::Float32,
        3 => PixelType::Int16, // real and imaginary components
        4 => PixelType::Float32,
        6 => PixelType::Uint16,
        16 => PixelType::Uint8, // RGB uint8 (3-channel)
        _ => unreachable!("checked by plausible_mode"),
    }
}

fn mode_from_pixel_type(pt: PixelType, is_rgb: bool) -> i32 {
    if is_rgb {
        return 16;
    }
    match pt {
        PixelType::Uint8 | PixelType::Int8 => 0,
        PixelType::Int16 => 1,
        PixelType::Float32 => 2,

        PixelType::Uint16 => 6,
        _ => unreachable!("validated MRC writer type"),
    }
}

// ---- reader -----------------------------------------------------------------

pub struct MrcReader {
    path: Option<PathBuf>,
    file: Option<InputFile>,
    meta: Option<ImageMetadata>,
    data_offset: u64,
}

impl MrcReader {
    pub fn new() -> Self {
        MrcReader {
            path: None,
            file: None,
            meta: None,
            data_offset: 0,
        }
    }
}

impl Default for MrcReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for MrcReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "mrc" | "st" | "ali" | "map" | "rec" | "mrcs"
                )
            })
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // MRC2014: bytes 208-211 = "MAP " (with space)
        if header.len() >= 212 && &header[208..212] == b"MAP " {
            return true;
        }
        // A legacy header has no MAP signature. Dimensions alone also
        // match Leica LOF, whose UTF-16 type name falls in the mode field.
        // Explicit MRC extensions still allow legacy vendor-specific modes.
        if header.len() < 16 {
            return false;
        }
        [read_i32_le, read_i32_be].into_iter().any(|read| {
            plausible_mode(read(header, 12))
                && [0, 4, 8]
                    .into_iter()
                    .all(|off| (1..65536).contains(&read(header, off)))
        })
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = InputFile::open(path)?;
        let mut buf = vec![0u8; HEADER_SIZE as usize];
        f.read_exact(&mut buf).map_err(BioFormatsError::Io)?;

        let hdr = parse_header(&buf)?;
        if !plausible_mode(hdr.mode) {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Unsupported MRC mode {}",
                hdr.mode
            )));
        }
        let mut pixel_type = pixel_type_from_mode(hdr.mode, hdr.imod_stamp, hdr.imod_flags);
        // EMAN2 stores unsigned mode-1 data. Both signed endpoints are valid.
        if hdr.mode == 1
            && (hdr.min_value < f32::from(i16::MIN) || hdr.max_value > f32::from(i16::MAX))
        {
            pixel_type = PixelType::Uint16;
        }
        // Complex samples share one logical channel, just as RGB components do.
        let is_rgb = matches!(hdr.mode, 3 | 4 | 16);
        let spp = match hdr.mode {
            16 => 3,
            3 | 4 => 2,
            _ => 1,
        };

        if hdr.nx <= 0 || hdr.ny <= 0 || hdr.nz <= 0 {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "MRC header dimensions must be positive: nx={}, ny={}, nz={}",
                hdr.nx, hdr.ny, hdr.nz
            )));
        }
        let nx = hdr.nx as u32;
        let ny = hdr.ny as u32;
        let nz = hdr.nz as u32;

        let data_offset = HEADER_SIZE + hdr.extended_header_size.max(0) as u64;
        let _plane_bytes = (nx as u64)
            .checked_mul(ny as u64)
            .and_then(|v| v.checked_mul(spp as u64))
            .and_then(|v| v.checked_mul(pixel_type.bytes_per_sample() as u64))
            .ok_or_else(|| BioFormatsError::Format("MRC plane byte count overflows".into()))?;
        // Per MRCReader.java the rows are always flipped (lower-left origin).
        let flip_y = true;

        // Physical pixel size (if available)
        let mut series_metadata = std::collections::HashMap::new();
        if spp == 2 {
            series_metadata.insert(
                "ComplexComponents".into(),
                MetadataValue::String("real,imaginary".into()),
            );
        }
        series_metadata.insert("MapColumnAxis".into(), MetadataValue::Int(hdr.mapc as i64));
        series_metadata.insert("MapRowAxis".into(), MetadataValue::Int(hdr.mapr as i64));
        series_metadata.insert("MapSectionAxis".into(), MetadataValue::Int(hdr.maps as i64));
        series_metadata.insert("ColumnStart".into(), MetadataValue::Int(hdr.nxstart as i64));
        series_metadata.insert("RowStart".into(), MetadataValue::Int(hdr.nystart as i64));
        series_metadata.insert(
            "SectionStart".into(),
            MetadataValue::Int(hdr.nzstart as i64),
        );
        series_metadata.insert("OriginX".into(), MetadataValue::Float(hdr.origin_x as f64));
        series_metadata.insert("OriginY".into(), MetadataValue::Float(hdr.origin_y as f64));
        series_metadata.insert("OriginZ".into(), MetadataValue::Float(hdr.origin_z as f64));
        series_metadata.insert("FlipY".into(), MetadataValue::Bool(flip_y));

        // Named header metadata, mirroring the addGlobalMeta() calls in
        // MRCReader.initFile (offsets in the 1024-byte MRC2014 header).
        series_metadata.insert("Grid size (X)".into(), MetadataValue::Int(hdr.mx as i64));
        series_metadata.insert("Grid size (Y)".into(), MetadataValue::Int(hdr.my as i64));
        series_metadata.insert("Grid size (Z)".into(), MetadataValue::Int(hdr.mz as i64));
        series_metadata.insert(
            "Cell size (X)".into(),
            MetadataValue::Float(hdr.xlen as f64),
        );
        series_metadata.insert(
            "Cell size (Y)".into(),
            MetadataValue::Float(hdr.ylen as f64),
        );
        series_metadata.insert(
            "Cell size (Z)".into(),
            MetadataValue::Float(hdr.zlen as f64),
        );
        series_metadata.insert("Alpha angle".into(), MetadataValue::Float(hdr.alpha as f64));
        series_metadata.insert("Beta angle".into(), MetadataValue::Float(hdr.beta as f64));
        series_metadata.insert("Gamma angle".into(), MetadataValue::Float(hdr.gamma as f64));
        series_metadata.insert(
            "Minimum pixel value".into(),
            MetadataValue::Float(hdr.min_value as f64),
        );
        series_metadata.insert(
            "Maximum pixel value".into(),
            MetadataValue::Float(hdr.max_value as f64),
        );
        series_metadata.insert(
            "Mean pixel value".into(),
            MetadataValue::Float(hdr.mean_value as f64),
        );
        series_metadata.insert("ISPG".into(), MetadataValue::Int(hdr.ispg as i64));
        series_metadata.insert("Is data cube".into(), MetadataValue::Bool(hdr.ispg == 1));
        series_metadata.insert(
            "Extended header type".into(),
            MetadataValue::String(hdr.ext_type.clone()),
        );
        let unit = if hdr.ext_type == "AGAR" {
            "Micrometer"
        } else {
            "Angstrom"
        };
        for (axis, length, count) in [
            ("X", hdr.xlen, hdr.mx),
            ("Y", hdr.ylen, hdr.my),
            ("Z", hdr.zlen, hdr.mz),
        ] {
            if count > 0 && length > 0.0 && length.is_finite() {
                series_metadata.insert(
                    format!("PhysicalSize{axis}{unit}"),
                    MetadataValue::Float(f64::from(length) / f64::from(count)),
                );
            }
        }

        self.meta = Some(ImageMetadata {
            size_x: nx,
            size_y: ny,
            size_z: nz,
            size_c: spp,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (pixel_type.bytes_per_sample() * 8) as u16,
            image_count: nz,
            dimension_order: if is_rgb {
                DimensionOrder::XYCZT
            } else {
                DimensionOrder::XYZTC
            },
            is_rgb,
            is_interleaved: true,
            is_indexed: false,
            is_little_endian: hdr.little_endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.data_offset = data_offset;
        self.file = Some(f);
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.file = None;
        self.path = None;
        self.meta = None;
        Ok(())
    }

    fn series_count(&self) -> usize {
        1
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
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
        validate_region("MRC", meta.size_x, meta.size_y, x, y, w, h)?;
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let bpp = u64::from(meta.size_c) * meta.pixel_type.bytes_per_sample() as u64;
        let stride = u64::from(meta.size_x) * bpp;
        // set_id checks that a full plane fits in u64.
        let plane_size = stride * u64::from(meta.size_y);
        let overflow = || BioFormatsError::Format("MRC data offset or length overflows".into());
        let offset = plane_size
            .checked_mul(plane_index.into())
            .and_then(|n| self.data_offset.checked_add(n))
            .ok_or_else(overflow)?;
        let row_bytes = usize::try_from(u64::from(w) * bpp).map_err(|_| overflow())?;
        if offset.checked_add(plane_size).ok_or_else(overflow)? > file.len()? {
            return Err(BioFormatsError::InvalidData("Truncated MRC plane".into()));
        }
        let mut out = vec![0; row_bytes.checked_mul(h as usize).ok_or_else(overflow)?];
        let start = offset + u64::from(meta.size_y - y - h) * stride + u64::from(x) * bpp;
        crate::common::io::read_raw_rows(file, start, stride, row_bytes, &mut out)?;
        // MRC uses a lower-left origin. Swap complete rows, including all
        // three channels for RGB, without allocating a second plane.
        let (top, bottom) = out.split_at_mut((h as usize / 2) * row_bytes);
        for (a, b) in top
            .chunks_exact_mut(row_bytes)
            .zip(bottom.rchunks_exact_mut(row_bytes))
        {
            a.swap_with_slice(b);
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
        use crate::common::metadata::MetadataValue;
        use crate::common::ome_metadata::OmeMetadata;
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        let img = &mut ome.images[0];
        let get_f = |k: &str| -> Option<f64> {
            if let Some(MetadataValue::Float(v)) = meta.series_metadata.get(k) {
                Some(*v)
            } else {
                None
            }
        };
        // AGAR records cell lengths in micrometres. Other MRC headers use Å.
        let spacing = |axis: &str| {
            if let Some(value) = get_f(&format!("PhysicalSize{axis}Micrometer")) {
                (Some(value), Some("µm".into()))
            } else if let Some(value) = get_f(&format!("PhysicalSize{axis}Angstrom")) {
                (Some(value), Some("Å".into()))
            } else {
                (None, None)
            }
        };
        (img.physical_size_x, img.physical_size_x_unit) = spacing("X");
        (img.physical_size_y, img.physical_size_y_unit) = spacing("Y");
        (img.physical_size_z, img.physical_size_z_unit) = spacing("Z");
        // Java leaves the default image name (the file name).
        if let Some(p) = self.path.as_ref() {
            img.name = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
        }
        Some(ome)
    }
}

// ---- writer -----------------------------------------------------------------

pub struct MrcWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl MrcWriter {
    pub fn new() -> Self {
        MrcWriter {
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for MrcWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn bytes_as_little_endian(meta: &ImageMetadata, data: &[u8]) -> Vec<u8> {
    let bps = meta.pixel_type.bytes_per_sample();
    if meta.is_little_endian || bps <= 1 {
        return data.to_vec();
    }
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(bps) {
        chunk.reverse();
    }
    out
}

impl FormatWriter for MrcWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "mrc" | "mrcs" | "map" | "ccp4"
                )
            })
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if meta.size_t.max(1) > 1 || (meta.size_c.max(1) > 1 && !meta.is_rgb) {
            return Err(BioFormatsError::UnsupportedFormat(
                "MRC writer preserves only Z stacks and RGB samples, not non-RGB C/T axes".into(),
            ));
        }
        let valid = if meta.is_rgb {
            meta.size_c == 3 && meta.is_interleaved && meta.pixel_type == PixelType::Uint8
        } else {
            matches!(
                meta.pixel_type,
                PixelType::Uint8
                    | PixelType::Int8
                    | PixelType::Int16
                    | PixelType::Uint16
                    | PixelType::Float32
            )
        };
        if !valid
            || [meta.size_x, meta.size_y, meta.image_count]
                .iter()
                .any(|&v| v > i32::MAX as u32)
        {
            return Err(BioFormatsError::UnsupportedFormat("MRC requires supported scalar samples or interleaved RGB8 and dimensions fitting signed 32-bit fields".into()));
        }
        self.meta = Some(meta.clone());
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        self.path = Some(path.to_path_buf());
        self.planes.clear();
        Ok(())
    }

    fn save_bytes(&mut self, idx: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "MRC",
            meta,
            self.planes.len(),
            idx,
            data.len(),
        )?;
        self.planes.push(bytes_as_little_endian(meta, data));
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let _path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("MRC", meta, self.planes.len())?;
        let meta = self.meta.take().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.take().ok_or(BioFormatsError::NotInitialized)?;

        let f = File::create(&path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        let nx = meta.size_x as i32;
        let ny = meta.size_y as i32;
        let nz = self.planes.len() as i32;
        let mode = mode_from_pixel_type(meta.pixel_type, meta.is_rgb);

        // Build 1024-byte header (little-endian, MRC2014)
        let mut hdr = vec![0u8; 1024];
        hdr[0..4].copy_from_slice(&nx.to_le_bytes());
        hdr[4..8].copy_from_slice(&ny.to_le_bytes());
        hdr[8..12].copy_from_slice(&nz.to_le_bytes());
        hdr[12..16].copy_from_slice(&mode.to_le_bytes());
        // MX, MY, MZ (grid sampling = image size)
        hdr[28..32].copy_from_slice(&nx.to_le_bytes());
        hdr[32..36].copy_from_slice(&ny.to_le_bytes());
        hdr[36..40].copy_from_slice(&nz.to_le_bytes());
        // CELLA (cell = image dims in Å; default 1 Å/pixel)
        let xl = (nx as f32).to_le_bytes();
        let yl = (ny as f32).to_le_bytes();
        let zl = (nz as f32).to_le_bytes();
        hdr[40..44].copy_from_slice(&xl);
        hdr[44..48].copy_from_slice(&yl);
        hdr[48..52].copy_from_slice(&zl);
        // Cell angles (90, 90, 90)
        let ninety = 90.0f32.to_le_bytes();
        hdr[52..56].copy_from_slice(&ninety);
        hdr[56..60].copy_from_slice(&ninety);
        hdr[60..64].copy_from_slice(&ninety);
        // MAPC, MAPR, MAPS = 1, 2, 3
        hdr[64..68].copy_from_slice(&1i32.to_le_bytes());
        hdr[68..72].copy_from_slice(&2i32.to_le_bytes());
        hdr[72..76].copy_from_slice(&3i32.to_le_bytes());
        // MAP identifier (MRC2014)
        hdr[208..212].copy_from_slice(b"MAP ");
        // Endian stamp: little-endian = 0x44 0x44 0x00 0x00
        hdr[212] = 0x44;
        hdr[213] = 0x44;
        // NVERSION = 20140
        hdr[108..112].copy_from_slice(&20140i32.to_le_bytes());
        if mode == 0 {
            hdr[152..156].copy_from_slice(&IMOD_STAMP.to_le_bytes());
            hdr[156..160]
                .copy_from_slice(&i32::from(meta.pixel_type == PixelType::Int8).to_le_bytes());
        }

        w.write_all(&hdr).map_err(BioFormatsError::Io)?;

        // Write planes (flip rows — MRC is bottom-up)
        let samples = if meta.is_rgb {
            meta.size_c.max(1) as usize
        } else {
            1
        };
        let row_bytes = meta.size_x as usize * samples * meta.pixel_type.bytes_per_sample();
        for plane in &self.planes {
            for row in (0..meta.size_y as usize).rev() {
                w.write_all(&plane[row * row_bytes..(row + 1) * row_bytes])
                    .map_err(BioFormatsError::Io)?;
            }
        }
        w.flush().map_err(BioFormatsError::Io)?;
        self.planes.clear();
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_mrc_path(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_rs_{name}_{nonce}.mrc"))
    }

    fn write_mrc_fixture(
        name: &str,
        mapc: i32,
        mapr: i32,
        maps: i32,
        nystart: i32,
        origin_y: f32,
    ) -> PathBuf {
        let path = temp_mrc_path(name);
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[0..4].copy_from_slice(&2i32.to_le_bytes());
        bytes[4..8].copy_from_slice(&2i32.to_le_bytes());
        bytes[8..12].copy_from_slice(&1i32.to_le_bytes());
        bytes[12..16].copy_from_slice(&0i32.to_le_bytes());
        bytes[20..24].copy_from_slice(&nystart.to_le_bytes());
        bytes[28..32].copy_from_slice(&2i32.to_le_bytes());
        bytes[32..36].copy_from_slice(&2i32.to_le_bytes());
        bytes[36..40].copy_from_slice(&1i32.to_le_bytes());
        bytes[40..44].copy_from_slice(&2.0f32.to_le_bytes());
        bytes[44..48].copy_from_slice(&2.0f32.to_le_bytes());
        bytes[48..52].copy_from_slice(&1.0f32.to_le_bytes());
        bytes[64..68].copy_from_slice(&mapc.to_le_bytes());
        bytes[68..72].copy_from_slice(&mapr.to_le_bytes());
        bytes[72..76].copy_from_slice(&maps.to_le_bytes());
        bytes[200..204].copy_from_slice(&origin_y.to_le_bytes());
        bytes[208..212].copy_from_slice(b"MAP ");
        bytes[212] = 0x44;
        bytes[213] = 0x44;
        bytes[220..224].copy_from_slice(&20140i32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn write_imod_signed_mode0_fixture() -> PathBuf {
        let path = write_mrc_fixture("imod_signed_mode0", 1, 2, 3, 0, 0.0);
        let mut bytes = fs::read(&path).unwrap();
        bytes[152..156].copy_from_slice(&IMOD_STAMP.to_le_bytes());
        bytes[156..160].copy_from_slice(&1i32.to_le_bytes());
        bytes[HEADER_SIZE as usize..HEADER_SIZE as usize + 4]
            .copy_from_slice(&[0x80, 0xff, 0x00, 0x7f]);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn write_old_big_endian_mode0_fixture() -> PathBuf {
        let path = temp_mrc_path("old_big_endian_mode0");
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[0..4].copy_from_slice(&2i32.to_be_bytes());
        bytes[4..8].copy_from_slice(&2i32.to_be_bytes());
        bytes[8..12].copy_from_slice(&1i32.to_be_bytes());
        bytes[12..16].copy_from_slice(&0i32.to_be_bytes());
        bytes[28..32].copy_from_slice(&2i32.to_be_bytes());
        bytes[32..36].copy_from_slice(&2i32.to_be_bytes());
        bytes[36..40].copy_from_slice(&1i32.to_be_bytes());
        bytes[40..44].copy_from_slice(&2.0f32.to_be_bytes());
        bytes[44..48].copy_from_slice(&2.0f32.to_be_bytes());
        bytes[48..52].copy_from_slice(&1.0f32.to_be_bytes());
        bytes[64..68].copy_from_slice(&1i32.to_be_bytes());
        bytes[68..72].copy_from_slice(&2i32.to_be_bytes());
        bytes[72..76].copy_from_slice(&3i32.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn write_old_little_endian_mode0_fixture_with_ambiguous_stamp() -> PathBuf {
        let path = write_mrc_fixture("old_little_endian_ambiguous_stamp", 1, 2, 3, 0, 0.0);
        let mut bytes = fs::read(&path).unwrap();
        bytes[208..212].copy_from_slice(b"MAP ");
        bytes[212] = 0x11;
        bytes[213] = 0;
        bytes[214] = 0;
        bytes[215] = 0;
        fs::write(&path, bytes).unwrap();
        path
    }

    fn read_fixture(path: &Path) -> (Vec<u8>, bool) {
        let mut reader = MrcReader::new();
        reader.set_id(path).unwrap();
        let flip_y = match reader.metadata().series_metadata.get("FlipY") {
            Some(MetadataValue::Bool(v)) => *v,
            other => panic!("unexpected FlipY metadata: {other:?}"),
        };
        let plane = reader.open_bytes(0).unwrap();
        (plane, flip_y)
    }

    #[test]
    fn mrc_reader_accepts_java_suffixes_by_name() {
        let reader = MrcReader::new();
        for ext in ["mrc", "st", "ali", "map", "rec", "mrcs"] {
            let path = PathBuf::from(format!("synthetic.{ext}"));
            assert!(reader.is_this_type_by_name(&path), "missing .{ext}");
        }

        // Java MRCReader registers MRC_SUFFIXES without "ccp4"; a CCP4 map can
        // still be claimed by byte probing when it carries a valid MRC header.
        assert!(!reader.is_this_type_by_name(Path::new("synthetic.ccp4")));
        assert!(!reader.is_this_type_by_name(Path::new("synthetic.tif")));
    }

    #[test]
    fn mrc_reader_keeps_legacy_lower_left_origin_flip() {
        let path = write_mrc_fixture("legacy_flip", 1, 2, 3, 0, 0.0);
        let (plane, flip_y) = read_fixture(&path);
        fs::remove_file(path).ok();

        assert!(flip_y);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }

    // MRCReader.java always reverses the rows regardless of axis permutation,
    // Y-origin, or Y-start: planes are always stored with a lower-left origin.
    #[test]
    fn mrc_reader_flips_even_when_row_axis_is_not_y() {
        let path = write_mrc_fixture("row_axis_not_y", 2, 1, 3, 0, 0.0);
        let (plane, flip_y) = read_fixture(&path);
        fs::remove_file(path).ok();

        assert!(flip_y);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }

    #[test]
    fn mrc_reader_flips_even_when_y_origin_is_top_edge() {
        let path = write_mrc_fixture("origin_top", 1, 2, 3, 0, 1.0);
        let (plane, flip_y) = read_fixture(&path);
        fs::remove_file(path).ok();

        assert!(flip_y);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }

    #[test]
    fn mrc_reader_flips_even_when_y_start_is_top_edge() {
        let path = write_mrc_fixture("start_top", 1, 2, 3, 1, 0.0);
        let (plane, flip_y) = read_fixture(&path);
        fs::remove_file(path).ok();

        assert!(flip_y);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }

    #[test]
    fn mrc_preserves_signed_minimum_and_spacing_units() {
        let path = write_mrc_fixture("spacing", 1, 2, 3, 0, 0.);
        let mut bytes = fs::read(&path).unwrap();
        bytes[12..16].copy_from_slice(&1i32.to_le_bytes());
        bytes[28..32].copy_from_slice(&10i32.to_le_bytes());
        bytes[40..44].copy_from_slice(&20f32.to_le_bytes());
        bytes[76..80].copy_from_slice(&(-32768f32).to_le_bytes());
        bytes[80..84].copy_from_slice(&1f32.to_le_bytes());
        bytes.extend_from_slice(&[0, 128, 1, 0]);
        for (ext, unit) in [(b"    ", "Å"), (b"AGAR", "µm")] {
            bytes[104..108].copy_from_slice(ext);
            fs::write(&path, &bytes).unwrap();
            let mut reader = MrcReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().pixel_type, PixelType::Int16);
            assert_eq!(
                reader.open_bytes_region(0, 0, 0, 1, 1).unwrap(),
                i16::MIN.to_le_bytes()
            );
            let ome = reader.ome_metadata().unwrap();
            let img = &ome.images[0];
            assert_eq!(img.physical_size_x, Some(2.0));
            assert_eq!(img.physical_size_y, Some(1.0));
            assert_eq!(img.physical_size_z, Some(1.0));
            let xml = ome.to_ome_xml(reader.metadata());
            for axis in ["X", "Y", "Z"] {
                assert!(xml.contains(&format!(r#"PhysicalSize{axis}Unit="{unit}""#)));
            }
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn mrc_reader_promotes_eman2_unsigned_int16() {
        // mode 1 → INT16, but stored DMAX exceeds the signed-16 range, so the
        // EMAN2 correction promotes the type to UINT16 (MRCReader.java).
        let path = temp_mrc_path("eman2_uint16");
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[0..4].copy_from_slice(&1i32.to_le_bytes()); // nx
        bytes[4..8].copy_from_slice(&1i32.to_le_bytes()); // ny
        bytes[8..12].copy_from_slice(&1i32.to_le_bytes()); // nz
        bytes[12..16].copy_from_slice(&1i32.to_le_bytes()); // mode 1 = INT16
        bytes[64..68].copy_from_slice(&1i32.to_le_bytes()); // mapc
        bytes[68..72].copy_from_slice(&2i32.to_le_bytes()); // mapr
        bytes[72..76].copy_from_slice(&3i32.to_le_bytes()); // maps
        bytes[76..80].copy_from_slice(&0.0f32.to_le_bytes()); // DMIN
        bytes[80..84].copy_from_slice(&60000.0f32.to_le_bytes()); // DMAX > 32767
        bytes[208..212].copy_from_slice(b"MAP ");
        bytes[212] = 0x44;
        bytes[213] = 0x44;
        bytes.extend_from_slice(&[0x00, 0x00]); // 1 sample
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let pt = reader.metadata().pixel_type;
        fs::remove_file(path).ok();
        assert_eq!(pt, PixelType::Uint16);
    }

    #[test]
    fn mrc_reader_uses_imod_signed_mode0_pixel_type() {
        let path = write_imod_signed_mode0_fixture();
        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        let plane = reader.open_bytes(0).unwrap();
        fs::remove_file(path).ok();

        assert_eq!(meta.pixel_type, PixelType::Int8);
        assert_eq!(meta.bits_per_pixel, 8);
        assert_eq!(plane, vec![0x00, 0x7f, 0x80, 0xff]);
    }

    #[test]
    fn mrc_reader_rejects_missing_plane_but_reads_complete_plane() {
        let path = write_mrc_fixture("short_declared_payload", 1, 2, 3, 0, 0.0);
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(HEADER_SIZE as usize);
        bytes[8..12].copy_from_slice(&2i32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        let first = reader.open_bytes(0).unwrap();
        let second = reader.open_bytes(1);
        fs::remove_file(path).ok();

        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_z, 2);
        assert_eq!(meta.image_count, 2);
        assert_eq!(first, vec![3, 4, 1, 2]);
        assert!(second.is_err());
    }

    #[test]
    fn mrc_reader_rejects_partially_available_plane() {
        let path = write_mrc_fixture("partial_plane_payload", 1, 2, 3, 0, 0.0);
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(HEADER_SIZE as usize);
        bytes.extend_from_slice(&[1, 2, 3]);
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.open_bytes(0).is_err());
        fs::remove_file(path).ok();
    }

    #[test]
    fn mrc_rgb_crop_flips_whole_rows_across_extended_header_and_planes() {
        let path = write_mrc_fixture("rgb_crop", 1, 2, 3, 0, 0.);
        let mut data = fs::read(&path).unwrap();
        data.truncate(1024);
        data[4..8].copy_from_slice(&3i32.to_le_bytes());
        data[8..12].copy_from_slice(&2i32.to_le_bytes());
        data[12..16].copy_from_slice(&16i32.to_le_bytes());
        data[92..96].copy_from_slice(&5i32.to_le_bytes());
        data.extend_from_slice(&[0; 5]);
        data.extend(0u8..36);
        fs::write(&path, data).unwrap();
        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 3).unwrap(),
            [33, 34, 35, 27, 28, 29, 21, 22, 23]
        );
        assert_eq!(
            reader.open_bytes_region(0, 0, 1, 2, 2).unwrap(),
            [6, 7, 8, 9, 10, 11, 0, 1, 2, 3, 4, 5]
        );
        assert!(reader.open_bytes_region(1, 1, 0, 2, 1).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn mrc_reader_reports_rgb_dimension_order_like_java() {
        let path = temp_mrc_path("rgb_mode16_dimension_order");
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[0..4].copy_from_slice(&2i32.to_le_bytes());
        bytes[4..8].copy_from_slice(&1i32.to_le_bytes());
        bytes[8..12].copy_from_slice(&1i32.to_le_bytes());
        bytes[12..16].copy_from_slice(&16i32.to_le_bytes());
        bytes[64..68].copy_from_slice(&1i32.to_le_bytes());
        bytes[68..72].copy_from_slice(&2i32.to_le_bytes());
        bytes[72..76].copy_from_slice(&3i32.to_le_bytes());
        bytes[208..212].copy_from_slice(b"MAP ");
        bytes[212] = 0x44;
        bytes[213] = 0x44;
        bytes.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        fs::remove_file(path).ok();

        assert!(meta.is_rgb);
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
    }

    #[test]
    fn mrc_rejects_unknown_mode() {
        let path = temp_mrc_path("unknown_mode_default_int8");
        let mut bytes = vec![0u8; HEADER_SIZE as usize];
        bytes[0..4].copy_from_slice(&2i32.to_le_bytes());
        bytes[4..8].copy_from_slice(&1i32.to_le_bytes());
        bytes[8..12].copy_from_slice(&1i32.to_le_bytes());
        bytes[12..16].copy_from_slice(&99i32.to_le_bytes());
        bytes[64..68].copy_from_slice(&1i32.to_le_bytes());
        bytes[68..72].copy_from_slice(&2i32.to_le_bytes());
        bytes[72..76].copy_from_slice(&3i32.to_le_bytes());
        bytes[208..212].copy_from_slice(b"MAP ");
        bytes[212] = 0x44;
        bytes[213] = 0x44;
        bytes.extend_from_slice(&[1, 2]);
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        assert!(reader.set_id(&path).is_err());
        fs::remove_file(path).ok();
    }

    #[test]
    fn mrc_signed_roundtrip_and_header() {
        use crate::FormatWriter;
        let path = temp_mrc_path("signed");
        let mut w = MrcWriter::new();
        let mut m = ImageMetadata {
            size_x: 1,
            size_y: 1,
            pixel_type: PixelType::Int8,
            ..Default::default()
        };
        w.set_metadata(&m).unwrap();
        w.set_id(&path).unwrap();
        w.save_bytes(0, &[255]).unwrap();
        w.close().unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[108..112], &20140i32.to_le_bytes());
        assert_eq!(&bytes[220..224], &[0; 4]);
        let mut r = MrcReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.metadata().pixel_type, PixelType::Int8);
        assert_eq!(r.open_bytes(0).unwrap(), [255]);
        for ty in [PixelType::Uint32, PixelType::Float64] {
            m.pixel_type = ty;
            assert!(w.set_metadata(&m).is_err());
        }
        fs::remove_file(path).ok();
    }

    #[test]
    fn mrc_complex_preserves_both_components() {
        for (mode, ty) in [(3i32, PixelType::Int16), (4, PixelType::Float32)] {
            let path = write_mrc_fixture("complex", 1, 2, 3, 0, 0.);
            let mut data = fs::read(&path).unwrap();
            data.truncate(1024);
            data[12..16].copy_from_slice(&mode.to_le_bytes());
            let n = 2 * ty.bytes_per_sample();
            data.extend(0..(4 * n) as u8);
            fs::write(&path, &data).unwrap();
            let mut r = MrcReader::new();
            r.set_id(&path).unwrap();
            assert_eq!(r.metadata().pixel_type, ty);
            assert_eq!(r.metadata().size_c, 2);
            assert!(r
                .metadata()
                .series_metadata
                .contains_key("ComplexComponents"));
            let ome = r.ome_metadata().unwrap();
            assert_eq!(ome.images[0].channels.len(), 1);
            assert_eq!(ome.images[0].channels[0].samples_per_pixel, 2);
            assert_eq!(
                r.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
                data[1024 + 3 * n..]
            );
            fs::remove_file(path).ok();
        }
    }

    #[test]
    fn mrc_reader_detects_legacy_big_endian_without_machine_stamp() {
        let path = write_old_big_endian_mode0_fixture();
        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        let plane = reader.open_bytes(0).unwrap();
        fs::remove_file(path).ok();

        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert!(!meta.is_little_endian);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }

    #[test]
    fn mrc_reader_captures_named_header_metadata() {
        // Mirrors the addGlobalMeta() keys recorded by MRCReader.initFile.
        let path = write_mrc_fixture("named_header_meta", 1, 2, 3, 0, 0.0);
        let mut bytes = fs::read(&path).unwrap();
        bytes[52..56].copy_from_slice(&90.0f32.to_le_bytes()); // alpha
        bytes[56..60].copy_from_slice(&90.0f32.to_le_bytes()); // beta
        bytes[60..64].copy_from_slice(&120.0f32.to_le_bytes()); // gamma
        bytes[76..80].copy_from_slice(&(-3.0f32).to_le_bytes()); // DMIN
        bytes[80..84].copy_from_slice(&7.0f32.to_le_bytes()); // DMAX
        bytes[84..88].copy_from_slice(&2.5f32.to_le_bytes()); // DMEAN
        bytes[88..92].copy_from_slice(&1i32.to_le_bytes()); // ISPG
        bytes[104..108].copy_from_slice(b"AGAR"); // extended header type
        fs::write(&path, &bytes).unwrap();

        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let sm = reader.metadata().series_metadata.clone();
        fs::remove_file(path).ok();

        let get_f = |k: &str| match sm.get(k) {
            Some(MetadataValue::Float(v)) => *v,
            other => panic!("expected float for {k}, got {other:?}"),
        };
        let get_i = |k: &str| match sm.get(k) {
            Some(MetadataValue::Int(v)) => *v,
            other => panic!("expected int for {k}, got {other:?}"),
        };
        let get_b = |k: &str| match sm.get(k) {
            Some(MetadataValue::Bool(v)) => *v,
            other => panic!("expected bool for {k}, got {other:?}"),
        };
        let get_s = |k: &str| match sm.get(k) {
            Some(MetadataValue::String(v)) => v.clone(),
            other => panic!("expected string for {k}, got {other:?}"),
        };

        assert_eq!(get_f("Gamma angle"), 120.0);
        assert_eq!(get_f("Alpha angle"), 90.0);
        assert_eq!(get_i("ISPG"), 1);
        assert!(get_b("Is data cube"));
        assert_eq!(get_f("Mean pixel value"), 2.5);
        assert_eq!(get_f("Minimum pixel value"), -3.0);
        assert_eq!(get_f("Maximum pixel value"), 7.0);
        assert_eq!(get_s("Extended header type"), "AGAR");
    }

    #[test]
    fn mrc_reader_prefers_plausible_little_endian_over_ambiguous_stamp() {
        let path = write_old_little_endian_mode0_fixture_with_ambiguous_stamp();
        let mut reader = MrcReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata().clone();
        let plane = reader.open_bytes(0).unwrap();
        fs::remove_file(path).ok();

        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert!(meta.is_little_endian);
        assert_eq!(plane, vec![3, 4, 1, 2]);
    }
}
