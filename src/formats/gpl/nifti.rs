//! NIfTI-1 and Analyze 7.5 format reader (neuroimaging).
//!
//! Supports:
//! - NIfTI-1 single file (.nii, .nii.gz, .nii.bz2)
//! - NIfTI-1 paired files (.hdr + .img)
//! - Analyze 7.5 paired files (.hdr + .img)

use crate::common::io::InputFile;
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

// ── NIfTI datatype codes ─────────────────────────────────────────────────────
//
// NIfTI RGB24 and RGBA32 store unsigned interleaved components.
// Java NiftiReader.populatePixelType falls through both switch cases.
fn nifti_pixel_type(datatype: i16) -> Result<(PixelType, Option<u32>)> {
    Ok(match datatype {
        1 | 2 => (PixelType::Uint8, None),
        4 => (PixelType::Int16, None),
        8 => (PixelType::Int32, None),
        16 => (PixelType::Float32, None),
        64 => (PixelType::Float64, None),
        128 => (PixelType::Uint8, Some(3)),
        2304 => (PixelType::Uint8, Some(4)),
        256 => (PixelType::Int8, None),
        512 => (PixelType::Uint16, None),
        768 => (PixelType::Uint32, None),
        other => {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "Unsupported NIfTI data type: {}",
                other
            )))
        }
    })
}

// ── Unit decoding ─────────────────────────────────────────────────────────────
//
// Mirrors NiftiReader.populateExtendedMetadata: the spatial unit defaults to
// MICROMETER and the time unit to SECOND; the xyzt_units byte overrides them.
//   spatialUnits = units & 7;   timeUnits = units & 0x38;
// Java only recognises METER/MILLIMETER for space and MILLISECOND/MICROSECOND
// for time (any other code leaves the default).

/// Spatial unit symbol selected by the low 3 bits of xyzt_units. Defaults to
/// "µm" (UNITS.MICROMETER) like the Java reader.
fn spatial_unit_symbol(xyzt_units: u8) -> &'static str {
    match xyzt_units & 7 {
        UNITS_METER => "m",
        UNITS_MM => "mm",
        _ => "µm",
    }
}

/// Time unit symbol selected by bits 3..5 of xyzt_units. Defaults to "s"
/// (UNITS.SECOND) like the Java reader.
fn time_unit_symbol(xyzt_units: u8) -> &'static str {
    match xyzt_units & 0x38 {
        UNITS_MSEC => "ms",
        UNITS_USEC => "µs",
        _ => "s",
    }
}

// ── Header parsing ────────────────────────────────────────────────────────────
//
// NIfTI-1 / Analyze 7.5 header is exactly 348 bytes.
//
// Key offsets (all same between Analyze and NIfTI-1):
//   0-3:   sizeof_hdr (int32, normally 348; Java NiftiReader does not validate it)
//  40-55:  dim[0..7]  (int16 × 8)
//  70-71:  datatype   (int16)
//  72-73:  bitpix     (int16)
//  76-107: pixdim[0..7] (float32 × 8)
// 108-111: vox_offset (float32) — only meaningful for NIfTI
//     123: xyzt_units (uint8) — packed spatial (bits 0..2) + time (bits 3..5) codes
// 148-227: descrip[80] (char)
// 344-347: magic[4]

const HDR_SIZE: usize = 348;

// ── xyzt_units codes ──────────────────────────────────────────────────────────
// Mirrors NiftiReader's UNITS_* constants used to decode the xyzt_units byte.
/// Spatial unit code: meters.
const UNITS_METER: u8 = 1;
/// Spatial unit code: millimeters.
const UNITS_MM: u8 = 2;
/// Time unit code: milliseconds.
const UNITS_MSEC: u8 = 16;
/// Time unit code: microseconds.
const UNITS_USEC: u8 = 24;

#[derive(Debug)]
struct NiftiHeader {
    /// Number of dimensions (dim[0])
    ndim: i16,
    /// dim[1..ndim]
    dim: [i16; 7],
    datatype: i16,
    bitpix: i16,
    /// pixdim[1..ndim] — voxel spacing
    pixdim: [f32; 7],
    /// Byte offset of data in the data file (for .nii single-file)
    vox_offset: f32,
    /// xyzt_units byte (offset 123): packed spatial + time unit codes.
    xyzt_units: u8,
    /// "n+1\0" = single .nii, "ni1\0" = paired, "\0\0\0\0" = Analyze
    magic: [u8; 4],
    little_endian: bool,
    descrip: String,
}

fn read_i16(buf: &[u8], off: usize, le: bool) -> i16 {
    let b = [buf[off], buf[off + 1]];
    if le {
        i16::from_le_bytes(b)
    } else {
        i16::from_be_bytes(b)
    }
}
fn read_f32(buf: &[u8], off: usize, le: bool) -> f32 {
    let b = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if le {
        f32::from_le_bytes(b)
    } else {
        f32::from_be_bytes(b)
    }
}

fn parse_header(buf: &[u8]) -> Result<NiftiHeader> {
    if buf.len() < HDR_SIZE {
        return Err(BioFormatsError::Format(
            "NIfTI/Analyze: header too short".into(),
        ));
    }

    // Java reads dim[0] as big-endian first. Values outside 1..=7 mean the
    // header is little-endian, so the value is byte-swapped and used.
    let check = i16::from_be_bytes([buf[40], buf[41]]);
    let le = !(1..=7).contains(&check);
    let ndim = if le { read_i16(buf, 40, true) } else { check };
    if !(1..=7).contains(&ndim) {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "NIfTI/Analyze invalid dimension count {ndim}"
        )));
    }
    let mut dim = [0i16; 7];
    for i in 0..7 {
        dim[i] = read_i16(buf, 42 + i * 2, le);
    }

    let datatype = read_i16(buf, 70, le);
    let bitpix = read_i16(buf, 72, le);

    let mut pixdim = [0f32; 7];
    for i in 0..7 {
        pixdim[i] = read_f32(buf, 80 + i * 4, le);
    }

    let vox_offset = read_f32(buf, 108, le);

    // xyzt_units packs the spatial unit in bits 0..2 and the time unit in
    // bits 3..5 (NiftiReader: units & 7 / units & 0x38). Byte at offset 123.
    let xyzt_units = buf[123];

    let magic: [u8; 4] = [buf[344], buf[345], buf[346], buf[347]];

    let descrip = crate::common::io::read_cstring(&buf[148..228]);

    Ok(NiftiHeader {
        ndim,
        dim,
        datatype,
        bitpix,
        pixdim,
        vox_offset,
        xyzt_units,
        magic,
        little_endian: le,
        descrip,
    })
}

fn is_nifti_magic(magic: &[u8; 4]) -> bool {
    magic.starts_with(b"n+1") || magic.starts_with(b"ni1")
}

fn voxel_offset(vox_offset: f32, paired: bool) -> Result<u64> {
    if !vox_offset.is_finite() || vox_offset < 0.0 || vox_offset >= u64::MAX as f32 {
        return Err(BioFormatsError::Format(
            "NIfTI/Analyze: invalid pixel offset".into(),
        ));
    }
    // NIfTI-1 reserves the 348-byte header and four extension bytes in .nii.
    Ok((vox_offset as u64).max(if paired { 0 } else { 352 }))
}

fn build_metadata(hdr: &NiftiHeader) -> Result<ImageMetadata> {
    // Java reads sizeX=dim[1], sizeY=dim[2], sizeZ=dim[3], sizeT=dim[4] and
    // then multiplies sizeC by the extra dims dim[5..] when nDimensions > 4.
    // In this struct hdr.dim[0..6] correspond to NIfTI dim[1..7].
    let size_x = positive_dim(hdr.dim[0], "SizeX")?;
    let size_y = if hdr.ndim >= 2 {
        positive_dim(hdr.dim[1], "SizeY")?
    } else {
        1
    };
    let size_z = if hdr.ndim >= 3 {
        optional_dim(hdr.dim[2], "SizeZ")?
    } else {
        1
    };
    let size_t = if hdr.ndim >= 4 {
        optional_dim(hdr.dim[3], "SizeT")?
    } else {
        1
    };

    // extraDims = dim[5], dim[6], dim[7] → hdr.dim[4], hdr.dim[5], hdr.dim[6].
    let extra_dims = [hdr.dim[4], hdr.dim[5], hdr.dim[6]];
    let mut size_c = 1u32;
    if hdr.ndim > 4 {
        for d in extra_dims.iter().take(hdr.ndim as usize - 4) {
            size_c = size_c
                .checked_mul(positive_dim(*d, "extra dimension")?)
                .ok_or_else(|| {
                    BioFormatsError::Format("NIfTI/Analyze channel count overflows".into())
                })?;
        }
    }

    // Dimensions above T index whole planes even for packed color data.
    let channel_planes = size_c;
    let image_count = size_z
        .checked_mul(size_t)
        .and_then(|n| n.checked_mul(size_c))
        .ok_or_else(|| BioFormatsError::Format("NIfTI/Analyze image count overflows".into()))?;

    let (pixel_type, color_size_c) = nifti_pixel_type(hdr.datatype)?;
    let is_rgb = color_size_c.is_some();
    size_c = size_c
        .checked_mul(color_size_c.unwrap_or(1))
        .ok_or_else(|| BioFormatsError::Format("NIfTI/Analyze sample count overflows".into()))?;
    if hdr.datatype == 1 && hdr.bitpix == 1 {
        return Err(BioFormatsError::UnsupportedFormat(
            "Packed binary NIfTI samples".into(),
        ));
    }

    let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
    if !hdr.descrip.is_empty() {
        meta_map.insert(
            "description".into(),
            MetadataValue::String(hdr.descrip.clone()),
        );
    }
    meta_map.insert("datatype".into(), MetadataValue::Int(hdr.datatype as i64));
    let format_name = if is_nifti_magic(&hdr.magic) {
        "NIfTI-1"
    } else {
        "Analyze7.5"
    };
    meta_map.insert("format".into(), MetadataValue::String(format_name.into()));
    // Voxel spacings — NIfTI typically stores in mm; expose for OmeMetadata.
    if hdr.pixdim[0] > 0.0 {
        meta_map.insert(
            "voxel_size_x_mm".into(),
            MetadataValue::Float(hdr.pixdim[0] as f64),
        );
    }
    if hdr.pixdim[1] > 0.0 {
        meta_map.insert(
            "voxel_size_y_mm".into(),
            MetadataValue::Float(hdr.pixdim[1] as f64),
        );
    }
    if hdr.pixdim[2] > 0.0 {
        meta_map.insert(
            "voxel_size_z_mm".into(),
            MetadataValue::Float(hdr.pixdim[2] as f64),
        );
    }

    // Java NiftiReader stores voxelWidth/voxelHeight/sliceThickness/deltaT as
    // pixdim[1..4]. In this struct hdr.pixdim[0..3] are NIfTI pixdim[1..4], so
    // deltaT == hdr.pixdim[3]. addGlobalMeta("Time increment", deltaT) and
    // store.setPixelsTimeIncrement(new Time(deltaT, timeUnit)).
    let delta_t = hdr.pixdim[3] as f64;
    meta_map.insert("time_increment".into(), MetadataValue::Float(delta_t));

    // Spatial/time units from the xyzt_units byte (addGlobalMeta "XYZT units"
    // etc.). The voxel sizes above are expressed in this spatial unit; the
    // time increment in this time unit.
    meta_map.insert(
        "xyzt_units".into(),
        MetadataValue::Int(hdr.xyzt_units as i64),
    );
    meta_map.insert(
        "spatial_unit".into(),
        MetadataValue::String(spatial_unit_symbol(hdr.xyzt_units).into()),
    );
    meta_map.insert(
        "time_unit".into(),
        MetadataValue::String(time_unit_symbol(hdr.xyzt_units).into()),
    );

    // addGlobalMeta("Number of dimensions", nDimensions).
    meta_map.insert("nDimensions".into(), MetadataValue::Int(hdr.ndim as i64));

    Ok(ImageMetadata {
        size_x,
        size_y,
        size_z,
        size_c,
        size_t,
        pixel_type,
        bits_per_pixel: (pixel_type.bytes_per_sample() * 8) as u16,
        image_count,
        // NIfTI stores Z fastest, followed by time, then extra dimensions.
        dimension_order: if channel_planes > 1 {
            DimensionOrder::XYZTC
        } else {
            DimensionOrder::XYCZT
        },
        is_rgb,
        is_interleaved: is_rgb,
        is_indexed: false,
        is_little_endian: hdr.little_endian,
        resolution_count: 1,
        thumbnail: false,
        false_color: true,
        series_metadata: meta_map,
        lookup_table: None,
        modulo_z: None,
        modulo_c: None,
        modulo_t: None,
    })
}

fn positive_dim(value: i16, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "NIfTI/Analyze header has non-positive {label}"
        )));
    }
    Ok(value as u32)
}

fn optional_dim(value: i16, label: &str) -> Result<u32> {
    if value < 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "NIfTI/Analyze header has negative {label}"
        )));
    }
    Ok(value.max(1) as u32)
}

// ── Reader ────────────────────────────────────────────────────────────────────

// Prefer the same wrapper as the file the caller selected, then a
// plain sibling, then the other supported wrappers. Keep the original
// stem (including non-UTF-8 names) and the caller's extension case.
fn paired_path(path: &Path, logical: &Path, extension: &str) -> PathBuf {
    crate::common::io::find_companion(path, logical, extension)
        .unwrap_or_else(|| logical.with_extension(extension))
}

// The .img side contains raw pixels and may resemble another format.
// AnalyzeReader checks sizeof_hdr in either byte order and requires a pair.
// Keep this separate from NIfTI's signature-only byte probe.
pub(crate) fn has_paired_header(path: &Path, logical: &Path) -> bool {
    let Some(ext) = logical.extension() else {
        return false;
    };
    let header = if ext.eq_ignore_ascii_case("img") {
        paired_path(path, logical, "hdr")
    } else if ext.eq_ignore_ascii_case("hdr") && paired_path(path, logical, "img").is_file() {
        path.to_owned()
    } else {
        return false;
    };
    crate::common::io::peek_header(&header, HDR_SIZE).is_ok_and(|bytes| {
        bytes.len() == HDR_SIZE
            && (NiftiReader::new().is_this_type_by_bytes(&bytes)
                || bytes.starts_with(&(HDR_SIZE as u32).to_le_bytes())
                || bytes.starts_with(&(HDR_SIZE as u32).to_be_bytes()))
    })
}

pub struct NiftiReader {
    axes: [Option<crate::common::orientation::Orientation>; 5],
    hdr_path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    data_path: Option<PathBuf>,
    data_offset: u64,
    stream: Option<BufReader<InputFile>>,
}

impl NiftiReader {
    pub fn new() -> Self {
        NiftiReader {
            axes: [None; 5],
            hdr_path: None,
            meta: None,
            data_path: None,
            data_offset: 0,
            stream: None,
        }
    }

    fn load_region(&mut self, plane: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane));
        }
        validate_region("NIfTI", meta.size_x, meta.size_y, x, y, w, h)?;
        let samples = if meta.is_rgb {
            meta.size_c / (meta.image_count / meta.size_z / meta.size_t)
        } else {
            1
        };
        let pixel = u64::from(samples) * meta.pixel_type.bytes_per_sample() as u64;
        let stride = u64::from(meta.size_x) * pixel;
        let row = u64::from(w) * pixel;
        let overflow = || BioFormatsError::Format("NIfTI pixel range overflows".into());
        let start = (u64::from(plane) * u64::from(meta.size_y) + u64::from(y))
            .checked_mul(stride)
            .and_then(|v| v.checked_add(u64::from(x) * pixel))
            .and_then(|v| v.checked_add(self.data_offset))
            .ok_or_else(overflow)?;
        start
            .checked_add(u64::from(h - 1) * stride + row)
            .ok_or_else(overflow)?;
        let path = self
            .data_path
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        // Return a decoder to the cache only after a successful read.
        let mut stream = match self.stream.take() {
            Some(stream) => stream,
            None => BufReader::new(InputFile::open(path)?),
        };
        let mut out = Vec::new();
        let (rows, count) = if row == stride {
            (1, row * u64::from(h))
        } else {
            (u64::from(h), row)
        };
        // An absolute seek discards BufReader's read-ahead. For a compressed
        // stream that can force a decoder restart even on forward reads.
        let current = stream.stream_position()?;
        if let Ok(delta) = i64::try_from(i128::from(start) - i128::from(current)) {
            stream.seek_relative(delta)?;
        } else {
            stream.seek(SeekFrom::Start(start))?;
        }
        for dy in 0..rows {
            if dy != 0 {
                stream.seek_relative((stride - row) as i64)?;
            }
            // Grow with actual input so a truncated file cannot force
            // allocation of a large declared plane.
            if stream.by_ref().take(count).read_to_end(&mut out)? as u64 != count {
                return Err(BioFormatsError::InvalidData("Truncated NIfTI plane".into()));
            }
        }
        self.stream = Some(stream);
        Ok(out)
    }
}

impl Default for NiftiReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for NiftiReader {
    fn axis_orientations(&self) -> [Option<crate::common::orientation::Orientation>; 5] {
        self.axes
    }

    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let name = path.to_string_lossy().to_ascii_lowercase();
        // Java NiftiReader.isThisType(String, open) accepts ".nii" by suffix
        // alone; ".nii.gz" follows FormatHandler.checkSuffix's compressed
        // suffix handling. Paired ".hdr"/".img" files require opening/probing
        // the header, so name-only detection must not claim them.
        name.ends_with(".nii") || name.ends_with(".nii.gz") || name.ends_with(".nii.bz2")
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // Java NiftiReader.isThisType seeks to byte 344 and reads only the
        // first three magic bytes. It does not validate sizeof_hdr here.
        header.len() >= HDR_SIZE && (&header[344..347] == b"n+1" || &header[344..347] == b"ni1")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let logical = crate::common::io::logical_path(path)?;
        let path_str = logical.to_string_lossy().to_ascii_lowercase();

        // The paired dataset has two files; we want the one ending in '.hdr'.
        // Java NiftiReader.initFile redirects a '.img' argument to its sibling
        // '.hdr' and re-inits (erroring if the header is missing).
        if path_str.ends_with(".img") {
            let header = paired_path(path, &logical, "hdr");
            if header.exists() {
                // An explicit .img entry point must still exist on reopen.
                // Keep the handle so a sibling with another wrapper cannot
                // silently replace the file the caller selected.
                let pixels = InputFile::open(path)?;
                self.set_id(&header)?;
                self.data_path = Some(path.to_owned());
                self.stream = Some(BufReader::new(pixels));
                return Ok(());
            }
            return Err(BioFormatsError::Format(
                "NIfTI/Analyze: header (.hdr) file not found for .img".into(),
            ));
        }

        let mut hdr_bytes = vec![0u8; HDR_SIZE];
        InputFile::open(path)?.read_exact(&mut hdr_bytes)?;

        let mut hdr = parse_header(&hdr_bytes)?;
        let analyze = path_str.ends_with(".hdr") && !is_nifti_magic(&hdr.magic);
        if analyze {
            // In Analyze, byte 123 is part of funused3 and the final four
            // bytes are smin. Neither field describes units or orientation.
            hdr.xyzt_units = UNITS_MM | UNITS_MSEC;
        }
        let mut meta = build_metadata(&hdr)?;
        if analyze {
            if !meta.is_rgb {
                meta.dimension_order = DimensionOrder::XYZTC;
            }
            // AnalyzeReader.initFile uses the 18-byte db_name as the OME
            // image name. Keep the filename fallback for empty fields.
            let name = crate::common::io::read_cstring(&hdr_bytes[14..32]);
            if !name.trim().is_empty() {
                meta.series_metadata.insert(
                    "Database name".into(),
                    MetadataValue::String(name.trim_end().to_owned()),
                );
            }
        }
        use crate::common::orientation::{AnatomicalOrientation::*, Orientation, OrientationType};
        let terms = if analyze {
            let (description, terms) = match hdr_bytes[252] {
                0 => (
                    "transverse unflipped",
                    [RightToLeft, PosteriorToAnterior, InferiorToSuperior],
                ),
                1 => (
                    "coronal unflipped",
                    [RightToLeft, InferiorToSuperior, PosteriorToAnterior],
                ),
                2 => (
                    "sagittal unflipped",
                    [PosteriorToAnterior, InferiorToSuperior, RightToLeft],
                ),
                3 => (
                    "transverse flipped",
                    [RightToLeft, AnteriorToPosterior, InferiorToSuperior],
                ),
                4 => (
                    "coronal flipped",
                    [RightToLeft, SuperiorToInferior, PosteriorToAnterior],
                ),
                5 => (
                    "sagittal flipped",
                    [PosteriorToAnterior, SuperiorToInferior, RightToLeft],
                ),
                value => {
                    meta.series_metadata.insert(
                        "Orientation".into(),
                        MetadataValue::String(value.to_string()),
                    );
                    ("", [RightToLeft, PosteriorToAnterior, InferiorToSuperior])
                }
            };
            if !description.is_empty() {
                meta.series_metadata.insert(
                    "Orientation".into(),
                    MetadataValue::String(description.into()),
                );
            }
            (!description.is_empty()).then_some(terms)
        } else {
            Some([LeftToRight, PosteriorToAnterior, InferiorToSuperior])
        };
        let mut axes = [None; 5];
        if let Some(terms) = terms {
            let z_axis = if meta.dimension_order == DimensionOrder::XYZTC {
                2
            } else {
                3
            };
            for (i, position) in [0, 1, z_axis].into_iter().enumerate() {
                let mut axis = Orientation::new(OrientationType::Anatomical, terms[i]);
                if !analyze && read_f32(&hdr_bytes, 280 + i * 20, hdr.little_endian) < 0.0 {
                    axis = axis.flip();
                }
                axes[position] = Some(axis);
            }
        }

        // Determine data file and offset
        let is_hdr = path_str.ends_with(".hdr");
        let data_offset = voxel_offset(hdr.vox_offset, is_hdr)?;
        let data_path = if is_hdr {
            // Java routes any '.hdr' input to a similarly named '.img' file and
            // still applies the header's vox_offset when reading planes.
            paired_path(path, &logical, "img")
        } else if path_str.ends_with(".nii") {
            // Java uses the input file for '.nii' and '.nii.gz' regardless of
            // the NIfTI magic string.
            path.to_path_buf()
        } else {
            return Err(BioFormatsError::Format(
                "File does not have one of the required NIfTI extensions (.img, .hdr, .nii, .nii.gz, .nii.bz2)"
                    .into(),
            ));
        };

        self.axes = axes;
        self.meta = Some(meta);
        self.hdr_path = Some(path.to_path_buf());
        self.data_path = Some(data_path);
        self.data_offset = data_offset;
        self.stream = None;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.axes = [None; 5];
        self.hdr_path = None;
        self.meta = None;
        self.data_path = None;
        self.data_offset = 0;
        self.stream = None;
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

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        self.load_region(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.load_region(plane_index, x, y, w, h)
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
        // Java stores pixdim directly as an OME Length in the file's spatial unit
        // (FormatTools.getPhysicalSizeX(value, spatialUnit)); the OME value keeps
        // the raw pixdim number, so we must NOT rescale it.
        img.physical_size_x = get_f("voxel_size_x_mm");
        img.physical_size_y = get_f("voxel_size_y_mm");
        img.physical_size_z = get_f("voxel_size_z_mm");
        if let Some(MetadataValue::String(unit)) = meta.series_metadata.get("spatial_unit") {
            img.physical_size_x_unit = img.physical_size_x.map(|_| unit.clone());
            img.physical_size_y_unit = img.physical_size_y.map(|_| unit.clone());
            img.physical_size_z_unit = img.physical_size_z.map(|_| unit.clone());
        }
        // OmeImage represents intervals in seconds. Spectral axes do not
        // represent intervals of time (NIfTI codes Hz, ppm and radians/s).
        let units = match meta.series_metadata.get("xyzt_units") {
            Some(MetadataValue::Int(code)) => *code as u8 & 0x38,
            _ => 0,
        };
        img.time_increment = get_f("time_increment").and_then(|dt| match units {
            UNITS_MSEC => Some(dt / 1_000.0),
            UNITS_USEC => Some(dt / 1_000_000.0),
            0 | 8 => Some(dt),
            _ => None,
        });
        if let Some(MetadataValue::String(d)) = meta.series_metadata.get("description") {
            img.description = Some(d.clone());
        }
        if let Some(MetadataValue::String(name)) = meta.series_metadata.get("Database name") {
            img.name = Some(name.clone());
        } else if let Some(p) = self.hdr_path.as_ref() {
            img.name = p
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
        }
        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::metadata::MetadataValue;

    /// Build a minimal valid 348-byte little-endian NIfTI-1 header with the
    /// data fields populated at their spec offsets.
    fn synthetic_header(xyzt_units: u8) -> Vec<u8> {
        let mut buf = vec![0u8; HDR_SIZE];
        // sizeof_hdr = 348 at offset 0
        buf[0..4].copy_from_slice(&348i32.to_le_bytes());
        // dim[0] = nDimensions = 4 at offset 40
        buf[40..42].copy_from_slice(&4i16.to_le_bytes());
        // dim[1..4] = X,Y,Z,T at offsets 42,44,46,48
        buf[42..44].copy_from_slice(&8i16.to_le_bytes());
        buf[44..46].copy_from_slice(&6i16.to_le_bytes());
        buf[46..48].copy_from_slice(&4i16.to_le_bytes());
        buf[48..50].copy_from_slice(&2i16.to_le_bytes());
        // datatype = 2 (UINT8) at offset 70, bitpix = 8 at offset 72
        buf[70..72].copy_from_slice(&2i16.to_le_bytes());
        buf[72..74].copy_from_slice(&8i16.to_le_bytes());
        // pixdim[1..4] = voxelWidth, voxelHeight, sliceThickness, deltaT
        // pixdim array starts at offset 76; pixdim[1] = offset 80.
        buf[80..84].copy_from_slice(&1.5f32.to_le_bytes()); // voxelWidth
        buf[84..88].copy_from_slice(&2.5f32.to_le_bytes()); // voxelHeight
        buf[88..92].copy_from_slice(&3.5f32.to_le_bytes()); // sliceThickness
        buf[92..96].copy_from_slice(&4.5f32.to_le_bytes()); // deltaT
                                                            // xyzt_units byte at offset 123
        buf[123] = xyzt_units;
        // descrip at offset 148
        let desc = b"a synthetic nifti";
        buf[148..148 + desc.len()].copy_from_slice(desc);
        // magic "n+1\0" at offset 344
        buf[344..348].copy_from_slice(b"n+1\0");
        buf
    }

    #[test]
    fn captures_delta_t_units_and_ndimensions() {
        // spatialUnits = MM (2), timeUnits = MSEC (16) → byte = 2 | 16 = 18.
        let buf = synthetic_header(UNITS_MM | UNITS_MSEC);
        let hdr = parse_header(&buf).unwrap();
        assert_eq!(hdr.ndim, 4);
        assert_eq!(hdr.xyzt_units, 18);

        let meta = build_metadata(&hdr).unwrap();
        let m = &meta.series_metadata;

        let float_of = |k: &str| match m.get(k) {
            Some(MetadataValue::Float(v)) => *v,
            other => panic!("expected Float for {k}, got {other:?}"),
        };
        let int_of = |k: &str| match m.get(k) {
            Some(MetadataValue::Int(v)) => *v,
            other => panic!("expected Int for {k}, got {other:?}"),
        };
        let str_of = |k: &str| match m.get(k) {
            Some(MetadataValue::String(v)) => v.clone(),
            other => panic!("expected String for {k}, got {other:?}"),
        };

        // deltaT == pixdim[4] surfaced as time_increment
        assert_eq!(float_of("time_increment"), 4.5);
        // nDimensions
        assert_eq!(int_of("nDimensions"), 4);
        // spatial + time unit symbols decoded from xyzt_units
        assert_eq!(str_of("spatial_unit"), "mm");
        assert_eq!(str_of("time_unit"), "ms");
        assert_eq!(int_of("xyzt_units"), 18);
        // voxel sizes (pixdim[1..3]) still captured
        assert_eq!(float_of("voxel_size_x_mm"), 1.5);
        assert_eq!(float_of("voxel_size_y_mm"), 2.5);
        assert_eq!(float_of("voxel_size_z_mm"), 3.5);
    }

    #[test]
    fn unit_defaults_micrometer_and_second() {
        // xyzt_units = 0 → defaults like the Java reader.
        assert_eq!(spatial_unit_symbol(0), "µm");
        assert_eq!(time_unit_symbol(0), "s");
        // microsecond time code (24)
        assert_eq!(time_unit_symbol(UNITS_USEC), "µs");
        assert_eq!(spatial_unit_symbol(UNITS_METER), "m");
    }

    #[test]
    fn rgb24_samples_are_unsigned() {
        let mut buf = synthetic_header(0);
        // datatype = 128 (RGB24), bitpix = 24.
        buf[70..72].copy_from_slice(&128i16.to_le_bytes());
        buf[72..74].copy_from_slice(&24i16.to_le_bytes());

        let hdr = parse_header(&buf).unwrap();
        let meta = build_metadata(&hdr).unwrap();

        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(meta.bits_per_pixel, 8);
        assert_eq!(meta.size_c, 3);
        assert!(meta.is_rgb);
        assert!(meta.is_interleaved);
    }

    #[test]
    fn rgba32_has_four_unsigned_samples() {
        let mut buf = synthetic_header(0);
        buf[70..72].copy_from_slice(&2304i16.to_le_bytes());
        buf[72..74].copy_from_slice(&32i16.to_le_bytes());
        let meta = build_metadata(&parse_header(&buf).unwrap()).unwrap();
        assert_eq!(
            (meta.pixel_type, meta.size_c, meta.bits_per_pixel),
            (PixelType::Uint8, 4, 8)
        );
    }

    fn tmp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bioformats_nifti_{}_{}", std::process::id(), name))
    }

    #[test]
    fn nifti_orientation_uses_transform_signs_and_clears_on_close() {
        use crate::common::orientation::AnatomicalOrientation::*;
        let path = tmp_path("orientation.nii");
        let mut bytes = synthetic_header(0);
        for (offset, value) in [(280, -1.0f32), (300, 1.0), (320, -2.0)] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let mut reader = NiftiReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.axis_orientations().map(|o| o.map(|v| v.term)),
            [
                Some(RightToLeft),
                Some(PosteriorToAnterior),
                None,
                Some(SuperiorToInferior),
                None
            ]
        );
        reader.close().unwrap();
        assert_eq!(reader.axis_orientations(), [None; 5]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn nifti_reopen_of_missing_pixel_entry_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let header = dir.path().join("pair.hdr");
        let pixels = dir.path().join("pair.img");
        let mut bytes = synthetic_header(0);
        bytes[344..348].copy_from_slice(b"ni1\0");
        std::fs::write(&header, bytes).unwrap();
        std::fs::write(&pixels, [17; 48]).unwrap();
        let mut reader = crate::ImageReader::open(&pixels).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [17; 48]);
        reader.close_file().unwrap();
        std::fs::remove_file(&pixels).unwrap();
        assert!(reader.reopen_file().is_err());
        assert_eq!(reader.metadata().size_x, 8);
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::NotInitialized)
        ));
        std::fs::write(&pixels, [42; 48]).unwrap();
        reader.reopen_file().unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [42; 48]);
    }

    #[test]
    fn nifti_failed_pair_reopen_drops_previous_pixels_and_axes() {
        let dir = tempfile::tempdir().unwrap();
        let header = dir.path().join("pair.hdr");
        let pixels = dir.path().join("pair.img");
        let mut bytes = synthetic_header(0);
        bytes[344..348].fill(0);
        std::fs::write(&header, &bytes).unwrap();
        std::fs::write(&pixels, [17; 48]).unwrap();
        let mut reader = NiftiReader::new();
        reader.set_id(&pixels).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [17; 48]);
        bytes[252] = 4;
        bytes[108..112].copy_from_slice(&f32::NAN.to_le_bytes());
        std::fs::write(&header, bytes).unwrap();
        assert!(reader.set_id(&pixels).is_err());
        assert_eq!(reader.series_count(), 0);
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::NotInitialized)
        ));
        assert_eq!(reader.axis_orientations(), [None; 5]);
        assert!(reader.ome_metadata().is_none());
    }

    #[test]
    fn analyze_orientation_uses_header_code() {
        use crate::common::orientation::AnatomicalOrientation::*;
        let path = tmp_path("analyze_orientation.hdr");
        let mut bytes = synthetic_header(0);
        bytes[344..348].fill(0);
        bytes[252] = 5;
        std::fs::write(&path, bytes).unwrap();
        let mut reader = NiftiReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.axis_orientations().map(|o| o.map(|v| v.term)),
            [
                Some(PosteriorToAnterior),
                Some(SuperiorToInferior),
                Some(RightToLeft),
                None,
                None
            ]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn analyze_wrapped_pair_uses_size_signature_and_analyze_units() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let hdr = dir.path().join("scan.Hdr.Gz");
        let img = dir.path().join("scan.Img.Bz2");
        let mut header = synthetic_header(0);
        header[344..348].copy_from_slice(&(-7i32).to_le_bytes());
        header[252] = 1;
        header[14..23].copy_from_slice(b"Test scan");
        header[148..154].copy_from_slice(b"brain\0");
        header[154] = 0xff; // padding after the terminator
        header[108..112].copy_from_slice(&0f32.to_le_bytes());
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&header).unwrap();
        std::fs::write(&hdr, enc.finish().unwrap()).unwrap();
        let pixels = b"II*\0".repeat(96);
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(&pixels).unwrap();
        std::fs::write(&img, enc.finish().unwrap()).unwrap();
        for path in [&hdr, &img] {
            let mut reader = crate::registry::open_reader(path).unwrap();
            assert_eq!(reader.open_bytes(7).unwrap(), pixels[336..]);
            assert_eq!(reader.metadata().dimension_order, DimensionOrder::XYZTC);
            assert!(
                matches!(reader.metadata().series_metadata.get("Orientation"),Some(MetadataValue::String(v)) if v=="coronal unflipped")
            );
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].name.as_deref(), Some("Test scan"));
            assert_eq!(ome.images[0].description.as_deref(), Some("brain"));
            assert_eq!(ome.images[0].physical_size_x_unit.as_deref(), Some("mm"));
            assert_eq!(ome.images[0].time_increment, Some(0.0045));
            let mut cached = crate::registry::detect_reader_without_set_id(path).unwrap();
            cached.set_id(path).unwrap();
            assert_eq!(cached.open_bytes(0).unwrap(), pixels[..48]);
        }
    }

    #[test]
    fn byte_detection_matches_java_magic_probe() {
        let reader = NiftiReader::new();
        let mut header = vec![0u8; HDR_SIZE];

        header[344..347].copy_from_slice(b"n+1");
        assert!(reader.is_this_type_by_bytes(&header));

        header[344..347].copy_from_slice(b"ni1");
        assert!(reader.is_this_type_by_bytes(&header));

        header[344..347].copy_from_slice(b"\0\0\0");
        assert!(!reader.is_this_type_by_bytes(&header));

        assert!(!reader.is_this_type_by_bytes(&header[..HDR_SIZE - 1]));
    }

    #[test]
    fn name_detection_matches_java_nii_suffix_only() {
        let reader = NiftiReader::new();

        assert!(reader.is_this_type_by_name(Path::new("scan.nii")));
        assert!(reader.is_this_type_by_name(Path::new("scan.nii.gz")));
        assert!(!reader.is_this_type_by_name(Path::new("scan.hdr")));
        assert!(!reader.is_this_type_by_name(Path::new("scan.img")));
    }

    #[test]
    fn parse_header_uses_dimension_field_for_endianness_like_java() {
        let mut buf = synthetic_header(0);
        buf[0..4].copy_from_slice(&0i32.to_le_bytes());

        let hdr = parse_header(&buf).unwrap();

        assert!(hdr.little_endian);
        assert_eq!(hdr.ndim, 4);
    }

    #[test]
    fn paired_hdr_uses_img_file_and_header_vox_offset() {
        let hdr_path = tmp_path("offset_pair.hdr");
        let img_path = tmp_path("offset_pair.img");
        let mut header = synthetic_header(0);
        header[40..42].copy_from_slice(&2i16.to_le_bytes());
        header[42..44].copy_from_slice(&2i16.to_le_bytes());
        header[44..46].copy_from_slice(&1i16.to_le_bytes());
        header[46..50].fill(0);
        header[108..112].copy_from_slice(&4f32.to_le_bytes());
        header[344..348].copy_from_slice(b"ni1\0");
        std::fs::write(&hdr_path, header).unwrap();
        std::fs::write(&img_path, [0, 0, 0, 0, 9, 8]).unwrap();

        let mut reader = NiftiReader::new();
        reader.set_id(&hdr_path).unwrap();

        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 8]);

        let _ = std::fs::remove_file(hdr_path);
        let _ = std::fs::remove_file(img_path);
    }

    #[test]
    fn compressed_pair_resolves_both_entry_points_and_preserves_read_ahead() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut header = synthetic_header(0);
        for (i, d) in [3i16, 8, 64, 2, 1, 1].into_iter().enumerate() {
            header[40 + 2 * i..42 + 2 * i].copy_from_slice(&d.to_le_bytes());
        }
        header[108..112].copy_from_slice(&4f32.to_le_bytes());
        header[344..348].copy_from_slice(b"ni1\0");
        let pixels: Vec<u8> = (0..1028).map(|i| i as u8).collect();
        let hdr = dir.path().join("series.1.HDR.gz");
        let img = dir.path().join("series.1.IMG.bz2");
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&header).unwrap();
        std::fs::write(&hdr, enc.finish().unwrap()).unwrap();
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(&pixels).unwrap();
        std::fs::write(&img, enc.finish().unwrap()).unwrap();
        for entry in [&hdr, &img] {
            let mut r = crate::ImageReader::open(entry).unwrap();
            assert_eq!(r.open_bytes(1).unwrap(), pixels[516..]);
            assert_eq!(
                r.open_bytes_region(0, 3, 0, 1, 64).unwrap(),
                (0..64).map(|i| pixels[7 + i * 8]).collect::<Vec<_>>()
            );
        }
        let mut r = NiftiReader::new();
        r.set_id(&img).unwrap();
        r.open_bytes_region(0, 3, 0, 1, 64).unwrap();
        let stream = r.stream.as_mut().unwrap();
        assert_eq!(stream.stream_position().unwrap(), 512);
        assert_eq!(stream.buffer().len(), 516);
    }

    #[test]
    fn single_nii_never_reads_pixels_from_header() {
        let path = tmp_path("zero_offset.nii");
        let mut bytes = synthetic_header(0);
        bytes[40..42].copy_from_slice(&2i16.to_le_bytes());
        bytes[42..44].copy_from_slice(&2i16.to_le_bytes());
        bytes[44..46].copy_from_slice(&1i16.to_le_bytes());
        bytes[46..50].fill(0);
        bytes[108..112].copy_from_slice(&0f32.to_le_bytes());
        bytes.resize(352, 0);
        bytes.extend_from_slice(&[9, 8]);
        std::fs::write(&path, bytes).unwrap();

        let mut reader = NiftiReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.open_bytes(0).unwrap(), vec![9, 8]);

        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn nifti_color_stacks_stream_forward_and_restart_for_earlier_crops() {
        use std::io::Write;
        for gz in [false, true] {
            let path = tmp_path(if gz { "stack.nii.gz" } else { "stack.nii" });
            let mut data = synthetic_header(UNITS_MM | UNITS_MSEC);
            for (i, d) in [5i16, 3, 2, 2, 2, 2].into_iter().enumerate() {
                data[40 + i * 2..42 + i * 2].copy_from_slice(&d.to_le_bytes());
            }
            data[70..72].copy_from_slice(&128i16.to_le_bytes());
            data[72..74].copy_from_slice(&24i16.to_le_bytes());
            data.resize(352, 0);
            data.extend(0u8..144);
            if gz {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                enc.write_all(&data).unwrap();
                data = enc.finish().unwrap();
            }
            std::fs::write(&path, data).unwrap();
            let mut r = NiftiReader::new();
            r.set_id(&path).unwrap();
            let meta = r.metadata();
            assert_eq!(
                (meta.image_count, meta.size_c, meta.dimension_order),
                (8, 6, DimensionOrder::XYZTC)
            );
            let ome = r.ome_metadata().unwrap();
            let image = &ome.images[0];
            assert_eq!(image.physical_size_x_unit.as_deref(), Some("mm"));
            assert_eq!(image.time_increment, Some(0.0045));
            assert_eq!(image.channels.len(), 2);
            assert_eq!(image.channels[1].samples_per_pixel, 3);
            assert_eq!(
                r.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
                [21, 22, 23, 30, 31, 32]
            );
            assert_eq!(r.stream.as_mut().unwrap().stream_position().unwrap(), 385);
            assert_eq!(r.open_bytes(7).unwrap(), (126u8..144).collect::<Vec<_>>());
            assert_eq!(r.open_bytes_region(0, 0, 1, 1, 1).unwrap(), [9, 10, 11]);
            assert!(r.open_bytes_region(0, 3, 0, 1, 1).is_err());
            r.close().unwrap();
            assert!(r.stream.is_none());
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn nifti_region_does_not_require_unrequested_rows() {
        let path = tmp_path("short.nii");
        let mut bytes = synthetic_header(UNITS_METER | UNITS_USEC);
        bytes.resize(352, 0);
        bytes.extend([0, 1, 2, 3]);
        std::fs::write(&path, bytes).unwrap();
        let mut r = NiftiReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.open_bytes_region(0, 1, 0, 3, 1).unwrap(), [1, 2, 3]);
        assert!(r.open_bytes(0).is_err());
        assert_eq!(
            r.ome_metadata().unwrap().images[0].time_increment,
            Some(0.0000045)
        );
        assert_eq!(r.open_bytes_region(0, 0, 0, 1, 1).unwrap(), [0]);
        std::fs::remove_file(path).unwrap();
    }
}
