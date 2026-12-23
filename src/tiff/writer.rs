use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::writer::{expected_plane_len, FormatWriter};

/// Compression scheme for the TIFF writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteCompression {
    /// No compression (fastest).
    #[default]
    None,
    /// Deflate/Zlib (good ratio, moderate speed).
    Deflate,
    /// LZW (classic TIFF compression).
    Lzw,
}

// A caller can select a different codec for the next plane. Keep each
// directory's compression tag with the strips it actually describes.
struct PlaneStrips {
    compression: WriteCompression,
    strips: Vec<(u64, u64)>,
}

/// TIFF writer — supports 8/16/32-bit integer and 32/64-bit float images,
/// single-plane and multi-plane (Z/C/T stacks), grayscale and RGB.
pub struct TiffWriter {
    compression: WriteCompression,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    file: Option<BufWriter<File>>,
    /// (strip_offset, strip_byte_count) recorded per strip as planes are written.
    plane_strips: Vec<PlaneStrips>,
    planes_written: u32,
    has_compressed_planes: bool,
    imagej_strip_order: bool,
    resolution_um: [Option<f64>; 2],
    /// Optional OME-XML to embed in the first IFD's ImageDescription.
    ome_xml: Option<String>,
    generated_xml: bool,
    auto_ome_xml: bool,
}

impl TiffWriter {
    pub fn new() -> Self {
        TiffWriter {
            compression: WriteCompression::default(),
            path: None,
            meta: None,
            file: None,
            plane_strips: Vec::new(),
            planes_written: 0,
            has_compressed_planes: false,
            imagej_strip_order: false,
            resolution_um: [None; 2],
            ome_xml: None,
            generated_xml: false,
            auto_ome_xml: false,
        }
    }

    pub fn with_compression(mut self, c: WriteCompression) -> Self {
        self.compression = c;
        self
    }

    /// Set OME-XML to embed in the TIFF ImageDescription tag, producing an OME-TIFF.
    pub fn with_ome_xml(mut self, xml: String) -> Self {
        if let Some(meta) = &self.meta {
            self.resolution_um = metadata_calibration(meta);
        }
        self.ome_xml = Some(xml);
        self.generated_xml = false;
        self
    }

    /// Generate minimal OME-XML from `ImageMetadata` during `set_metadata`.
    pub fn with_auto_ome_xml(mut self) -> Self {
        self.auto_ome_xml = true;
        self
    }

    /// Convenience: set OME metadata from an `OmeMetadata` struct.
    /// Must be called after `set_metadata` so the pixel metadata is available.
    pub fn set_ome_metadata(
        &mut self,
        ome: &crate::common::ome_metadata::OmeMetadata,
    ) -> Result<()> {
        if let Some(meta) = &self.meta {
            let mut ome = ome.clone();
            // A caller can supply richer Modulo labels than the core layout.
            // Use the core values only for axes the caller left unspecified.
            let image = ome.populate_pixel_layout(meta, 0);
            if image.modulo_z.is_none() {
                image.modulo_z = meta.modulo_z.clone();
            }
            if image.modulo_c.is_none() {
                image.modulo_c = meta.modulo_c.clone();
            }
            if image.modulo_t.is_none() {
                image.modulo_t = meta.modulo_t.clone();
            }
            ome.verify_minimum_populated(meta, 0)?;
            self.generated_xml = true;
            let (xml, resolution_um) = generated_ome_xml(ome, meta);
            self.ome_xml = Some(xml);
            self.resolution_um = resolution_um;
        }
        Ok(())
    }
}

impl Default for TiffWriter {
    fn default() -> Self {
        Self::new()
    }
}

// ---- helpers ----------------------------------------------------------------

fn write_le_u16(w: &mut impl Write, v: u16) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn write_le_u32(w: &mut impl Write, v: u32) -> std::io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

/// Returns (TIFF type code, bytes per element)
fn short_type() -> (u16, u32) {
    (3, 2)
}
fn long_type() -> (u16, u32) {
    (4, 4)
}
fn rational_type() -> (u16, u32) {
    (5, 8)
}

/// One IFD entry — tag, type, count, value_or_offset.
#[derive(Clone, Copy)]
struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    /// Either the value inline (≤ 4 bytes) as a u32, or an offset into the file.
    value_or_offset: u32,
}

fn long_array_entry(tag: u16, values: &[u64], extra: &mut Vec<u8>) -> Result<Entry> {
    if values.len() == 1 {
        return Ok(long_entry(
            tag,
            classic_tiff_u32(values[0], "TIFF LONG entry")?,
        ));
    }
    let offset = extra.len() as u32;
    for &value in values {
        extra.extend_from_slice(&classic_tiff_u32(value, "TIFF LONG array value")?.to_le_bytes());
    }
    Ok(Entry {
        tag,
        typ: long_type().0,
        count: values.len() as u32,
        value_or_offset: offset,
    })
}

fn patch_extra_offset(
    ifd_bytes: &mut [u8],
    entry_offset: usize,
    extra_file_off: u64,
) -> Result<()> {
    let rel = u32::from_le_bytes([
        ifd_bytes[entry_offset + 8],
        ifd_bytes[entry_offset + 9],
        ifd_bytes[entry_offset + 10],
        ifd_bytes[entry_offset + 11],
    ]);
    let abs = classic_tiff_u32(extra_file_off + rel as u64, "IFD extra data offset")?;
    ifd_bytes[entry_offset + 8..entry_offset + 12].copy_from_slice(&abs.to_le_bytes());
    Ok(())
}

/// Write a SHORT entry with a single value stored inline.
fn short_entry(tag: u16, value: u16) -> Entry {
    Entry {
        tag,
        typ: short_type().0,
        count: 1,
        value_or_offset: value as u32,
    }
}

// One or two SHORTs fit directly in the classic TIFF value field.
// Larger arrays store a relative offset, patched once the IFD position is known.
fn repeated_short_entry(tag: u16, count: u16, value: u16, extra: &mut Vec<u8>) -> Entry {
    let value_or_offset = match count {
        1 => u32::from(value),
        2 => u32::from(value) * 0x10001,
        _ => {
            let offset = extra.len() as u32;
            for _ in 0..count {
                extra.extend_from_slice(&value.to_le_bytes());
            }
            offset
        }
    };
    Entry {
        tag,
        typ: short_type().0,
        count: count.into(),
        value_or_offset,
    }
}

// A series has one lookup table. Store it once and let every main
// directory and reduced image refer to the same aligned ColorMap.
fn write_color_map(w: &mut BufWriter<File>, meta: &ImageMetadata) -> Result<Option<Entry>> {
    let Some(lut) = meta.lookup_table.as_ref().filter(|_| meta.is_indexed) else {
        return Ok(None);
    };
    let entries = 1usize << bits_per_sample_value(meta.pixel_type);
    let channels = [&lut.red, &lut.green, &lut.blue];
    // BMP, PCX and PSD supply 8-bit components. TIFF readers already
    // return 16-bit components, even when the indices occupy one byte.
    let expand =
        meta.pixel_type == PixelType::Uint8 && channels.iter().all(|c| c.iter().all(|&v| v <= 255));
    let offset = classic_tiff_u32(w.stream_position()?, "ColorMap offset")?;
    let mut bytes = vec![0; entries * 2];
    for channel in channels {
        for (pair, &value) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(channel) {
            let component = if expand { value << 8 } else { value };
            pair.copy_from_slice(&component.to_le_bytes());
        }
        w.write_all(&bytes)?;
    }
    Ok(Some(Entry {
        tag: 320,
        typ: short_type().0,
        count: (entries * 3) as u32,
        value_or_offset: offset,
    }))
}

fn add_sample_tags(entries: &mut Vec<Entry>, extra: &mut Vec<u8>, spp: u16, sf: u16) {
    if spp == 2 {
        entries.push(short_entry(338, 2)); // unassociated alpha after gray
    } else if spp > 3 {
        // Java TiffSaver uses unspecified data (0) for the fourth sample.
        entries.push(repeated_short_entry(338, spp - 3, 0, extra));
    }
    if sf != 1 {
        entries.push(repeated_short_entry(339, spp, sf, extra));
    }
}

fn patch_short_array(bytes: &mut [u8], off: usize, extra_file_off: u64) -> Result<()> {
    let count = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
    if count > 2 {
        patch_extra_offset(bytes, off, extra_file_off)?;
    }
    Ok(())
}

/// Write a LONG entry with a single value stored inline.
fn long_entry(tag: u16, value: u32) -> Entry {
    Entry {
        tag,
        typ: long_type().0,
        count: 1,
        value_or_offset: value,
    }
}

fn classic_tiff_u32(value: u64, field: &str) -> Result<u32> {
    u32::try_from(value).map_err(|_| {
        BioFormatsError::Format(format!(
            "classic TIFF {field} {value} exceeds 32-bit offset/count limit"
        ))
    })
}

fn sample_format(pt: PixelType) -> u16 {
    match pt {
        PixelType::Int8 | PixelType::Int16 | PixelType::Int32 => 2,
        PixelType::Float32 | PixelType::Float64 => 3,
        _ => 1, // unsigned integer (default)
    }
}

fn bits_per_sample_value(pt: PixelType) -> u16 {
    match pt {
        PixelType::Bit => 1,
        PixelType::Int8 | PixelType::Uint8 => 8,
        PixelType::Int16 | PixelType::Uint16 => 16,
        PixelType::Int32 | PixelType::Uint32 | PixelType::Float32 => 32,
        PixelType::Float64 => 64,
    }
}

// TIFF counts the terminating NUL. Short ASCII values fit directly
// in the IFD, while longer descriptions use a relative extra-data offset.
fn description_entry(text: &str, extra: &mut Vec<u8>) -> Result<Entry> {
    let count = classic_tiff_u32(text.len() as u64 + 1, "ImageDescription length")?;
    let value_or_offset = if count <= 4 {
        let mut inline = [0; 4];
        inline[..text.len()].copy_from_slice(text.as_bytes());
        u32::from_le_bytes(inline)
    } else {
        let offset = classic_tiff_u32(extra.len() as u64, "ImageDescription offset")?;
        extra.extend_from_slice(text.as_bytes());
        extra.push(0);
        if !extra.len().is_multiple_of(2) {
            extra.push(0);
        }
        offset
    };
    Ok(Entry {
        tag: 270,
        typ: 2,
        count,
        value_or_offset,
    })
}

fn imagej_description(meta: &ImageMetadata) -> String {
    // ImageJ counts logical planes. RGB samples share one directory.
    let channels = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
    format!(
        "ImageJ=\nhyperstack=true\nimages={}\nchannels={}\nslices={}\nframes={}",
        channels * meta.size_z.max(1) * meta.size_t.max(1),
        channels,
        meta.size_z.max(1),
        meta.size_t.max(1)
    )
}

// ImageJ consumes directories in C, Z, T order. Redirect the strip
// references to preserve logical coordinates without buffering pixel data.
fn imagej_input_plane(meta: &ImageMetadata, plane: usize) -> Result<usize> {
    let channels = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
    let slices = meta.size_z.max(1);
    let plane = plane as u32;
    super::reader::ome_plane_index(
        (plane / channels) % slices,
        plane % channels,
        plane / channels / slices,
        slices,
        channels,
        meta.size_t.max(1),
        meta.dimension_order,
    )
    .ok_or(BioFormatsError::PlaneOutOfRange(plane))
}

// A TIFF resolution is measured in pixels/cm. The OME model permits
// non-spatial units such as "pixel" which have no TIFF equivalent.
fn length_um(size: Option<f64>, unit: Option<&str>) -> Option<f64> {
    let factor = match unit.map(str::trim) {
        None | Some("" | "um" | "μm") => 1.,
        Some(unit) => crate::common::ome_metadata::microns_per_unit(unit)?,
    };
    let value = size? * factor;
    (value.is_finite() && value > 0.).then_some(value)
}

fn metadata_axis(meta: &ImageMetadata, axis: char) -> Option<(f64, Option<&str>)> {
    let keys = match axis {
        'X' => [
            ("PhysicalSizeX", "PhysicalSizeXUnit"),
            ("physicalSizeX", "physicalSizeXUnit"),
            ("physical_size_x", "physical_size_x_unit"),
            ("PixelsPhysicalSizeX", "PixelsPhysicalSizeXUnit"),
        ],
        'Y' => [
            ("PhysicalSizeY", "PhysicalSizeYUnit"),
            ("physicalSizeY", "physicalSizeYUnit"),
            ("physical_size_y", "physical_size_y_unit"),
            ("PixelsPhysicalSizeY", "PixelsPhysicalSizeYUnit"),
        ],
        'Z' => [
            ("PhysicalSizeZ", "PhysicalSizeZUnit"),
            ("physicalSizeZ", "physicalSizeZUnit"),
            ("physical_size_z", "physical_size_z_unit"),
            ("PixelsPhysicalSizeZ", "PixelsPhysicalSizeZUnit"),
        ],
        _ => return None,
    };
    let (size, unit_key) = keys.iter().find_map(|&(key, unit_key)| {
        let v = match meta.series_metadata.get(key)? {
            MetadataValue::Float(v) => *v,
            MetadataValue::Int(v) => *v as f64,
            MetadataValue::String(v) => v.trim().parse().ok()?,
            _ => return None,
        };
        (v.is_finite() && v > 0.).then_some((v, unit_key))
    })?;
    let unit_for = |key: &str| match meta.series_metadata.get(key)? {
        MetadataValue::String(value) => Some(value.trim()),
        _ => None,
    };
    let unit = unit_for(unit_key).or_else(|| keys.iter().find_map(|&(_, key)| unit_for(key)));
    Some((size, unit))
}

fn metadata_calibration(meta: &ImageMetadata) -> [Option<f64>; 2] {
    ['X', 'Y'].map(|axis| {
        let (size, unit) = metadata_axis(meta, axis)?;
        length_um(Some(size), unit)
    })
}

pub(crate) fn populate_axis(
    meta: &ImageMetadata,
    axis: char,
    size: &mut Option<f64>,
    unit: &mut Option<String>,
) -> Option<f64> {
    if size.is_some() {
        return length_um(*size, unit.as_deref());
    }
    let (value, units) = metadata_axis(meta, axis)?;
    if let Some(non_length @ ("pixel" | "reference frame")) = units {
        *size = Some(value);
        *unit = Some(non_length.to_owned());
        return None;
    }
    *size = length_um(Some(value), units);
    *unit = None;
    *size
}

fn tiff_resolution_rational(
    size: Option<f64>,
    full_pixels: u32,
    pixels: u32,
) -> Result<(u32, u32)> {
    let size =
        crate::common::metadata::scaled_physical_size_by_pixel_count(size, full_pixels, pixels);
    let resolution = size.map_or(0., |um_per_pixel| 10000. / um_per_pixel);
    // Java's usual denominator of 1000 overflows the unsigned numerator
    // for nanometre sampling. Reduce it to retain a valid pixels/cm ratio.
    let denominator = (f64::from(u32::MAX) / resolution).clamp(1., 1000.) as u32;
    let numerator = (resolution * f64::from(denominator)) as u64;
    Ok((
        classic_tiff_u32(numerator, "TIFF resolution numerator")?,
        denominator,
    ))
}

// The TIFF header and all IFDs are little endian. Swap whole samples
// before compression, using bounded scratch space even for a full plane.
fn emit_samples(
    meta: &ImageMetadata,
    data: &[u8],
    mut emit: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let width = meta.pixel_type.bytes_per_sample();
    if meta.is_little_endian || width == 1 {
        return emit(data);
    }
    let mut scratch = vec![0; data.len().min(64 * 1024)];
    for chunk in data.chunks(64 * 1024) {
        let block = &mut scratch[..chunk.len()];
        block.copy_from_slice(chunk);
        for sample in block.chunks_exact_mut(width) {
            sample.reverse();
        }
        emit(block)?;
    }
    Ok(())
}

fn write_strip(
    w: &mut BufWriter<File>,
    meta: &ImageMetadata,
    data: &[u8],
    scheme: WriteCompression,
) -> Result<(u64, u64)> {
    let offset = w.stream_position()?;
    match scheme {
        WriteCompression::None => emit_samples(meta, data, |part| w.write_all(part))?,
        WriteCompression::Deflate => {
            use flate2::write::ZlibEncoder;
            let mut enc = ZlibEncoder::new(&mut *w, flate2::Compression::default());
            emit_samples(meta, data, |part| enc.write_all(part))?;
            enc.finish()?;
        }
        WriteCompression::Lzw => {
            use weezl::{encode::Encoder, BitOrder};
            let mut enc = Encoder::with_tiff_size_switch(BitOrder::Msb, 8);
            let mut stream = enc.into_stream(&mut *w);
            emit_samples(meta, data, |part| stream.encode(part).status)?;
            stream.encode_all(&[][..]).status?;
        }
    }
    Ok((offset, w.stream_position()? - offset))
}

fn generated_ome_xml(
    mut ome: crate::common::ome_metadata::OmeMetadata,
    meta: &ImageMetadata,
) -> (String, [Option<f64>; 2]) {
    let mut resolution = [None; 2];
    if let Some(image) = ome.images.first_mut() {
        if let Some(pixels) = image.pixels.as_mut() {
            pixels.is_little_endian = true;
        }
        // Keep non-spatial units in OME even though TIFF pixels/cm
        // cannot represent them. Explicit OME calibration takes priority.
        resolution[0] = populate_axis(
            meta,
            'X',
            &mut image.physical_size_x,
            &mut image.physical_size_x_unit,
        );
        resolution[1] = populate_axis(
            meta,
            'Y',
            &mut image.physical_size_y,
            &mut image.physical_size_y_unit,
        );
        let _ = populate_axis(
            meta,
            'Z',
            &mut image.physical_size_z,
            &mut image.physical_size_z_unit,
        );
    }
    let xml = ome
        .to_ome_xml(meta)
        .replacen("<MetadataOnly/>", "<TiffData/>", 1);
    (xml, resolution)
}

fn compression_tag(scheme: WriteCompression) -> u16 {
    match scheme {
        WriteCompression::None => 1,
        WriteCompression::Lzw => 5,
        WriteCompression::Deflate => 8,
    }
}

fn expected_plane_count(meta: &ImageMetadata) -> Result<u32> {
    let effective_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
    let dimension_planes = meta
        .size_z
        .max(1)
        .checked_mul(effective_c)
        .and_then(|v| v.checked_mul(meta.size_t.max(1)))
        .ok_or_else(|| BioFormatsError::Format("TIFF writer: plane count overflows u32".into()))?;
    let image_count = meta.image_count.max(1);
    if image_count > dimension_planes {
        return Err(BioFormatsError::Format(format!(
            "TIFF writer: metadata image_count {image_count} exceeds dimensional plane count {dimension_planes}"
        )));
    }
    Ok(dimension_planes)
}

fn validate_tiff_writer_metadata(meta: &ImageMetadata, allow_planar_rgb: bool) -> Result<()> {
    expected_plane_len(meta)?;
    expected_plane_count(meta)?;
    if meta.is_rgb && meta.size_c > u16::MAX as u32 {
        return Err(BioFormatsError::Format(
            "TIFF SamplesPerPixel exceeds SHORT range".into(),
        ));
    }
    if let Some(lut) = meta.lookup_table.as_ref().filter(|_| meta.is_indexed) {
        if !matches!(meta.pixel_type, PixelType::Uint8 | PixelType::Uint16)
            || (meta.is_rgb && meta.size_c > 2)
            || lut.red.is_empty()
            || lut.red.len() != lut.green.len()
            || lut.red.len() != lut.blue.len()
            || lut.red.len() > (1usize << bits_per_sample_value(meta.pixel_type))
        {
            return Err(BioFormatsError::Format(
                "TIFF writer: invalid indexed color layout or lookup table".into(),
            ));
        }
    }
    // TIFF emits SizeC samples in each RGB plane. A grouped RGB stack
    // would need a separate IFD for each logical channel at every Z/T.
    if meta.is_rgb && crate::common::ome_metadata::rgb_channel_count(meta) != meta.size_c {
        return Err(BioFormatsError::Format(
            "TIFF writer requires one RGB sample group per Z/T plane".into(),
        ));
    }
    if meta.pixel_type == PixelType::Bit {
        return Err(BioFormatsError::Format(
            "TIFF writer does not support PixelType::Bit until 1-bit output is packed".into(),
        ));
    }
    if !allow_planar_rgb && meta.is_rgb && meta.size_c > 1 && !meta.is_interleaved {
        return Err(BioFormatsError::Format(
            "TIFF writer writes chunky RGB and does not support planar RGB metadata".into(),
        ));
    }
    Ok(())
}

fn expected_plane_len_for_dims(meta: &ImageMetadata, width: u32, height: u32) -> Result<usize> {
    expected_plane_len(&ImageMetadata {
        size_x: width,
        size_y: height,
        size_c: meta.size_c,
        is_rgb: meta.is_rgb,
        pixel_type: meta.pixel_type,
        ..Default::default()
    })
}

fn has_tiff_suffix(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        name.as_str(),
        n if n.ends_with(".tif")
            || n.ends_with(".tiff")
            || n.ends_with(".tf2")
            || n.ends_with(".tf8")
            || n.ends_with(".btf")
    )
}

fn has_ome_tiff_suffix(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        name.as_str(),
        n if n.ends_with(".ome.tif")
            || n.ends_with(".ome.tiff")
            || n.ends_with(".ome.tf2")
            || n.ends_with(".ome.tf8")
            || n.ends_with(".ome.btf")
    )
}

fn write_plane_strips(
    w: &mut BufWriter<File>,
    meta: &ImageMetadata,
    width: u32,
    height: u32,
    data: &[u8],
    compression: WriteCompression,
) -> Result<Vec<(u64, u64)>> {
    let spp = if meta.is_rgb { meta.size_c.max(1) } else { 1 } as usize;
    if meta.is_rgb && !meta.is_interleaved && spp > 1 {
        let channel_len = expected_plane_len_for_dims(meta, width, height)? / spp;
        let mut strips = Vec::with_capacity(spp);
        for channel in 0..spp {
            let start = channel * channel_len;
            let end = start + channel_len;
            strips.push(write_strip(w, meta, &data[start..end], compression)?);
        }
        Ok(strips)
    } else {
        Ok(vec![write_strip(w, meta, data, compression)?])
    }
}

fn pyramid_level_dimensions(meta: &ImageMetadata, level_idx: usize) -> Result<(u32, u32)> {
    let scale = 1u32.checked_shl(level_idx as u32).ok_or_else(|| {
        BioFormatsError::Format(format!(
            "Pyramid TIFF writer: resolution level {level_idx} scale overflows"
        ))
    })?;
    Ok((
        meta.size_x.div_ceil(scale).max(1),
        meta.size_y.div_ceil(scale).max(1),
    ))
}

fn validate_pyramid_levels(meta: &ImageMetadata, levels: &[Vec<Vec<u8>>]) -> Result<()> {
    let expected_planes = expected_plane_count(meta)? as usize;
    for (level_idx, level) in levels.iter().enumerate() {
        if level.len() != expected_planes {
            return Err(BioFormatsError::Format(format!(
                "Pyramid TIFF writer: resolution level {level_idx} has {} planes, expected {expected_planes}",
                level.len()
            )));
        }

        let (width, height) = pyramid_level_dimensions(meta, level_idx)?;
        let expected_len = expected_plane_len_for_dims(meta, width, height)?;
        for (plane_idx, plane) in level.iter().enumerate() {
            if plane.len() != expected_len {
                return Err(BioFormatsError::Format(format!(
                    "Pyramid TIFF writer: resolution level {level_idx} plane {plane_idx} has {} bytes, expected {expected_len} for {width}x{height}",
                    plane.len()
                )));
            }
        }
    }
    Ok(())
}

// ---- FormatWriter impl -------------------------------------------------------

/// Pyramid OME-TIFF writer — writes a main image plus sub-resolution levels
/// linked via SubIFD tags (tag 330), with OME-XML in ImageDescription.
pub struct PyramidOmeTiffWriter {
    compression: WriteCompression,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    ome_xml: Option<String>,
    generated_xml: bool,
    /// Pixel data per resolution level. Level 0 = full res.
    levels: Vec<Vec<Vec<u8>>>, // levels[resolution][plane] = bytes
}

impl PyramidOmeTiffWriter {
    pub fn new() -> Self {
        PyramidOmeTiffWriter {
            compression: WriteCompression::default(),
            path: None,
            meta: None,
            ome_xml: None,
            generated_xml: false,
            levels: Vec::new(),
        }
    }

    pub fn with_compression(mut self, c: WriteCompression) -> Self {
        self.compression = c;
        self
    }

    pub fn with_ome_xml(mut self, xml: String) -> Self {
        self.ome_xml = Some(xml);
        self.generated_xml = false;
        self
    }

    /// Add a resolution level. Level 0 (full res) should be added first via `save_bytes`;
    /// call this method for each subsequent lower resolution level.
    /// `planes` is a Vec of raw pixel data, one entry per plane.
    pub fn add_resolution_level(&mut self, planes: Vec<Vec<u8>>) {
        self.levels.push(planes);
    }

    /// Write the pyramid OME-TIFF file. The main image planes must have been
    /// supplied through `save_bytes` (stored as level 0), and additional
    /// resolution levels via `add_resolution_level`.
    pub fn write_pyramid(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        if self.levels.is_empty() {
            return Err(BioFormatsError::Format(
                "No resolution levels provided".into(),
            ));
        }
        validate_pyramid_levels(meta, &self.levels)?;

        let f = File::create(path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        // Write TIFF header
        w.write_all(b"II").map_err(BioFormatsError::Io)?;
        write_le_u16(&mut w, 42).map_err(BioFormatsError::Io)?;
        write_le_u32(&mut w, 0).map_err(BioFormatsError::Io)?; // placeholder for IFD offset

        let resolution_um = metadata_calibration(meta);
        let comp_tag = compression_tag(self.compression);
        let spp = if meta.is_rgb { meta.size_c } else { 1 } as u16;
        let bps = bits_per_sample_value(meta.pixel_type);
        let sf = sample_format(meta.pixel_type);

        // Write all strip data first, recording offsets
        // strip_info[level][plane] = (offset, byte_count)
        let mut strip_info: Vec<Vec<(u64, u64)>> = Vec::new();
        for level in &self.levels {
            let mut level_strips = Vec::new();
            for plane_data in level {
                level_strips.push(write_strip(&mut w, meta, plane_data, self.compression)?);
            }
            strip_info.push(level_strips);
        }

        if !w.stream_position()?.is_multiple_of(2) {
            w.write_all(&[0])?;
        }
        let color_map = write_color_map(&mut w, meta)?;
        let photometric = if color_map.is_some() {
            3
        } else if spp >= 3 {
            2
        } else {
            1
        };
        // Now write IFDs. Strategy: write level-0 IFD(s) as main IFDs,
        // then write sub-resolution IFDs and link them via SubIFD tag in level-0 IFD.
        // For simplicity, we write one main IFD per level-0 plane, and for each
        // main IFD, if there are sub-levels, we reference the corresponding plane's
        // sub-IFDs via tag 330.

        let num_sub_levels = self.levels.len() - 1;
        let level0_planes = strip_info[0].len();

        // First, write the sub-IFDs so we know their offsets
        // Validation guarantees one sub-IFD per plane per level. Store
        // offsets directly in the order needed by the main directories.
        let mut sub_ifd_offsets = vec![0u64; level0_planes * num_sub_levels];
        for level_idx in 1..self.levels.len() {
            let level_planes = strip_info[level_idx].len();
            // Estimate sub-image dimensions (halved per level)
            let (sub_width, sub_height) = pyramid_level_dimensions(meta, level_idx)?;

            let (xres_num, xres_den) =
                tiff_resolution_rational(resolution_um[0], meta.size_x, sub_width)?;
            let (yres_num, yres_den) =
                tiff_resolution_rational(resolution_um[1], meta.size_y, sub_height)?;
            for plane_idx in 0..level_planes {
                let (strip_offset, strip_byte_count) = strip_info[level_idx][plane_idx];
                let ifd_offset = w.stream_position().map_err(BioFormatsError::Io)?;
                sub_ifd_offsets[plane_idx * num_sub_levels + level_idx - 1] = ifd_offset;

                // Build out-of-line (extra) data for this sub-IFD.
                let mut extra = Vec::new();
                let bps_entry = repeated_short_entry(258, spp, bps, &mut extra);
                let xres_extra_offset = extra.len() as u32;
                extra.extend_from_slice(&xres_num.to_le_bytes());
                extra.extend_from_slice(&xres_den.to_le_bytes());
                let yres_extra_offset = extra.len() as u32;
                extra.extend_from_slice(&yres_num.to_le_bytes());
                extra.extend_from_slice(&yres_den.to_le_bytes());

                // Write a minimal IFD for this sub-resolution plane
                let mut entries: Vec<Entry> = vec![
                    long_entry(256, sub_width),
                    long_entry(257, sub_height),
                    bps_entry,
                    short_entry(259, comp_tag),
                    short_entry(262, photometric),
                    Entry {
                        tag: 273,
                        typ: long_type().0,
                        count: 1,
                        value_or_offset: classic_tiff_u32(strip_offset, "strip offset")?,
                    },
                    short_entry(277, spp),
                    long_entry(278, sub_height),
                    Entry {
                        tag: 279,
                        typ: long_type().0,
                        count: 1,
                        value_or_offset: classic_tiff_u32(strip_byte_count, "strip byte count")?,
                    },
                    Entry {
                        tag: 282,
                        typ: rational_type().0,
                        count: 1,
                        value_or_offset: 0,
                    },
                    Entry {
                        tag: 283,
                        typ: rational_type().0,
                        count: 1,
                        value_or_offset: 0,
                    },
                    short_entry(284, 1),
                    short_entry(296, 3),
                ];
                // NewSubfileType = 1 (reduced resolution)
                entries.push(long_entry(254, 1));
                add_sample_tags(&mut entries, &mut extra, spp, sf);
                entries.extend(color_map);
                entries.sort_by_key(|e| e.tag);

                let entry_count = entries.len() as u16;
                let ifd_data_len = 2 + entries.len() * 12 + 4; // count + entries + next-IFD

                // Serialize the IFD into a buffer so out-of-line offsets can be patched.
                let mut ifd_bytes: Vec<u8> = Vec::new();
                ifd_bytes.extend_from_slice(&entry_count.to_le_bytes());
                for e in &entries {
                    ifd_bytes.extend_from_slice(&e.tag.to_le_bytes());
                    ifd_bytes.extend_from_slice(&e.typ.to_le_bytes());
                    ifd_bytes.extend_from_slice(&e.count.to_le_bytes());
                    ifd_bytes.extend_from_slice(&e.value_or_offset.to_le_bytes());
                }
                // Next IFD = 0 (sub-IFDs are not chained)
                ifd_bytes.extend_from_slice(&0u32.to_le_bytes());

                // Extra (out-of-line) data is written immediately after the IFD.
                let extra_file_off = ifd_offset + ifd_data_len as u64;

                // Patch out-of-line sample arrays and resolution tags.
                let ec = u16::from_le_bytes([ifd_bytes[0], ifd_bytes[1]]) as usize;
                for i in 0..ec {
                    let off = 2 + i * 12;
                    let tag = u16::from_le_bytes([ifd_bytes[off], ifd_bytes[off + 1]]);
                    if matches!(tag, 258 | 338 | 339) {
                        patch_short_array(&mut ifd_bytes, off, extra_file_off)?;
                    } else if tag == 282 {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + xres_extra_offset as u64,
                            "sub-IFD XResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    } else if tag == 283 {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + yres_extra_offset as u64,
                            "sub-IFD YResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    }
                }

                w.write_all(&ifd_bytes).map_err(BioFormatsError::Io)?;
                w.write_all(&extra).map_err(BioFormatsError::Io)?;
            }
        }

        // Now write the main (level 0) IFDs
        let first_ifd_offset = w.stream_position().map_err(BioFormatsError::Io)?;

        let (xres_num, xres_den) =
            tiff_resolution_rational(resolution_um[0], meta.size_x, meta.size_x)?;
        let (yres_num, yres_den) =
            tiff_resolution_rational(resolution_um[1], meta.size_y, meta.size_y)?;
        for plane_idx in 0..level0_planes {
            let ifd_start = w.stream_position().map_err(BioFormatsError::Io)?;

            let (strip_offset, strip_byte_count) = strip_info[0][plane_idx];

            // Build extra data for this IFD
            let mut extra: Vec<u8> = Vec::new();

            let bps_entry = repeated_short_entry(258, spp, bps, &mut extra);

            // ImageDescription (OME-XML) for first IFD only
            let description = self
                .ome_xml
                .as_deref()
                .filter(|_| plane_idx == 0)
                .map(|xml| description_entry(xml, &mut extra))
                .transpose()?;

            // XResolution and YResolution rationals
            let xres_extra_offset = extra.len() as u32;
            extra.extend_from_slice(&xres_num.to_le_bytes());
            extra.extend_from_slice(&xres_den.to_le_bytes());
            let yres_extra_offset = extra.len() as u32;
            extra.extend_from_slice(&yres_num.to_le_bytes());
            extra.extend_from_slice(&yres_den.to_le_bytes());

            // SubIFD offsets array (if we have sub-levels)
            let sub_ifd_extra_offset = extra.len() as u32;
            let start = plane_idx * num_sub_levels;
            let sub_offsets = &sub_ifd_offsets[start..start + num_sub_levels];
            if num_sub_levels > 0 {
                for &off in sub_offsets {
                    extra.extend_from_slice(&classic_tiff_u32(off, "SubIFD offset")?.to_le_bytes());
                }
            }

            // Build entries
            let mut entries: Vec<Entry> =
                vec![long_entry(256, meta.size_x), long_entry(257, meta.size_y)];
            entries.push(bps_entry);
            entries.push(short_entry(259, comp_tag));
            entries.push(short_entry(262, photometric));
            entries.push(Entry {
                tag: 273,
                typ: long_type().0,
                count: 1,
                value_or_offset: classic_tiff_u32(strip_offset, "strip offset")?,
            });
            entries.push(short_entry(277, spp));
            entries.push(long_entry(278, meta.size_y));
            entries.push(Entry {
                tag: 279,
                typ: long_type().0,
                count: 1,
                value_or_offset: classic_tiff_u32(strip_byte_count, "strip byte count")?,
            });
            entries.push(Entry {
                tag: 282,
                typ: rational_type().0,
                count: 1,
                value_or_offset: 0,
            });
            entries.push(Entry {
                tag: 283,
                typ: rational_type().0,
                count: 1,
                value_or_offset: 0,
            });
            entries.push(short_entry(284, 1));
            entries.push(short_entry(296, 3));

            add_sample_tags(&mut entries, &mut extra, spp, sf);
            entries.extend(color_map);

            entries.extend(description);

            // SubIFD tag (330) — IFD type
            if num_sub_levels > 0 && !sub_offsets.is_empty() {
                entries.push(Entry {
                    tag: 330,
                    typ: long_type().0,
                    count: sub_offsets.len() as u32,
                    value_or_offset: 0, // patched below
                });
            }

            entries.sort_by_key(|e| e.tag);

            let entry_count = entries.len() as u16;
            let ifd_data_len = 2 + entries.len() * 12 + 4; // count + entries + next-IFD

            // Write IFD entries (we'll need to patch offsets)
            let mut ifd_bytes: Vec<u8> = Vec::new();
            ifd_bytes.extend_from_slice(&entry_count.to_le_bytes());
            for e in &entries {
                ifd_bytes.extend_from_slice(&e.tag.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.typ.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.count.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.value_or_offset.to_le_bytes());
            }
            // Next IFD placeholder
            ifd_bytes.extend_from_slice(&0u32.to_le_bytes());

            let extra_file_off = ifd_start + ifd_data_len as u64;

            // Patch offsets in IFD entries
            for (i, entry) in entries.iter().enumerate() {
                let off = 2 + i * 12;
                match entry.tag {
                    258 | 338 | 339 => {
                        patch_short_array(&mut ifd_bytes, off, extra_file_off)?;
                    }
                    270 if entry.count > 4 => {
                        patch_extra_offset(&mut ifd_bytes, off, extra_file_off)?;
                    }
                    282 => {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + xres_extra_offset as u64,
                            "XResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    }
                    283 => {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + yres_extra_offset as u64,
                            "YResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    }
                    330 => {
                        if sub_offsets.len() == 1 {
                            // Inline single offset
                            ifd_bytes[off + 8..off + 12].copy_from_slice(
                                &classic_tiff_u32(sub_offsets[0], "SubIFD offset")?.to_le_bytes(),
                            );
                        } else {
                            let abs_off = classic_tiff_u32(
                                extra_file_off + sub_ifd_extra_offset as u64,
                                "SubIFD offset-array offset",
                            )?;
                            ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                        }
                    }
                    _ => {}
                }
            }

            // Patch next-IFD offset
            let next_ifd: u32 = if plane_idx + 1 < level0_planes {
                // We need to compute where the next IFD will be
                classic_tiff_u32(
                    ifd_start + ifd_data_len as u64 + extra.len() as u64,
                    "next IFD offset",
                )?
            } else {
                0
            };
            let last = ifd_bytes.len() - 4;
            ifd_bytes[last..].copy_from_slice(&next_ifd.to_le_bytes());

            w.write_all(&ifd_bytes).map_err(BioFormatsError::Io)?;
            w.write_all(&extra).map_err(BioFormatsError::Io)?;
        }

        // Patch header with first IFD offset
        w.seek(SeekFrom::Start(4)).map_err(BioFormatsError::Io)?;
        write_le_u32(
            &mut w,
            classic_tiff_u32(first_ifd_offset, "first IFD offset")?,
        )
        .map_err(BioFormatsError::Io)?;

        w.flush().map_err(BioFormatsError::Io)?;
        self.levels.clear();
        self.path = None;
        self.meta = None;
        Ok(())
    }
}

impl Default for PyramidOmeTiffWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatWriter for PyramidOmeTiffWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        has_ome_tiff_suffix(path)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if self.path.is_some() && self.levels.iter().any(|level| !level.is_empty()) {
            return Err(BioFormatsError::Format(
                "TIFF writer: close the current image before replacing pending planes".into(),
            ));
        }
        validate_tiff_writer_metadata(meta, false)?;
        // Generated XML describes just one pixel layout. Retain only
        // explicitly supplied XML when starting another dataset.
        if self.generated_xml {
            self.ome_xml = None;
            self.generated_xml = false;
        }
        self.meta = Some(meta.clone());
        if self.ome_xml.is_none() {
            let ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
            self.generated_xml = true;
            self.ome_xml = Some(generated_ome_xml(ome, meta).0);
        }
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        if self.path.is_some() && self.levels.iter().any(|level| !level.is_empty()) {
            if self.path.as_deref() == Some(path) {
                return Ok(());
            }
            return Err(BioFormatsError::Format(
                "TIFF writer: close the current image before replacing pending planes".into(),
            ));
        }
        self.meta.as_ref().ok_or_else(|| {
            BioFormatsError::Format("set_metadata must be called before set_id".into())
        })?;
        self.path = Some(path.to_path_buf());
        self.levels.clear();
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        // Accumulate into level 0
        if self.levels.is_empty() {
            self.levels.push(Vec::new());
        }
        let expected_plane = self.levels[0].len() as u32;
        if plane_index != expected_plane {
            return Err(BioFormatsError::Format(format!(
                "Pyramid TIFF writer: planes must be written in order; expected {expected_plane}, got {plane_index}"
            )));
        }
        let expected_count = expected_plane_count(meta)?;
        if plane_index >= expected_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let expected_len = expected_plane_len(meta)?;
        if data.len() < expected_len {
            return Err(BioFormatsError::Format(format!(
                "Pyramid TIFF writer: level 0 plane {plane_index} has {} bytes, expected {expected_len} bytes or more",
                data.len()
            )));
        }
        self.levels[0].push(data[..expected_len].to_vec());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.write_pyramid()
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

impl FormatWriter for TiffWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        has_tiff_suffix(path)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if self.planes_written != 0 {
            return Err(BioFormatsError::Format(
                "TIFF writer: close the current image before replacing pending planes".into(),
            ));
        }
        validate_tiff_writer_metadata(meta, true)?;
        // Generated XML describes just one pixel layout. Retain only
        // explicitly supplied XML when starting another dataset.
        if self.generated_xml {
            self.ome_xml = None;
            self.generated_xml = false;
        }
        self.meta = Some(meta.clone());
        if self.auto_ome_xml && self.ome_xml.is_none() {
            let ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
            self.generated_xml = true;
            let (xml, resolution_um) = generated_ome_xml(ome, meta);
            self.ome_xml = Some(xml);
            self.resolution_um = resolution_um;
        } else {
            self.resolution_um = metadata_calibration(meta);
        }
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        if self.planes_written != 0 {
            if self.path.as_deref() == Some(path) {
                return Ok(());
            }
            return Err(BioFormatsError::Format(
                "TIFF writer: close the current image before replacing pending planes".into(),
            ));
        }
        self.meta.as_ref().ok_or_else(|| {
            BioFormatsError::Format("set_metadata must be called before set_id".into())
        })?;
        let f = File::create(path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        // Write TIFF header: II (LE), magic 42, placeholder IFD offset = 8
        w.write_all(b"II").map_err(BioFormatsError::Io)?;
        write_le_u16(&mut w, 42).map_err(BioFormatsError::Io)?;
        write_le_u32(&mut w, 8).map_err(BioFormatsError::Io)?; // IFD offset — will patch in close()

        self.path = Some(path.to_path_buf());
        self.file = Some(w);
        self.plane_strips.clear();
        self.planes_written = 0;
        self.has_compressed_planes = false;
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane_index != self.planes_written {
            return Err(BioFormatsError::Format(format!(
                "TIFF writer: planes must be written in order; expected {}, got {}",
                self.planes_written, plane_index
            )));
        }
        let expected_count = expected_plane_count(meta)?;
        if plane_index >= expected_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        let expected_len = expected_plane_len(meta)?;
        if data.len() < expected_len {
            return Err(BioFormatsError::Format(format!(
                "TIFF writer: plane {} has {} bytes, expected {} bytes or more",
                plane_index,
                data.len(),
                expected_len
            )));
        }

        let w = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;

        // Some ImageJ readers load an uncompressed stack directly from
        // the first strip. The physical plane order must match the IFDs.
        // Variable-size strips instead use their recorded offsets.
        // Adding OME metadata later changes the logical IFD order, but
        // cannot change the layout of previously written strips. The
        // cursor may still point into that data after a backward seek.
        if self.planes_written == 0 {
            self.imagej_strip_order = self.ome_xml.is_none()
                && meta.dimension_order != crate::common::metadata::DimensionOrder::XYCZT;
        }
        if self.imagej_strip_order && !self.has_compressed_planes {
            if self.compression == WriteCompression::None {
                let channels = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
                let slices = meta.size_z.max(1);
                let (z, c, t) = crate::common::ome_metadata::zct_coords_from_order(
                    meta.dimension_order,
                    slices,
                    channels,
                    meta.size_t.max(1),
                    plane_index,
                );
                let output = c + channels * (z + slices * t);
                let offset = u64::from(output)
                    .checked_mul(expected_len as u64)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| {
                        BioFormatsError::Format("ImageJ strip offset overflow".into())
                    })?;
                classic_tiff_u32(offset, "ImageJ strip offset")?;
                if w.stream_position()? != offset {
                    w.seek(SeekFrom::Start(offset))?;
                }
            } else {
                w.seek(SeekFrom::End(0))?;
            }
        }

        let strips = write_plane_strips(
            w,
            meta,
            meta.size_x,
            meta.size_y,
            &data[..expected_len],
            self.compression,
        )?;
        self.has_compressed_planes |= self.compression != WriteCompression::None;
        self.plane_strips.push(PlaneStrips {
            compression: self.compression,
            strips,
        });
        self.planes_written += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let expected_count = expected_plane_count(meta)?;
        if self.planes_written != expected_count {
            return Err(BioFormatsError::Format(format!(
                "TIFF writer: wrote {} planes, expected {}",
                self.planes_written, expected_count
            )));
        }
        let w = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;

        let spp = if meta.is_rgb { meta.size_c } else { 1 } as u16;
        let bps = bits_per_sample_value(meta.pixel_type);
        let sf = sample_format(meta.pixel_type);

        // A directory and its extra data are adjacent, so the next IFD
        // position is known as soon as the current one is serialized.
        // Keep only one directory in memory even for very deep stacks.
        let plane_count = self.plane_strips.len();
        let imagej = imagej_description(meta);
        let (xres_num, xres_den) =
            tiff_resolution_rational(self.resolution_um[0], meta.size_x, meta.size_x)?;
        let (yres_num, yres_den) =
            tiff_resolution_rational(self.resolution_um[1], meta.size_y, meta.size_y)?;
        if !w.stream_position()?.is_multiple_of(2) {
            w.write_all(&[0])?;
        }
        let color_map = write_color_map(w, meta)?;
        let photometric = if color_map.is_some() {
            3
        } else if spp >= 3 {
            2
        } else {
            1
        };
        let first_ifd_file_offset = w.stream_position()?;
        let mut ifd_file_off = first_ifd_file_offset;

        for plane_idx in 0..plane_count {
            let input = if self.ome_xml.is_some() {
                plane_idx
            } else {
                imagej_input_plane(meta, plane_idx)?
            };
            let plane = &self.plane_strips[input];
            let comp_tag = compression_tag(plane.compression);
            let strips = &plane.strips;
            let strip_offsets: Vec<u64> = strips.iter().map(|&(offset, _)| offset).collect();
            let strip_byte_counts: Vec<u64> = strips.iter().map(|&(_, count)| count).collect();
            let planar_configuration = if meta.is_rgb && !meta.is_interleaved && spp > 1 {
                2
            } else {
                1
            };

            // Build extra data (placed right after the IFD).
            // We'll store BitsPerSample array here if spp > 2, and resolution rationals.
            let mut extra: Vec<u8> = Vec::new();

            // IFD entry count (2 bytes) + entries (12 each) + next IFD offset (4 bytes)
            // We'll compute the IFD offset for this pass.
            // Pass 1: collect entries that need offsets.

            let bps_entry = repeated_short_entry(258, spp, bps, &mut extra);

            // ImageDescription: OME-XML for the first IFD when requested,
            // otherwise Java TiffWriter's ImageJ hyperstack comment.
            let description = self
                .ome_xml
                .as_deref()
                .filter(|_| plane_idx == 0)
                .unwrap_or(&imagej);
            let desc_entry = description_entry(description, &mut extra)?;

            let xres_offset = extra.len() as u32;
            extra.extend_from_slice(&xres_num.to_le_bytes());
            extra.extend_from_slice(&xres_den.to_le_bytes());
            let yres_offset = extra.len() as u32;
            extra.extend_from_slice(&yres_num.to_le_bytes());
            extra.extend_from_slice(&yres_den.to_le_bytes());

            // Build sorted entry list
            let mut entries: Vec<Entry> = vec![
                long_entry(256, meta.size_x),
                long_entry(257, meta.size_y),
                bps_entry,
                short_entry(259, comp_tag),
                short_entry(262, photometric),
                long_array_entry(273, &strip_offsets, &mut extra)?,
                short_entry(277, spp),
                long_entry(278, meta.size_y), // RowsPerStrip = full image height
                long_array_entry(279, &strip_byte_counts, &mut extra)?,
                Entry {
                    tag: 282,
                    typ: rational_type().0,
                    count: 1,
                    value_or_offset: 0,
                }, // XResolution
                Entry {
                    tag: 283,
                    typ: rational_type().0,
                    count: 1,
                    value_or_offset: 0,
                }, // YResolution
                short_entry(284, planar_configuration),
                short_entry(296, 3), // ResolutionUnit = centimeter
            ];

            // Add SampleFormat if not default (unsigned int = 1)
            add_sample_tags(&mut entries, &mut extra, spp, sf);
            entries.extend(color_map);

            entries.push(desc_entry);
            entries.sort_by_key(|e| e.tag);

            let mut ifd_bytes: Vec<u8> = Vec::new();
            let entry_count = entries.len() as u16;
            ifd_bytes.extend_from_slice(&entry_count.to_le_bytes());

            for e in &entries {
                ifd_bytes.extend_from_slice(&e.tag.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.typ.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.count.to_le_bytes());
                ifd_bytes.extend_from_slice(&e.value_or_offset.to_le_bytes());
            }

            // Append next IFD placeholder (4 bytes)
            ifd_bytes.extend_from_slice(&0u32.to_le_bytes());

            let extra_file_off = ifd_file_off + ifd_bytes.len() as u64;
            let next_offset = extra_file_off + extra.len() as u64;
            // Patch the entry values that point into extra data.
            // We need to walk through entries again.
            // IFD layout: 2-byte count, then 12-byte entries.
            for (i, entry) in entries.iter().enumerate() {
                let off = 2 + i * 12;
                match entry.tag {
                    258 | 338 | 339 => {
                        patch_short_array(&mut ifd_bytes, off, extra_file_off)?;
                    }
                    282 => {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + xres_offset as u64,
                            "XResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    }
                    283 => {
                        let abs_off = classic_tiff_u32(
                            extra_file_off + yres_offset as u64,
                            "YResolution offset",
                        )?;
                        ifd_bytes[off + 8..off + 12].copy_from_slice(&abs_off.to_le_bytes());
                    }
                    270 if entry.count > 4 => {
                        patch_extra_offset(&mut ifd_bytes, off, extra_file_off)?;
                    }
                    273 | 279 if entry.count > 1 => {
                        patch_extra_offset(&mut ifd_bytes, off, extra_file_off)?;
                    }
                    // Single StripOffsets / StripByteCounts are already absolute.
                    _ => {}
                }
            }

            // Patch next-IFD offset (last 4 bytes of ifd_bytes)
            let next_ifd: u32 = if plane_idx + 1 < plane_count {
                classic_tiff_u32(next_offset, "next IFD offset")?
            } else {
                0
            };
            let last = ifd_bytes.len() - 4;
            ifd_bytes[last..].copy_from_slice(&next_ifd.to_le_bytes());

            ifd_file_off = next_offset;
            w.write_all(&ifd_bytes).map_err(BioFormatsError::Io)?;
            w.write_all(&extra).map_err(BioFormatsError::Io)?;
        }

        // Patch header: write first_ifd_file_offset at byte 4
        w.seek(SeekFrom::Start(4)).map_err(BioFormatsError::Io)?;
        write_le_u32(
            w,
            classic_tiff_u32(first_ifd_file_offset, "first IFD offset")?,
        )
        .map_err(BioFormatsError::Io)?;

        w.flush().map_err(BioFormatsError::Io)?;
        self.file = None;
        self.meta = None;
        self.plane_strips.clear();
        self.planes_written = 0;
        self.has_compressed_planes = false;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

// =============================================================================
// In-place TIFF metadata overwrite — faithful port of Java
// loci.formats.tiff.TiffSaver: overwriteComment / overwriteIFDValue /
// overwriteLastIFDOffset and the makeValidIFD helper.
//
// These functions surgically edit an EXISTING TIFF file's IFD entry (e.g. the
// ImageDescription / OME-XML in IFD 0) in place: if the new value fits in the
// original allocation it is overwritten at its offset; otherwise the new value
// is appended at EOF and the entry's offset/count are rewritten to point there.
// This lets you update OME-XML in a TIFF without rewriting the pixel data.
//
// Strictly additive — none of the existing TiffWriter write paths are touched.
// =============================================================================

use std::io::Read;

/// A value to write into an IFD entry, mirroring the `Object` overloads handled
/// by Java `TiffSaver.writeIFDValue`. Only the variants needed for metadata
/// overwrite are modelled (this is the same set the Java method special-cases).
#[derive(Debug, Clone)]
pub enum TiffSaverValue {
    /// ASCII string (IFD type 2). A trailing NUL is appended, exactly like Java.
    Ascii(String),
    /// BYTE array (IFD type 1) — the Java `short[]` branch emits one byte per
    /// element via `writeByte`.
    ByteArray(Vec<u8>),
    /// SHORT array (IFD type 3).
    Short(Vec<u16>),
    /// LONG array (IFD type 4 in classic TIFF, LONG8/type 16 in BigTIFF).
    Long(Vec<u64>),
    /// FLOAT array (IFD type 11).
    Float(Vec<f32>),
    /// DOUBLE array (IFD type 12).
    Double(Vec<f64>),
}

/// Byte-order / BigTIFF context for the overwrite routines.
#[derive(Clone, Copy)]
struct TiffSaverCtx {
    little: bool,
    big_tiff: bool,
}

impl TiffSaverCtx {
    /// Mirrors Java `writeIntValue`: 8 bytes for BigTIFF, else 4.
    fn int_value_bytes(&self, v: u64) -> Vec<u8> {
        if self.big_tiff {
            if self.little {
                v.to_le_bytes().to_vec()
            } else {
                v.to_be_bytes().to_vec()
            }
        } else {
            let v = v as u32;
            if self.little {
                v.to_le_bytes().to_vec()
            } else {
                v.to_be_bytes().to_vec()
            }
        }
    }

    fn u16_bytes(&self, v: u16) -> [u8; 2] {
        if self.little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }

    fn read_u16(&self, b: &[u8]) -> u16 {
        if self.little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    }

    fn read_u32(&self, b: &[u8]) -> u32 {
        if self.little {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    }

    fn read_u64(&self, b: &[u8]) -> u64 {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[..8]);
        if self.little {
            u64::from_le_bytes(a)
        } else {
            u64::from_be_bytes(a)
        }
    }
}

/// TIFF type element sizes in bytes — mirrors Java `IFDType.getBytesPerElement()`.
fn tiff_type_bytes(typ: u16) -> Option<u32> {
    Some(match typ {
        1 | 2 | 6 | 7 => 1,              // BYTE, ASCII, SBYTE, UNDEFINED
        3 | 8 => 2,                      // SHORT, SSHORT
        4 | 9 | 11 | 13 => 4,            // LONG, SLONG, FLOAT, IFD
        5 | 10 | 12 | 16 | 17 | 18 => 8, // RATIONAL, SRATIONAL, DOUBLE, LONG8, SLONG8, IFD8
        _ => return None,
    })
}

/// A parsed TIFF IFD directory entry (mirrors `TiffIFDEntry`): type, value
/// count, and the offset where the value lives. For in-line values
/// `value_offset` is the file position of the value field within the entry.
struct ParsedEntry {
    typ: u16,
    value_count: u64,
    value_offset: u64,
}

/// Mirror of Java `TiffParser.checkHeader`: returns (little_endian, big_tiff)
/// or an error if the header is not a valid TIFF.
fn check_tiff_header(buf: &[u8]) -> Result<(bool, bool)> {
    if buf.len() < 4 {
        return Err(BioFormatsError::Format("Invalid TIFF header".into()));
    }
    let little = match (buf[0], buf[1]) {
        (0x49, 0x49) => true,  // "II"
        (0x4D, 0x4D) => false, // "MM"
        _ => return Err(BioFormatsError::Format("Invalid TIFF header".into())),
    };
    let magic = if little {
        u16::from_le_bytes([buf[2], buf[3]])
    } else {
        u16::from_be_bytes([buf[2], buf[3]])
    };
    let big_tiff = match magic {
        42 => false,
        43 => true,
        _ => return Err(BioFormatsError::Format("Invalid TIFF header".into())),
    };
    Ok((little, big_tiff))
}

/// Read the first-IFD offset from a TIFF header.
fn first_ifd_offset(buf: &[u8], ctx: &TiffSaverCtx) -> Result<u64> {
    if ctx.big_tiff {
        if buf.len() < 16 {
            return Err(BioFormatsError::Format("Truncated BigTIFF header".into()));
        }
        Ok(ctx.read_u64(&buf[8..16]))
    } else {
        if buf.len() < 8 {
            return Err(BioFormatsError::Format("Truncated TIFF header".into()));
        }
        Ok(ctx.read_u32(&buf[4..8]) as u64)
    }
}

/// Walk the IFD chain and return every IFD's file offset, mirroring
/// `TiffParser.getIFDOffsets()`.
fn ifd_offsets(data: &[u8], ctx: &TiffSaverCtx) -> Result<Vec<u64>> {
    let bytes_per_entry: u64 = if ctx.big_tiff { 20 } else { 12 };
    let mut offsets = Vec::new();
    let mut offset = first_ifd_offset(data, ctx)?;
    let mut seen = std::collections::HashSet::new();
    while offset != 0 {
        if !seen.insert(offset) {
            // Defensive: avoid infinite loop on a cyclic/corrupt chain.
            break;
        }
        let o = offset as usize;
        if o + (if ctx.big_tiff { 8 } else { 2 }) > data.len() {
            return Err(BioFormatsError::Format("IFD offset past EOF".into()));
        }
        let num = if ctx.big_tiff {
            ctx.read_u64(&data[o..o + 8])
        } else {
            ctx.read_u16(&data[o..o + 2]) as u64
        };
        offsets.push(offset);
        // next-IFD pointer follows the directory entries
        let next_off =
            o + (if ctx.big_tiff { 8 } else { 2 }) as usize + (bytes_per_entry * num) as usize;
        if next_off + (if ctx.big_tiff { 8 } else { 4 }) > data.len() {
            break;
        }
        offset = if ctx.big_tiff {
            ctx.read_u64(&data[next_off..next_off + 8])
        } else {
            ctx.read_u32(&data[next_off..next_off + 4]) as u64
        };
    }
    Ok(offsets)
}

/// Read a single IFD directory entry from `data` at `pos`, mirroring
/// `TiffParser.readTiffIFDEntry`. The returned `value_offset` is, for in-line
/// values, the file offset of the value field; for out-of-line values it is the
/// offset the entry points to.
fn read_ifd_entry(data: &[u8], pos: u64, ctx: &TiffSaverCtx) -> Result<(u16, ParsedEntry)> {
    let p = pos as usize;
    let bytes_per_entry = if ctx.big_tiff { 20 } else { 12 };
    if p + bytes_per_entry > data.len() {
        return Err(BioFormatsError::Format("IFD entry past EOF".into()));
    }
    let tag = ctx.read_u16(&data[p..p + 2]);
    let typ = ctx.read_u16(&data[p + 2..p + 4]);
    let bytes_per_elem = tiff_type_bytes(typ)
        .ok_or_else(|| BioFormatsError::Format(format!("Unknown TIFF type {typ}")))?;
    let (value_count, count_field_bytes) = if ctx.big_tiff {
        (ctx.read_u64(&data[p + 4..p + 12]), 8usize)
    } else {
        (ctx.read_u32(&data[p + 4..p + 8]) as u64, 4usize)
    };
    let value_field_pos = pos + 4 + count_field_bytes as u64;
    let inline_capacity = if ctx.big_tiff { 8u64 } else { 4u64 };
    let total_bytes = value_count.saturating_mul(bytes_per_elem as u64);
    let value_offset = if total_bytes > inline_capacity {
        // out-of-line: the value field holds an offset
        if ctx.big_tiff {
            ctx.read_u64(&data[value_field_pos as usize..value_field_pos as usize + 8])
        } else {
            ctx.read_u32(&data[value_field_pos as usize..value_field_pos as usize + 4]) as u64
        }
    } else {
        // in-line: value lives in the entry itself
        value_field_pos
    };
    Ok((
        tag,
        ParsedEntry {
            typ,
            value_count,
            value_offset,
        },
    ))
}

/// Serialize the value bytes + canonical (type, count) for an IFD value,
/// mirroring Java `TiffSaver.writeIFDValue`. Returns `(new_type, new_count,
/// serialized_bytes)`. `serialized_bytes` is the raw value payload (without
/// padding); the caller decides in-line (fits inline capacity) vs out-of-line
/// using the same `extraBuf.length()==0` test Java uses.
fn serialize_ifd_value(ctx: &TiffSaverCtx, value: &TiffSaverValue) -> (u16, u64, Vec<u8>) {
    match value {
        TiffSaverValue::Ascii(s) => {
            // ASCII — Java writes the bytes plus a concluding NUL; count = len+1.
            let mut bytes = s.as_bytes().to_vec();
            bytes.push(0);
            let count = bytes.len() as u64;
            (2, count, bytes)
        }
        TiffSaverValue::ByteArray(q) => (1, q.len() as u64, q.clone()),
        TiffSaverValue::Short(q) => {
            let mut bytes = Vec::with_capacity(q.len() * 2);
            for &v in q {
                bytes.extend_from_slice(&ctx.u16_bytes(v));
            }
            (3, q.len() as u64, bytes)
        }
        TiffSaverValue::Long(q) => {
            let typ = if ctx.big_tiff { 16 } else { 4 };
            let mut bytes = Vec::new();
            for &v in q {
                bytes.extend_from_slice(&ctx.int_value_bytes(v));
            }
            (typ, q.len() as u64, bytes)
        }
        TiffSaverValue::Float(q) => {
            let mut bytes = Vec::with_capacity(q.len() * 4);
            for &v in q {
                if ctx.little {
                    bytes.extend_from_slice(&v.to_le_bytes());
                } else {
                    bytes.extend_from_slice(&v.to_be_bytes());
                }
            }
            (11, q.len() as u64, bytes)
        }
        TiffSaverValue::Double(q) => {
            let mut bytes = Vec::with_capacity(q.len() * 8);
            for &v in q {
                if ctx.little {
                    bytes.extend_from_slice(&v.to_le_bytes());
                } else {
                    bytes.extend_from_slice(&v.to_be_bytes());
                }
            }
            (12, q.len() as u64, bytes)
        }
    }
}

/// Overwrite one TIFF directory entry, checking byte capacity even when
/// the replacement uses a different element type.
fn overwrite_ifd_value_at_offset(
    path: &Path,
    data: &mut Vec<u8>,
    ctx: &TiffSaverCtx,
    ifd_offset: u64,
    tag: u16,
    value: &TiffSaverValue,
) -> Result<()> {
    let bytes_per_entry: u64 = if ctx.big_tiff { 20 } else { 12 };
    let dir_count_bytes: u64 = if ctx.big_tiff { 8 } else { 2 };

    let o = ifd_offset as usize;
    if o + dir_count_bytes as usize > data.len() {
        return Err(BioFormatsError::Format("IFD offset past EOF".into()));
    }
    let num = if ctx.big_tiff {
        ctx.read_u64(&data[o..o + 8])
    } else {
        ctx.read_u16(&data[o..o + 2]) as u64
    };

    for i in 0..num {
        let entry_pos = ifd_offset + dir_count_bytes + bytes_per_entry * i;
        let (etag, entry) = read_ifd_entry(data, entry_pos, ctx)?;
        if etag != tag {
            continue;
        }

        // Build the new value's canonical fields + serialized bytes.
        let (new_type, new_count, serialized) = serialize_ifd_value(ctx, value);

        // In-line vs out-of-line, mirroring Java's `extraBuf.length() == 0`:
        // a value is in-line iff its serialized size fits the inline capacity.
        let inline_capacity: u64 = if ctx.big_tiff { 8 } else { 4 };
        let is_inline = serialized.len() as u64 <= inline_capacity;
        let invalid = || BioFormatsError::Format("TIFF value exceeds file bounds".into());
        let old_elem_bytes = u64::from(tiff_type_bytes(entry.typ).ok_or_else(invalid)?);
        let old_len = entry
            .value_count
            .checked_mul(old_elem_bytes)
            .ok_or_else(invalid)?;
        let file_len = data.len() as u64;
        let old_end = entry
            .value_offset
            .checked_add(old_len)
            .filter(|&end| end <= file_len)
            .ok_or_else(invalid)?;
        // A ColorMap can be shared by multiple main IFDs and SubIFDs.
        // Updating just this directory must leave their palette intact.
        let reuse_external = old_len > inline_capacity && tag != super::ifd::tag::COLOR_MAP;
        if reuse_external {
            data[entry.value_offset as usize..old_end as usize].fill(0);
        }

        // A shorter element count may use MORE bytes. An inline value field
        // also cannot hold external data because it must store the new pointer.
        let new_offset = if is_inline {
            None
        } else {
            let offset =
                if reuse_external && (serialized.len() as u64 <= old_len || old_end == file_len) {
                    entry.value_offset
                } else {
                    file_len.next_multiple_of(if ctx.big_tiff { 8 } else { 2 })
                };
            if !ctx.big_tiff {
                classic_tiff_u32(offset, "replacement offset")?;
                classic_tiff_u32(new_count, "replacement count")?;
            }
            Some(offset)
        };

        // Overwrite the old entry: Java seeks `entry_pos + 2` (past the tag) and
        // writes type(2), count(int), offset-or-inline-value(int).
        let mut field = Vec::new();
        field.extend_from_slice(&ctx.u16_bytes(new_type));
        field.extend_from_slice(&ctx.int_value_bytes(new_count));
        if let Some(offset) = new_offset {
            field.extend_from_slice(&ctx.int_value_bytes(offset));
        } else {
            field.extend_from_slice(&serialized);
            field.resize(field.len() + inline_capacity as usize - serialized.len(), 0);
        }
        let tail_len = bytes_per_entry as usize - 2;
        debug_assert_eq!(field.len(), tail_len);
        let fstart = (entry_pos + 2) as usize;
        data[fstart..fstart + tail_len].copy_from_slice(&field[..tail_len]);

        // Write out-of-line data at new_offset (may extend the file).
        if let Some(offset) = new_offset {
            let start = usize::try_from(offset).map_err(|_| invalid())?;
            let end = start
                .checked_add(serialized.len())
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(invalid)?;
            if end > data.len() {
                data.resize(end, 0);
            }
            data[start..end].copy_from_slice(&serialized);
        }

        std::fs::write(path, &*data).map_err(BioFormatsError::Io)?;
        return Ok(());
    }

    Err(BioFormatsError::Format(format!("Tag not found ({tag})")))
}

/// Surgically overwrite the value of `tag` in IFD number `ifd_index` of the TIFF
/// at `path`. Faithful port of Java
/// `TiffSaver.overwriteIFDValue(RandomAccessInputStream, int ifd, int tag, Object value)`.
///
/// Reuse the original allocation when possible. External ColorMaps get
/// separate storage because other directories can share the original palette.
pub fn overwrite_ifd_value(
    path: &Path,
    ifd_index: usize,
    tag: u16,
    value: TiffSaverValue,
) -> Result<()> {
    let mut data = std::fs::read(path).map_err(BioFormatsError::Io)?;
    let (little, big_tiff) = check_tiff_header(&data)?;
    let ctx = TiffSaverCtx { little, big_tiff };

    let offsets = ifd_offsets(&data, &ctx)?;
    if ifd_index >= offsets.len() {
        return Err(BioFormatsError::Format(format!(
            "No such IFD ({ifd_index} of {})",
            offsets.len()
        )));
    }
    let ifd_offset = offsets[ifd_index];
    overwrite_ifd_value_at_offset(path, &mut data, &ctx, ifd_offset, tag, &value)
}

/// Convenience method for overwriting a file's first ImageDescription
/// (tag 270, `IFD.IMAGE_DESCRIPTION`). Faithful port of Java
/// `TiffSaver.overwriteComment(in, value)`.
pub fn overwrite_comment(path: &Path, comment: &str) -> Result<()> {
    overwrite_ifd_value(path, 0, 270, TiffSaverValue::Ascii(comment.to_string()))
}

/// Overwrite the last IFD's next-IFD pointer with 0, faithful port of Java
/// `TiffSaver.overwriteLastIFDOffset`. After this call the IFD chain is
/// terminated at whatever was previously the last IFD in the file.
pub fn overwrite_last_ifd_offset(path: &Path) -> Result<()> {
    let mut data = std::fs::read(path).map_err(BioFormatsError::Io)?;
    let (little, big_tiff) = check_tiff_header(&data)?;
    let ctx = TiffSaverCtx { little, big_tiff };
    let bytes_per_entry: u64 = if ctx.big_tiff { 20 } else { 12 };
    let dir_count_bytes: u64 = if ctx.big_tiff { 8 } else { 2 };

    let offsets = ifd_offsets(&data, &ctx)?;
    let last = *offsets
        .last()
        .ok_or_else(|| BioFormatsError::Format("No IFDs in file".into()))?;
    let o = last as usize;
    let num = if ctx.big_tiff {
        ctx.read_u64(&data[o..o + 8])
    } else {
        ctx.read_u16(&data[o..o + 2]) as u64
    };
    // next-IFD pointer immediately follows the directory entries
    let next_ptr_pos = (last + dir_count_bytes + bytes_per_entry * num) as usize;
    let zero = ctx.int_value_bytes(0);
    if next_ptr_pos + zero.len() > data.len() {
        data.resize(next_ptr_pos + zero.len(), 0);
    }
    data[next_ptr_pos..next_ptr_pos + zero.len()].copy_from_slice(&zero);
    std::fs::write(path, &data).map_err(BioFormatsError::Io)?;
    Ok(())
}

/// Faithful port of Java `TiffSaver.makeValidIFD(ifd, pixelType, nChannels)`.
/// Fills in the mandatory pixel-related IFD fields for a freshly-built IFD map.
/// This operates on a tag→`IfdValue` map (the Rust analogue of Java's `IFD`),
/// and is provided for parity; the existing TiffWriter does not use an IFD map
/// for its own write path.
pub fn make_valid_ifd(
    ifd: &mut std::collections::HashMap<u16, crate::tiff::ifd::IfdValue>,
    pixel_type: PixelType,
    n_channels: u16,
) {
    use crate::tiff::ifd::IfdValue;
    // Tag constants (mirroring loci.formats.tiff.IFD).
    const BITS_PER_SAMPLE: u16 = 258;
    const COMPRESSION: u16 = 259;
    const PHOTOMETRIC_INTERPRETATION: u16 = 262;
    const SAMPLES_PER_PIXEL: u16 = 277;
    const X_RESOLUTION: u16 = 282;
    const Y_RESOLUTION: u16 = 283;
    const ROWS_PER_STRIP: u16 = 278;
    const SAMPLE_FORMAT: u16 = 339;
    const COLOR_MAP: u16 = 320;
    const SOFTWARE: u16 = 305;
    const IMAGE_DESCRIPTION: u16 = 270;
    const EXTRA_SAMPLES: u16 = 338;
    const TILE_WIDTH: u16 = 322;
    const TILE_LENGTH: u16 = 323;

    let bps = 8 * pixel_type.bytes_per_sample() as u16;
    ifd.insert(
        BITS_PER_SAMPLE,
        IfdValue::Short(vec![bps; n_channels as usize]),
    );

    if matches!(pixel_type, PixelType::Float32 | PixelType::Float64) {
        ifd.insert(SAMPLE_FORMAT, IfdValue::Short(vec![3]));
    }
    // TiffCompression.UNCOMPRESSED == 1
    ifd.entry(COMPRESSION)
        .or_insert_with(|| IfdValue::Short(vec![1]));

    // PhotoInterp: BLACK_IS_ZERO=1, RGB_PALETTE=3, RGB=2, Y_CB_CR=6
    let mut pi: u16 = 1;
    let compression_code = ifd.get(&COMPRESSION).and_then(|v| v.as_u16()).unwrap_or(1);
    if n_channels == 1 && ifd.contains_key(&COLOR_MAP) {
        pi = 3;
    } else if n_channels == 3 || n_channels == 4 {
        if compression_code == 7 {
            // TiffCompression.JPEG == 7
            pi = 6;
        } else {
            pi = 2;
        }
        if n_channels == 4 {
            ifd.insert(EXTRA_SAMPLES, IfdValue::Short(vec![0]));
        }
    }
    ifd.insert(PHOTOMETRIC_INTERPRETATION, IfdValue::Short(vec![pi]));
    ifd.insert(SAMPLES_PER_PIXEL, IfdValue::Short(vec![n_channels]));

    ifd.entry(X_RESOLUTION)
        .or_insert_with(|| IfdValue::Rational(vec![(1, 1)]));
    ifd.entry(Y_RESOLUTION)
        .or_insert_with(|| IfdValue::Rational(vec![(1, 1)]));
    ifd.entry(SOFTWARE)
        .or_insert_with(|| IfdValue::Ascii("bioformats-rs".to_string()));
    if !ifd.contains_key(&ROWS_PER_STRIP)
        && !ifd.contains_key(&TILE_WIDTH)
        && !ifd.contains_key(&TILE_LENGTH)
    {
        ifd.insert(ROWS_PER_STRIP, IfdValue::Long(vec![1]));
    }
    ifd.entry(IMAGE_DESCRIPTION)
        .or_insert_with(|| IfdValue::Ascii(String::new()));
}

/// Read the ImageDescription (tag 270) string from IFD 0 of a TIFF file.
/// Helper used by tests and callers verifying an overwrite round-trip.
pub fn read_first_comment(path: &Path) -> Result<Option<String>> {
    let mut data = Vec::new();
    File::open(path)
        .map_err(BioFormatsError::Io)?
        .read_to_end(&mut data)
        .map_err(BioFormatsError::Io)?;
    let (little, big_tiff) = check_tiff_header(&data)?;
    let ctx = TiffSaverCtx { little, big_tiff };
    let offsets = ifd_offsets(&data, &ctx)?;
    let Some(&ifd0) = offsets.first() else {
        return Ok(None);
    };
    let dir_count_bytes: u64 = if ctx.big_tiff { 8 } else { 2 };
    let bytes_per_entry: u64 = if ctx.big_tiff { 20 } else { 12 };
    let o = ifd0 as usize;
    let num = if ctx.big_tiff {
        ctx.read_u64(&data[o..o + 8])
    } else {
        ctx.read_u16(&data[o..o + 2]) as u64
    };
    for i in 0..num {
        let entry_pos = ifd0 + dir_count_bytes + bytes_per_entry * i;
        let (tag, entry) = read_ifd_entry(&data, entry_pos, &ctx)?;
        if tag == 270 {
            let start = entry.value_offset as usize;
            let mut len = entry.value_count as usize;
            let raw = &data[start..(start + len).min(data.len())];
            // strip trailing NUL(s)
            while len > 0 && raw.get(len - 1) == Some(&0) {
                len -= 1;
            }
            let s = String::from_utf8_lossy(&raw[..len.min(raw.len())]).into_owned();
            return Ok(Some(s));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod overwrite_tests {
    use super::*;
    use crate::common::metadata::ImageMetadata;
    use crate::common::pixel_type::PixelType;

    #[test]
    fn imagej_directories_use_logical_channels_and_czt_order_only_for_plain_tiff() {
        use crate::common::metadata::DimensionOrder;
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.tif");
        for rgb in [false, true] {
            let count = if rgb { 4 } else { 8 };
            let meta = ImageMetadata {
                size_x: 1,
                size_y: 1,
                size_z: 2,
                size_t: 2,
                size_c: if rgb { 3 } else { 2 },
                is_rgb: rgb,
                is_interleaved: rgb,
                image_count: count,
                dimension_order: DimensionOrder::XYTZC,
                ..Default::default()
            };
            for ome in [false, true] {
                let mut writer = TiffWriter::new();
                if ome {
                    writer = writer.with_auto_ome_xml();
                }
                writer.set_metadata(&meta).unwrap();
                writer.set_id(&path).unwrap();
                for plane in 0..count {
                    writer
                        .save_bytes(plane, &vec![plane as u8; if rgb { 3 } else { 1 }])
                        .unwrap();
                }
                writer.close().unwrap();
                let bytes = std::fs::read(&path).unwrap();
                let mut parser = TiffParser::new(std::io::Cursor::new(&bytes)).unwrap();
                let ifds = parser.read_ifds().unwrap();
                let planes: Vec<_> = ifds
                    .iter()
                    .map(|ifd| bytes[ifd.get_u32(tag::STRIP_OFFSETS).unwrap() as usize])
                    .collect();
                if !ome {
                    let stride = if rgb { 3 } else { 1 };
                    for (i, &v) in planes.iter().enumerate() {
                        assert_eq!(bytes[8 + i * stride], v);
                    }
                }
                if ome {
                    assert_eq!(planes, (0..count as u8).collect::<Vec<_>>());
                } else if rgb {
                    let description = ifds[0].get_str(tag::IMAGE_DESCRIPTION).unwrap();
                    assert!(description.contains("images=4\nchannels=1\nslices=2\nframes=2"));
                    assert_eq!(planes, [0, 2, 1, 3]);
                } else {
                    assert_eq!(planes, [0, 4, 2, 6, 1, 5, 3, 7]);
                }
            }
        }
    }

    #[test]
    fn late_ome_metadata_preserves_physically_reordered_strips() {
        use crate::common::metadata::DimensionOrder;
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.ome.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 2,
            size_c: 2,
            image_count: 4,
            dimension_order: DimensionOrder::XYZCT,
            ..Default::default()
        };
        let mut writer = TiffWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        // Input planes 0, 1, 2 occupy physical slots 0, 2, 1.
        for i in 0..3 {
            writer.save_bytes(i, &[10 + i as u8]).unwrap();
        }
        writer.set_ome_metadata(&Default::default()).unwrap();
        writer.save_bytes(3, &[13]).unwrap();
        writer.close().unwrap();
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[8..12], &[10, 12, 11, 13]);
        let mut parser = TiffParser::new(std::io::Cursor::new(&bytes)).unwrap();
        let ifds = parser.read_ifds().unwrap();
        assert_eq!(ifds.len(), 4);
        for (i, ifd) in ifds.iter().enumerate() {
            let offset = ifd.get_u32(tag::STRIP_OFFSETS).unwrap() as usize;
            assert_eq!(bytes[offset], 10 + i as u8);
        }
    }

    #[test]
    fn shared_16_bit_palette_is_charged_once_for_deep_stacks() {
        use crate::tiff::{
            ifd::{tag, IfdValue},
            parser::TiffParser,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep.ome.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 700,
            image_count: 700,
            pixel_type: PixelType::Uint16,
            bits_per_pixel: 16,
            is_indexed: true,
            lookup_table: Some(crate::LookupTable {
                red: vec![1234],
                green: vec![2345],
                blue: vec![3456],
            }),
            ..Default::default()
        };
        let planes: Vec<_> = (0..700u16).map(|p| p.to_le_bytes().to_vec()).collect();
        crate::ImageWriter::save(&path, &meta, &planes).unwrap();
        let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
        let ifds = parser.read_ifds().unwrap();
        assert_eq!(ifds.len(), 700);
        let Some(IfdValue::SharedShort(first)) = ifds[0].get(tag::COLOR_MAP) else {
            panic!("missing shared palette")
        };
        let Some(IfdValue::SharedShort(last)) = ifds[699].get(tag::COLOR_MAP) else {
            panic!("missing last palette")
        };
        assert!(std::sync::Arc::ptr_eq(first, last));
        let mut reader = crate::ImageReader::open(&path).unwrap();
        assert_eq!(reader.open_bytes(699).unwrap(), planes[699]);

        // Another 700 copies in the subdirectories alone would exceed
        // the parser's 256 MiB budget for a single physical ColorMap.
        use crate::common::reader::FormatReader;
        let path = dir.path().join("deep-pyramid.ome.tif");
        let mut writer = PyramidOmeTiffWriter::new();
        writer
            .set_metadata(&ImageMetadata { size_x: 2, ..meta })
            .unwrap();
        writer.set_id(&path).unwrap();
        for i in 0..700 {
            writer.save_bytes(i, &[0; 4]).unwrap();
        }
        writer.add_resolution_level(planes);
        writer.close().unwrap();
        let mut reader = crate::tiff::TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        let Some(IfdValue::SharedShort(main)) = reader.ifd(0).unwrap().get(tag::COLOR_MAP) else {
            panic!("missing main palette")
        };
        let Some(IfdValue::SharedShort(sub)) = reader.ifd(1399).unwrap().get(tag::COLOR_MAP) else {
            panic!("missing SubIFD palette")
        };
        assert!(std::sync::Arc::ptr_eq(main, sub));
        reader.set_resolution(1).unwrap();
        assert_eq!(reader.open_bytes(699).unwrap(), 699u16.to_le_bytes());
        assert_eq!(reader.lookup_table(699).unwrap().unwrap().green[0], 2345);
    }

    #[test]
    fn indexed_tiffs_share_padded_palette_across_directories_and_levels() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("palette.tif");
        for (pixel_type, red, expected) in [
            (PixelType::Uint8, 255, 0xff00),
            (PixelType::Uint8, 0x1234, 0x1234),
            (PixelType::Uint16, 255, 255),
        ] {
            let width = pixel_type.bytes_per_sample();
            let entries = 1 << (8 * width);
            let meta = ImageMetadata {
                size_x: 2,
                size_y: 1,
                size_z: 2,
                image_count: 2,
                pixel_type,
                bits_per_pixel: (8 * width) as u16,
                is_indexed: true,
                lookup_table: Some(crate::LookupTable {
                    red: vec![0, red],
                    green: vec![1, 0],
                    blue: vec![0, 2],
                }),
                ..Default::default()
            };
            let mut plane = vec![0; 2 * width];
            plane[width] = 1;
            for pyramid in [false, true] {
                if pyramid {
                    let mut writer = PyramidOmeTiffWriter::new();
                    writer.set_metadata(&meta).unwrap();
                    writer.set_id(&path).unwrap();
                    writer.save_bytes(0, &plane).unwrap();
                    writer.save_bytes(1, &plane).unwrap();
                    writer.add_resolution_level(vec![plane[..width].to_vec(); 2]);
                    writer.close().unwrap();
                } else {
                    crate::ImageWriter::save(&path, &meta, &[plane.clone(), plane.clone()])
                        .unwrap();
                }
                let bytes = std::fs::read(&path).unwrap();
                // One palette per stack, including all subresolutions.
                assert!(bytes.len() < 6 * entries + 8192);
                let mut parser = TiffParser::new(std::io::Cursor::new(&bytes)).unwrap();
                let mut ifds = parser.read_ifds().unwrap();
                assert_eq!(ifds.len(), 2);
                for i in 0..2 {
                    let offset = ifds[i].get_u32(tag::STRIP_OFFSETS).unwrap() as usize;
                    assert_eq!(&bytes[offset..offset + plane.len()], plane);
                    if pyramid {
                        let sub = ifds[i].get_u32(tag::SUB_IFD).unwrap();
                        ifds.push(parser.read_ifd(sub.into()).unwrap().0);
                    }
                }
                for ifd in &ifds {
                    assert_eq!(ifd.get_u16(tag::PHOTOMETRIC_INTERPRETATION), Some(3));
                    let lut = ifd.get_vec_u16(tag::COLOR_MAP);
                    assert_eq!(lut.len(), 3 * entries);
                    assert_eq!(lut[1], expected);
                    let scale = if expected == 0xff00 { 256 } else { 1 };
                    assert_eq!(lut[entries], scale);
                    assert_eq!(lut[entries * 2 + 1], 2 * scale);
                    assert_eq!(lut[entries * 3 - 1], 0);
                }
            }
        }
    }

    #[test]
    fn replacing_one_color_map_preserves_other_main_and_reduced_images() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replace_palette.tif");
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_z: 2,
            image_count: 2,
            is_indexed: true,
            lookup_table: Some(crate::LookupTable {
                red: vec![0, 255],
                green: vec![0, 0],
                blue: vec![0, 0],
            }),
            ..Default::default()
        };
        for pyramid in [false, true] {
            if pyramid {
                let mut writer = PyramidOmeTiffWriter::new();
                writer.set_metadata(&meta).unwrap();
                writer.set_id(&path).unwrap();
                writer.save_bytes(0, &[1, 0]).unwrap();
                writer.save_bytes(1, &[0, 1]).unwrap();
                writer.add_resolution_level(vec![vec![1], vec![1]]);
                writer.close().unwrap();
            } else {
                crate::ImageWriter::save(&path, &meta, &[vec![1, 0], vec![0, 1]]).unwrap();
            }
            let mut green = vec![0; 768];
            green[257] = 0xff00;
            overwrite_ifd_value(
                &path,
                0,
                tag::COLOR_MAP,
                TiffSaverValue::Short(green.clone()),
            )
            .unwrap();
            let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
            let ifds = parser.read_ifds().unwrap();
            assert_eq!(ifds[0].get_vec_u16(tag::COLOR_MAP), green);
            let mut red = vec![0u16; 768];
            red[1] = 0xff00;
            assert_eq!(ifds[1].get_vec_u16(tag::COLOR_MAP), red);
            if pyramid {
                for ifd in &ifds {
                    let sub = ifd.get_u32(tag::SUB_IFD).unwrap();
                    let (reduced, _) = parser.read_ifd(sub.into()).unwrap();
                    assert_eq!(reduced.get_vec_u16(tag::COLOR_MAP), red);
                }
                use crate::common::reader::FormatReader;
                let mut reader = crate::tiff::TiffReader::new();
                reader.set_flattened_resolutions(false).unwrap();
                reader.set_id(&path).unwrap();
                assert_eq!(
                    reader.metadata().lookup_table.as_ref().unwrap().green[1],
                    0xff00
                );
                reader.set_resolution(1).unwrap();
                assert_eq!(
                    reader.metadata().lookup_table.as_ref().unwrap().red[1],
                    0xff00
                );
                assert_eq!(reader.lookup_table(0).unwrap().unwrap().red[1], 0xff00);

                // Without the OME description these two pages are time points.
                // Explicit flattening must retain this order and use the
                // reduced level's palette for both metadata and pixel lookup.
                reader.close().unwrap();
                overwrite_comment(&path, "generic").unwrap();
                reader.set_id(&path).unwrap();
                reader.flatten_resolutions_into_series().unwrap();
                assert_eq!(
                    reader.metadata().lookup_table.as_ref().unwrap().green[1],
                    0xff00
                );
                reader.set_series(1).unwrap();
                let reduced = reader.metadata();
                assert_eq!(
                    (reduced.size_z, reduced.size_t, reduced.image_count),
                    (1, 2, 2)
                );
                assert_eq!(reduced.lookup_table.as_ref().unwrap().red[1], 0xff00);
                assert_eq!(reader.lookup_table(1).unwrap().unwrap().red[1], 0xff00);
                assert_eq!(reader.open_bytes(1).unwrap(), [1]);
            }
        }
    }

    #[test]
    fn tiff_preserves_series_non_spatial_units_and_matching_aliases() {
        let mut meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            ..Default::default()
        };
        for (key, value) in [
            ("PhysicalSizeX", "2"),
            ("PhysicalSizeXUnit", "pixel"),
            ("PhysicalSizeY", "invalid"),
            ("PhysicalSizeYUnit", "mm"),
            ("physical_size_y", "500"),
            ("physical_size_y_unit", "nm"),
            ("PhysicalSizeZ", "3"),
            ("PhysicalSizeZUnit", "reference frame"),
        ] {
            meta.series_metadata
                .insert(key.into(), MetadataValue::String(value.into()));
        }
        let mut writer = TiffWriter::new().with_auto_ome_xml();
        writer.set_metadata(&meta).unwrap();
        assert_eq!(writer.resolution_um, [None, Some(0.5)]);
        let xml = writer.ome_xml.unwrap();
        assert!(xml.contains(r#"PhysicalSizeX="2" PhysicalSizeXUnit="pixel""#));
        assert!(xml.contains(r#"PhysicalSizeY="0.5" PhysicalSizeYUnit="µm""#));
        assert!(xml.contains(r#"PhysicalSizeZ="3" PhysicalSizeZUnit="reference frame""#));
    }

    #[test]
    fn explicit_ome_modulo_labels_survive_tiff_round_trip() {
        use crate::common::ome_metadata::OmeMetadata;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modulo.ome.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_t: 2,
            image_count: 2,
            modulo_z: Some(crate::metadata::ModuloAnnotation {
                parent_dimension: "Z".into(),
                modulo_type: "angle".into(),
                labels: vec!["single".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ome = OmeMetadata::from_image_metadata(&meta);
        ome.images[0].modulo_z = None;
        ome.images[0].modulo_t = Some(crate::metadata::ModuloAnnotation {
            parent_dimension: "T".into(),
            modulo_type: "phase".into(),
            labels: vec![" a & b ".into(), "c".into()],
            ..Default::default()
        });
        crate::ImageWriter::save_ome_tiff(&path, &meta, &ome, &[vec![1], vec![2]]).unwrap();
        let reader = crate::ImageReader::open(&path).unwrap();
        // OMEXMLServiceImpl.addModuloAlong skips a core modulo whose
        // length() is 1, so the single-label moduloZ is not written.
        assert!(reader.metadata().modulo_z.is_none());
        assert_eq!(
            reader.metadata().modulo_t.as_ref().unwrap().labels,
            [" a & b ", "c"]
        );
    }

    #[test]
    fn tiff_and_ome_calibration_agree_for_series_and_explicit_units() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical.ome.tif");
        let mut meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            ..Default::default()
        };
        meta.series_metadata
            .insert("PhysicalSizeX".into(), MetadataValue::Int(500));
        meta.series_metadata.insert(
            "PhysicalSizeXUnit".into(),
            MetadataValue::String("nm".into()),
        );
        meta.series_metadata
            .insert("physical_size_z".into(), MetadataValue::Float(1.25));
        let mut writer = TiffWriter::new().with_auto_ome_xml();
        for explicit in [true, false] {
            writer.set_metadata(&meta).unwrap();
            if explicit {
                let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(&meta);
                ome.images[0].physical_size_x = Some(250.);
                ome.images[0].physical_size_x_unit = Some("nm".into());
                ome.images[0].physical_size_y = Some(2.);
                ome.images[0].physical_size_y_unit = Some("pixel".into());
                writer.set_ome_metadata(&ome).unwrap();
            }
            writer.set_id(&path).unwrap();
            writer.save_bytes(0, &[7]).unwrap();
            writer.close().unwrap();
            let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
            let ifds = parser.read_ifds().unwrap();
            assert_eq!(
                ifds[0].get_vec_f64(tag::X_RESOLUTION),
                [if explicit { 40_000. } else { 20_000. }]
            );
            assert_eq!(ifds[0].get_vec_f64(tag::Y_RESOLUTION), [0.]);
            let xml = ifds[0].get_str(tag::IMAGE_DESCRIPTION).unwrap();
            assert!(xml.contains(r#"PhysicalSizeZ="1.25""#));
            if explicit {
                assert!(xml.contains(r#"PhysicalSizeX="250" PhysicalSizeXUnit="nm""#));
                assert!(xml.contains(r#"PhysicalSizeY="2" PhysicalSizeYUnit="pixel""#));
            } else {
                assert!(xml.contains(r#"PhysicalSizeX="0.5""#));
            }
        }
    }

    #[test]
    fn nanometre_calibration_tracks_actual_pyramid_dimensions() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.ome.tif");
        let mut meta = ImageMetadata {
            size_x: 4,
            size_y: 3,
            ..Default::default()
        };
        meta.series_metadata
            .insert("PhysicalSizeX".into(), MetadataValue::Float(0.001));
        meta.series_metadata
            .insert("PhysicalSizeY".into(), MetadataValue::Float(0.5));
        let mut writer = PyramidOmeTiffWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1; 12]).unwrap();
        writer.add_resolution_level(vec![vec![2; 4]]);
        writer.close().unwrap();
        let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
        let ifds = parser.read_ifds().unwrap();
        assert_eq!(ifds[0].get_vec_f64(tag::X_RESOLUTION), [10_000_000.]);
        assert_eq!(ifds[0].get_vec_f64(tag::Y_RESOLUTION), [20_000.]);
        let sub = ifds[0].get_u32(tag::SUB_IFD).unwrap();
        let (reduced, _) = parser.read_ifd(sub.into()).unwrap();
        assert_eq!(reduced.get_vec_f64(tag::X_RESOLUTION), [5_000_000.]);
        assert_eq!(reduced.get_vec_f64(tag::Y_RESOLUTION), [13_333.333]);
    }

    #[test]
    fn changing_compression_keeps_prior_strip_tags() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.tif");
        let meta = ImageMetadata {
            size_x: 3,
            size_y: 1,
            size_z: 2,
            image_count: 2,
            ..Default::default()
        };
        let mut writer = TiffWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1, 2, 3]).unwrap();
        writer = writer.with_compression(WriteCompression::Deflate);
        writer.save_bytes(1, &[4, 5, 6]).unwrap();
        writer.close().unwrap();
        let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
        let ifds = parser.read_ifds().unwrap();
        assert_eq!(ifds[0].get_u16(tag::COMPRESSION), Some(1));
        assert_eq!(ifds[1].get_u16(tag::COMPRESSION), Some(8));
    }

    #[test]
    fn inline_descriptions_and_rebinding_preserve_pending_tiff_planes() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.tif");
        let other = dir.path().join("other.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 3,
            image_count: 3,
            ..Default::default()
        };
        for comment in ["", "abc", "abcd"] {
            let mut plain = TiffWriter::new().with_ome_xml(comment.into());
            let mut pyramid = PyramidOmeTiffWriter::new().with_ome_xml(comment.into());
            for writer in [&mut plain as &mut dyn FormatWriter, &mut pyramid] {
                writer.set_metadata(&meta).unwrap();
                writer.set_id(&path).unwrap();
                writer.save_bytes(0, &[17]).unwrap();
                writer.set_id(&path).unwrap();
                assert!(writer.set_id(&other).is_err());
                assert!(writer.set_metadata(&meta).is_err());
                assert!(!other.exists());
                assert!(writer.close().is_err());
                writer.save_bytes(1, &[31]).unwrap();
                writer.save_bytes(2, &[47]).unwrap();
                writer.close().unwrap();
                assert_eq!(read_first_comment(&path).unwrap().as_deref(), Some(comment));
                let bytes = std::fs::read(&path).unwrap();
                let mut parser = TiffParser::new(std::io::Cursor::new(&bytes)).unwrap();
                let ifds = parser.read_ifds().unwrap();
                assert_eq!(ifds.len(), 3);
                for (ifd, expected) in ifds.iter().zip([17, 31, 47]) {
                    let offset = ifd.get_u32(tag::STRIP_OFFSETS).unwrap() as usize;
                    assert_eq!(bytes[offset], expected);
                }
            }
        }
    }

    #[test]
    fn tiff_rejects_unrepresentable_samples_and_plane_lengths_before_xml() {
        let mut meta = ImageMetadata {
            size_x: 1 << 31,
            size_y: 1 << 31,
            size_c: 4,
            is_rgb: true,
            is_interleaved: true,
            ..Default::default()
        };
        assert!(expected_plane_len_for_dims(&meta, meta.size_x, meta.size_y).is_err());
        for width in [1 << 31, 1] {
            if width == 1 {
                meta.size_x = 1;
                meta.size_y = 1;
                meta.size_c = 65536;
            }
            assert!(TiffWriter::new()
                .with_auto_ome_xml()
                .set_metadata(&meta)
                .is_err());
            assert!(PyramidOmeTiffWriter::new().set_metadata(&meta).is_err());
        }
    }

    #[test]
    fn big_endian_strips_swap_before_compression_across_blocks() {
        use crate::common::reader::FormatReader;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("samples.ome.tif");
        let meta = ImageMetadata {
            size_x: 32771,
            size_y: 1,
            pixel_type: PixelType::Uint16,
            bits_per_pixel: 16,
            is_little_endian: false,
            ..Default::default()
        };
        let input: Vec<u8> = (0..32771u16).flat_map(u16::to_be_bytes).collect();
        let expected: Vec<u8> = (0..32771u16).flat_map(u16::to_le_bytes).collect();
        for compression in [
            WriteCompression::None,
            WriteCompression::Deflate,
            WriteCompression::Lzw,
        ] {
            let mut writer = TiffWriter::new()
                .with_auto_ome_xml()
                .with_compression(compression);
            writer.set_metadata(&meta).unwrap();
            if compression == WriteCompression::Deflate {
                writer.set_ome_metadata(&Default::default()).unwrap();
            }
            writer.set_id(&path).unwrap();
            writer.save_bytes(0, &input).unwrap();
            writer.close().unwrap();
            assert!(read_first_comment(&path)
                .unwrap()
                .unwrap()
                .contains(r#"BigEndian="false""#));
            let mut reader = crate::tiff::TiffReader::new();
            reader.set_id(&path).unwrap();
            assert!(reader.metadata().is_little_endian);
            assert_eq!(reader.open_bytes(0).unwrap(), expected);
        }
    }

    #[test]
    fn gray_alpha_bits_fit_inline_in_regular_and_pyramid_ifds() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alpha.ome.tif");
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            pixel_type: PixelType::Uint16,
            bits_per_pixel: 16,
            is_little_endian: false,
            size_c: 2,
            is_rgb: true,
            is_interleaved: true,
            ..Default::default()
        };
        let pixels = [1, 2, 3, 4, 5, 6, 7, 8];
        for pyramid in [false, true] {
            if pyramid {
                let mut writer = PyramidOmeTiffWriter::new();
                writer.set_metadata(&meta).unwrap();
                writer.set_id(&path).unwrap();
                writer.save_bytes(0, &pixels).unwrap();
                writer.add_resolution_level(vec![pixels[..4].to_vec()]);
                writer.close().unwrap();
            } else {
                let mut writer = TiffWriter::new().with_auto_ome_xml();
                writer.set_metadata(&meta).unwrap();
                writer.set_id(&path).unwrap();
                writer.save_bytes(0, &pixels).unwrap();
                writer.close().unwrap();
            }
            let bytes = std::fs::read(&path).unwrap();
            let mut parser = TiffParser::new(std::io::Cursor::new(&bytes)).unwrap();
            let mut ifds = parser.read_ifds().unwrap();
            assert!(ifds[0]
                .get_str(tag::IMAGE_DESCRIPTION)
                .unwrap()
                .contains(r#"BigEndian="false""#));
            if pyramid {
                let sub = ifds[0].get_u32(tag::SUB_IFD).unwrap();
                ifds.push(parser.read_ifd(sub.into()).unwrap().0);
            }
            for ifd in &ifds {
                assert_eq!(ifd.get_vec_u16(tag::BITS_PER_SAMPLE), [16, 16]);
                assert_eq!(ifd.get_u16(tag::PHOTOMETRIC_INTERPRETATION), Some(1));
                assert_eq!(ifd.get_u16(tag::EXTRA_SAMPLES), Some(2));
                let start = ifd.get_u32(tag::STRIP_OFFSETS).unwrap() as usize;
                assert_eq!(&bytes[start..start + 4], &[2, 1, 4, 3]);
            }
        }
    }

    #[test]
    fn pyramid_buffers_only_pending_output_and_retains_planes_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.ome.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 2,
            image_count: 2,
            pixel_type: PixelType::Uint8,
            ..Default::default()
        };
        let mut writer = PyramidOmeTiffWriter::new();
        writer.set_metadata(&meta).unwrap();
        assert!(writer.save_bytes(0, &[1]).is_err());
        assert!(writer.levels.is_empty());
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1]).unwrap();
        assert!(writer.close().is_err());
        assert_eq!(writer.levels[0][0], [1]);
        writer.save_bytes(1, &[2]).unwrap();
        writer.close().unwrap();
        assert!(writer.levels.is_empty());
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[8..10], &[1, 2]);
    }

    #[test]
    fn multisample_tags_cover_each_sample_in_regular_and_pyramid_ifds() {
        use crate::tiff::{ifd::tag, parser::TiffParser};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multisample.ome.tif");
        for (samples, pixel_type, sf) in [
            (2, PixelType::Int16, 2),
            (4, PixelType::Float32, 3),
            (6, PixelType::Int8, 2),
        ] {
            let meta = ImageMetadata {
                size_x: 2,
                size_y: 1,
                size_c: samples,
                is_rgb: true,
                is_interleaved: true,
                pixel_type,
                bits_per_pixel: bits_per_sample_value(pixel_type),
                ..Default::default()
            };
            let pixels = vec![0; expected_plane_len(&meta).unwrap()];
            for pyramid in [false, true] {
                if pyramid {
                    let mut writer = PyramidOmeTiffWriter::new();
                    writer.set_metadata(&meta).unwrap();
                    writer.set_id(&path).unwrap();
                    writer.save_bytes(0, &pixels).unwrap();
                    writer.add_resolution_level(vec![pixels[..pixels.len() / 2].to_vec()]);
                    writer.close().unwrap();
                } else {
                    let mut writer = TiffWriter::new().with_auto_ome_xml();
                    writer.set_metadata(&meta).unwrap();
                    writer.set_id(&path).unwrap();
                    writer.save_bytes(0, &pixels).unwrap();
                    writer.close().unwrap();
                }
                let mut parser = TiffParser::new(File::open(&path).unwrap()).unwrap();
                let mut ifds = parser.read_ifds().unwrap();
                if pyramid {
                    let sub = ifds[0].get_u32(tag::SUB_IFD).unwrap();
                    ifds.push(parser.read_ifd(sub.into()).unwrap().0);
                }
                for ifd in &ifds {
                    assert_eq!(
                        ifd.get_vec_u16(tag::BITS_PER_SAMPLE),
                        vec![bits_per_sample_value(pixel_type); samples as usize]
                    );
                    assert_eq!(
                        ifd.get_vec_u16(tag::SAMPLE_FORMAT),
                        vec![sf; samples as usize]
                    );
                    let extras = if samples == 2 {
                        vec![2]
                    } else {
                        vec![0; samples as usize - 3]
                    };
                    assert_eq!(ifd.get_vec_u16(tag::EXTRA_SAMPLES), extras);
                }
            }
        }
    }

    #[test]
    fn generated_ome_xml_tracks_reused_writer_dimensions() {
        let mut plain = TiffWriter::new().with_auto_ome_xml();
        let mut pyramid = PyramidOmeTiffWriter::new();
        let mut supplied = TiffWriter::new().with_ome_xml("explicit".into());
        for width in [4, 9] {
            let meta = ImageMetadata {
                size_x: width,
                size_y: 1,
                pixel_type: PixelType::Uint8,
                ..Default::default()
            };
            plain.set_metadata(&meta).unwrap();
            pyramid.set_metadata(&meta).unwrap();
            supplied.set_metadata(&meta).unwrap();
            for xml in [&plain.ome_xml, &pyramid.ome_xml] {
                assert!(xml
                    .as_ref()
                    .unwrap()
                    .contains(&format!(r#"SizeX="{width}""#)));
            }
            assert_eq!(supplied.ome_xml.as_deref(), Some("explicit"));
        }
    }

    fn write_basic_tiff(path: &Path, comment: &str) {
        let mut meta = ImageMetadata::default();
        meta.size_x = 4;
        meta.size_y = 4;
        meta.size_c = 1;
        meta.size_z = 1;
        meta.size_t = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        let mut w = TiffWriter::new().with_ome_xml(comment.to_string());
        w.set_metadata(&meta).unwrap();
        w.set_id(path).unwrap();
        w.save_bytes(0, &[0u8; 16]).unwrap();
        w.close().unwrap();
    }

    #[test]
    fn overwrite_comment_shorter_in_place() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bfrs_overwrite_short_{}.tif", std::process::id()));
        write_basic_tiff(&path, "ORIGINAL-LONG-COMMENT-STRING-HERE");
        let before = std::fs::metadata(&path).unwrap().len();

        overwrite_comment(&path, "short").unwrap();
        let got = read_first_comment(&path).unwrap();
        assert_eq!(got.as_deref(), Some("short"));

        // shorter string must NOT grow the file (overwritten in place)
        let after = std::fs::metadata(&path).unwrap().len();
        assert_eq!(before, after, "shorter comment should overwrite in place");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn overwrite_comment_longer_appends() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bfrs_overwrite_long_{}.tif", std::process::id()));
        write_basic_tiff(&path, "short");
        let before = std::fs::metadata(&path).unwrap().len();

        let long = "A-MUCH-LONGER-REPLACEMENT-COMMENT-THAT-WILL-NOT-FIT-IN-PLACE-".repeat(4);
        overwrite_comment(&path, &long).unwrap();
        let got = read_first_comment(&path).unwrap();
        assert_eq!(got.as_deref(), Some(long.as_str()));

        // longer string must grow the file (appended at EOF, entry repointed)
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(
            after > before,
            "longer comment should append at EOF (before={before}, after={after})"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn wider_replacement_elements_preserve_following_ifd_and_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replace.tif");
        for count in [4u32, 6] {
            let mut data = b"II*\0\x08\0\0\0\x02\0".to_vec();
            data.extend(65000u16.to_le_bytes());
            data.extend(1u16.to_le_bytes()); // BYTE
            data.extend(count.to_le_bytes());
            data.extend(38u32.to_le_bytes()); // inline bytes or external offset
            data.extend(65001u16.to_le_bytes());
            data.extend(4u16.to_le_bytes()); // LONG
            data.extend(1u32.to_le_bytes());
            data.extend(1234u32.to_le_bytes());
            data.extend(0u32.to_le_bytes());
            data.extend(b"abcdefKEEP!");
            std::fs::write(&path, &data).unwrap();
            overwrite_ifd_value(&path, 0, 65000, TiffSaverValue::Long(vec![12, 34])).unwrap();
            let after = std::fs::read(&path).unwrap();
            assert_eq!(after[22..38], data[22..38]);
            assert_eq!(after[44..49], data[44..49]);
            let offset = u32::from_le_bytes(after[18..22].try_into().unwrap()) as usize;
            assert_eq!(offset, 50);
            assert_eq!(&after[offset..], &[12, 0, 0, 0, 34, 0, 0, 0]);
        }
    }

    #[test]
    fn overwrite_value_general_roundtrip() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("bfrs_overwrite_general_{}.tif", std::process::id()));
        write_basic_tiff(&path, "x");
        overwrite_ifd_value(&path, 0, 270, TiffSaverValue::Ascii("hello world".into())).unwrap();
        assert_eq!(
            read_first_comment(&path).unwrap().as_deref(),
            Some("hello world")
        );
        let _ = std::fs::remove_file(&path);
    }
}
