use super::pixel_type::PixelType;
use std::collections::HashMap;

/// Controls how much metadata is parsed during `set_id` for readers that
/// explicitly implement metadata-level handling.
///
/// This mirrors Java Bio-Formats' `MetadataLevel` API shape, but unsupported
/// readers ignore it and parse their normal metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetadataLevel {
    /// Minimum metadata: dimensions, pixel type, plane count. Fastest.
    Minimal,
    /// All metadata except overlay/ROI data.
    NoOverlays,
    /// Full metadata parsing including ROIs, annotations, etc.
    #[default]
    All,
}

/// Configurable metadata parsing options.
///
/// These options are best-effort: a reader must opt in by overriding
/// `FormatReader::set_metadata_options`.
#[derive(Debug, Clone, Default)]
pub struct MetadataOptions {
    /// Controls the depth of metadata parsing.
    pub level: MetadataLevel,
    /// Whether to populate original/proprietary metadata in `series_metadata`.
    pub original_metadata: bool,
}

/// Modulo annotation — encodes sub-dimensions within Z, C, or T.
///
/// Used for 6D+ imaging: e.g., a FLIM acquisition might store lifetime bins
/// as sub-channels within C, or a spectral scan might have wavelength steps.
///
/// Equivalent to Java Bio-Formats' `Modulo` class.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ModuloAnnotation {
    /// Which parent dimension this modulo subdivides: "Z", "C", or "T".
    pub parent_dimension: String,
    /// Type of sub-dimension: "lifetime", "lambda", "angle", "phase", "tile", or custom.
    pub modulo_type: String,
    /// Java `Modulo.typeDescription` (null by default; readers such as SDT
    /// set "TCSPC"). Written as the OME `TypeDescription` attribute.
    #[serde(default)]
    pub type_description: Option<String>,
    /// Start value of the sub-dimension range.
    pub start: f64,
    /// Step size between consecutive sub-dimension values.
    pub step: f64,
    /// End value of the sub-dimension range.
    pub end: f64,
    /// Unit of the sub-dimension values (e.g., "nm", "ps", "degree").
    pub unit: String,
    /// Optional labels for each sub-dimension position.
    pub labels: Vec<String>,
}

impl ModuloAnnotation {
    /// Java `Modulo.length()`: the label count, else the start/step/end span
    /// (never less than 1). An empty `labels` stands for Java's null array.
    pub fn length(&self) -> usize {
        if !self.labels.is_empty() {
            return self.labels.len();
        }
        let len = (((self.end - self.start) / self.step).round_ties_even() as i32).wrapping_add(1);
        if len < 1 {
            1
        } else {
            len as usize
        }
    }
}

/// Dimension ordering of the image planes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum DimensionOrder {
    XYCTZ,
    #[default]
    XYCZT,
    XYTCZ,
    XYTZC,
    XYZCT,
    XYZTC,
}

/// A typed metadata value.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum MetadataValue {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Bytes(Vec<u8>),
}

impl std::fmt::Display for MetadataValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetadataValue::String(s) => write!(f, "{}", s),
            MetadataValue::Int(i) => write!(f, "{}", i),
            MetadataValue::Float(v) => write!(f, "{}", v),
            MetadataValue::Bool(b) => write!(f, "{}", b),
            MetadataValue::Bytes(b) => write!(f, "<{} bytes>", b.len()),
        }
    }
}

/// Optional indexed colour lookup table.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LookupTable {
    pub red: Vec<u16>,
    pub green: Vec<u16>,
    pub blue: Vec<u16>,
}

/// Core metadata for one image series.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImageMetadata {
    pub size_x: u32,
    pub size_y: u32,
    pub size_z: u32,
    pub size_c: u32,
    pub size_t: u32,
    pub pixel_type: PixelType,
    pub bits_per_pixel: u16,
    pub image_count: u32,
    pub dimension_order: DimensionOrder,
    pub is_rgb: bool,
    pub is_interleaved: bool,
    pub is_indexed: bool,
    pub is_little_endian: bool,
    pub resolution_count: u32,
    /// True if this series is a low-resolution thumbnail/preview rather than a
    /// full-resolution image. Mirrors Bio-Formats `CoreMetadata.thumbnail`
    /// (exposed via [`crate::common::reader::FormatReader::is_thumbnail_series`]).
    /// Set e.g. by the Imaris reader on collapsed sub-resolution series.
    pub thumbnail: bool,
    /// True if the lookup table (if any) is a false-colour mapping rather than
    /// the image's real colours. Mirrors Bio-Formats `CoreMetadata.falseColor`
    /// (exposed via `IFormatReader.isFalseColor()`), which defaults to true;
    /// readers with real-colour palettes set it false. `ChannelFiller` expands
    /// indexed data only when this is false (or filling is forced).
    #[serde(default = "default_false_color")]
    pub false_color: bool,
    pub series_metadata: HashMap<String, MetadataValue>,
    pub lookup_table: Option<LookupTable>,
    /// Modulo annotation for Z dimension (sub-dimensions within Z).
    pub modulo_z: Option<ModuloAnnotation>,
    /// Modulo annotation for C dimension (sub-dimensions within C).
    pub modulo_c: Option<ModuloAnnotation>,
    /// Modulo annotation for T dimension (sub-dimensions within T).
    pub modulo_t: Option<ModuloAnnotation>,
}

/// Java `CoreMetadata.falseColor` defaults to true.
fn default_false_color() -> bool {
    true
}

impl Default for ImageMetadata {
    fn default() -> Self {
        ImageMetadata {
            size_x: 0,
            size_y: 0,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 1,
            dimension_order: DimensionOrder::XYCZT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: HashMap::new(),
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        }
    }
}

/// FormatTools.getScaledPhysicalSize. The unit stays with the original axis.
pub fn scaled_physical_size(original: Option<f64>, scale: f64) -> Option<f64> {
    original.map(|v| v * scale)
}

pub fn scaled_physical_size_by_pixel_count(
    original: Option<f64>,
    start: u32,
    end: u32,
) -> Option<f64> {
    if end == 0 {
        return None;
    }
    scaled_physical_size(original, f64::from(start) / f64::from(end))
}

#[test]
fn scaled_physical_sizes_follow_format_tools() {
    for (original, scale, expected) in [
        (None, 1., None),
        (Some(2.), 1., Some(2.)),
        (Some(2.), 0.5, Some(1.)),
        (Some(3.), 0.25, Some(0.75)),
        (Some(0.3), 2., Some(0.6)),
    ] {
        assert_eq!(scaled_physical_size(original, scale), expected);
    }
    for (original, start, end, expected) in [
        (None, 1, 1, None),
        (Some(1.), 1024, 0, None),
        (Some(1.), 0, 1, Some(0.)),
        (Some(2.), 500, 500, Some(2.)),
        (Some(2.), 1024, 512, Some(4.)),
        (Some(1.75), 2048, 512, Some(7.)),
        (Some(0.6), 1000, 2000, Some(0.3)),
    ] {
        assert_eq!(
            scaled_physical_size_by_pixel_count(original, start, end),
            expected
        );
    }
}
