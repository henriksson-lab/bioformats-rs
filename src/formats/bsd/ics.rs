//! ICS (Image Cytometry Standard) reader and writer.
//!
//! Supports ICS version 1.0 (`.ics` + `.ids` pair) and 2.0 (single `.ics` file).
//! Handles gzip-compressed data and all standard pixel types.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::writer::FormatWriter;

// ---- header parsing ---------------------------------------------------------

#[derive(Debug, Default)]
struct IcsHeader {
    version: f32,
    filename: Option<PathBuf>,
    /// Axis names (e.g. ["bits","x","y","z","t"])
    order: Vec<String>,
    /// Axis sizes in the same order as `order`
    sizes: Vec<u32>,
    significant_bits: u8,
    format: String,      // "real" or "integer"
    sign: String,        // "signed" or "unsigned"
    byte_order: Vec<u8>, // e.g. [1,2,3,4]
    gzip_compressed: bool,
    /// Byte offset of pixel data in the data file
    data_offset: u64,
    /// SVI Huygens files are stored Y-inverted (history software contains "SVI").
    invert_y: bool,
    /// Image name (from the `filename` header token, basename only).
    image_name: Option<String>,
    /// Per-axis physical scales (from `parameter scale`), aligned with `scale_axes`.
    scales: Vec<f64>,
    /// Axis labels (from `parameter labels`), aligned with `scales`.
    scale_axes: Vec<String>,
    /// Per-axis units (from `parameter units`), aligned with `scales`.
    scale_units: Vec<String>,
    /// Per-timepoint timestamps in seconds (from `parameter t`).
    timestamps: Vec<Option<f64>>,
    /// Channel names (from `parameter ch`).
    channel_names: Vec<Option<String>>,
    /// Gray Institute lifetime-data marker from `history type`.
    lifetime: bool,
    /// Gray Institute lifetime dimension labels from `history labels`.
    lifetime_labels: Option<String>,
    /// Emission wavelengths (from `sensor s_params LambdaEm`).
    em_waves: Vec<f64>,
    /// Excitation wavelengths (from `sensor s_params LambdaEx`).
    ex_waves: Vec<f64>,
    extra: HashMap<String, String>,
}

impl IcsHeader {
    fn parse(path: &Path) -> Result<IcsHeader> {
        let f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut reader = BufReader::new(f);
        let mut hdr = IcsHeader::default();

        let mut data_offset = 0u64;

        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).map_err(BioFormatsError::Io)?;
            if n == 0 {
                break;
            }

            let line = line.trim_end_matches(['\r', '\n']);
            if line.eq_ignore_ascii_case("end") {
                // For ICS2, data immediately follows
                data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
                break;
            }

            let tokens = tokenize_ics_line(line);
            if tokens.is_empty() {
                continue;
            }

            match tokens[0].to_ascii_lowercase().as_str() {
                "ics_version" if tokens.len() >= 2 => {
                    hdr.version = parse_ics_scalar(&tokens[1], "ics_version")?;
                }
                "filename" if tokens.len() >= 2 => {
                    let joined = tokens[1..].join(" ");
                    // Image name is the basename (Java strips path separators).
                    let base = joined
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&joined)
                        .to_string();
                    hdr.image_name = Some(base);
                    hdr.filename = Some(PathBuf::from(joined));
                }
                "parameter" if tokens.len() >= 2 => match tokens[1].to_ascii_lowercase().as_str() {
                    "scale" => {
                        hdr.scales = tokens[2..]
                            .iter()
                            .map(|s| s.parse::<f64>().unwrap_or(f64::NAN))
                            .collect();
                    }
                    "labels" => {
                        hdr.scale_axes =
                            tokens[2..].iter().map(|s| s.to_ascii_lowercase()).collect();
                    }
                    "units" => {
                        hdr.scale_units =
                            tokens[2..].iter().map(|s| s.to_ascii_lowercase()).collect();
                    }
                    "t" => {
                        hdr.timestamps = parse_ics_optional_doubles(&tokens[2..]);
                    }
                    "ch" => {
                        let value = tokens[2..].join(" ");
                        hdr.channel_names = value
                            .split(' ')
                            .map(|name| Some(name.trim().to_string()))
                            .collect();
                    }
                    _ => {
                        hdr.extra
                            .insert(format!("history\t{}", tokens[1]), tokens[2..].join(" "));
                    }
                },
                "sensor" if tokens.len() >= 4 && tokens[1].eq_ignore_ascii_case("s_params") => {
                    hdr.extra.insert(
                        format!("sensor\ts_params\t{}", tokens[2]),
                        tokens[3..].join(" "),
                    );
                    match tokens[2].as_str() {
                        "LambdaEm" => {
                            hdr.em_waves = tokens[3..]
                                .iter()
                                .filter_map(|s| s.parse::<f64>().ok())
                                .collect();
                        }
                        "LambdaEx" => {
                            hdr.ex_waves = tokens[3..]
                                .iter()
                                .filter_map(|s| s.parse::<f64>().ok())
                                .collect();
                        }
                        _ => {}
                    }
                }
                "history" if tokens.len() >= 3 => match tokens[1].to_ascii_lowercase().as_str() {
                    "software" => {
                        if tokens[2..].join(" ").contains("SVI") {
                            hdr.invert_y = true;
                        }
                    }
                    "type" => {
                        let value = tokens[2..].join(" ");
                        if value.eq_ignore_ascii_case("lifetime") {
                            hdr.lifetime = true;
                        }
                        hdr.extra.insert("history\ttype".into(), value);
                    }
                    "labels" => {
                        let value = tokens[2..].join(" ");
                        hdr.lifetime_labels = Some(value.clone());
                        hdr.extra.insert("history\tlabels".into(), value);
                    }
                    _ => {}
                },
                "layout" if tokens.len() >= 3 => match tokens[1].to_ascii_lowercase().as_str() {
                    "order" => {
                        hdr.order = tokens[2..].iter().map(|s| s.to_ascii_lowercase()).collect();
                    }
                    "sizes" => {
                        hdr.sizes = parse_ics_list(&tokens[2..], "layout sizes")?;
                    }
                    "significant_bits" | "significant bits" if tokens.len() >= 3 => {
                        hdr.significant_bits =
                            parse_ics_scalar(&tokens[2], "layout significant_bits")?;
                    }
                    _ => {}
                },
                "representation" if tokens.len() >= 3 => {
                    match tokens[1].to_ascii_lowercase().as_str() {
                        "format" => hdr.format = tokens[2].to_ascii_lowercase(),
                        "sign" => hdr.sign = tokens[2].to_ascii_lowercase(),
                        "byte_order" | "byteorder" => {
                            hdr.byte_order =
                                parse_ics_list(&tokens[2..], "representation byte_order")?;
                        }
                        "compression" if tokens.len() >= 3 => {
                            hdr.gzip_compressed =
                                tokens[2].contains("gzip") || tokens[2].contains("gz");
                        }
                        _ => {}
                    }
                }
                _ => {
                    // Store all other metadata as key-value
                    if tokens.len() >= 3 {
                        let key = format!("{}\t{}", tokens[0], tokens[1]);
                        let val = tokens[2..].join(" ");
                        hdr.extra.insert(key, val);
                    }
                }
            }
        }

        hdr.data_offset = data_offset;
        Ok(hdr)
    }
}

fn parse_ics_scalar<T>(value: &str, field: &str) -> Result<T>
where
    T: std::str::FromStr,
{
    value.parse().map_err(|_| {
        BioFormatsError::Format(format!("ICS invalid numeric value for {field}: {value}"))
    })
}

fn parse_ics_list<T>(values: &[String], field: &str) -> Result<Vec<T>>
where
    T: std::str::FromStr,
{
    values
        .iter()
        .map(|value| parse_ics_scalar(value.as_str(), field))
        .collect()
}

fn parse_ics_optional_doubles(values: &[String]) -> Vec<Option<f64>> {
    values
        .iter()
        .map(|value| value.parse::<f64>().ok())
        .collect()
}

fn tokenize_ics_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut within_quotes = false;

    for c in line.chars() {
        if (c.is_whitespace() || c == '\x04') && !within_quotes {
            if !token.is_empty() {
                tokens.push(std::mem::take(&mut token));
            }
        } else {
            if c == '"' {
                within_quotes = !within_quotes;
            }
            token.push(c);
        }
    }

    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

/// Port of MetadataTools.makeSaneDimensionOrder: ensure all of X,Y,Z,C,T are
/// present (appending any missing in canonical order), then map to the enum.
fn make_sane_dimension_order(order: &str) -> DimensionOrder {
    let mut s: String = order.to_uppercase();
    for c in ['X', 'Y', 'Z', 'C', 'T'] {
        if !s.contains(c) {
            s.push(c);
        }
    }
    // Drop the leading XY (always present) and inspect the trailing ZCT order.
    let tail: String = s.chars().filter(|c| matches!(c, 'Z' | 'C' | 'T')).collect();
    match tail.as_str() {
        "CTZ" => DimensionOrder::XYCTZ,
        "CZT" => DimensionOrder::XYCZT,
        "TCZ" => DimensionOrder::XYTCZ,
        "TZC" => DimensionOrder::XYTZC,
        "ZCT" => DimensionOrder::XYZCT,
        "ZTC" => DimensionOrder::XYZTC,
        _ => DimensionOrder::XYCZT,
    }
}

fn pixel_type_from_ics(storage_bits: u8, format: &str, sign: &str) -> Result<PixelType> {
    let unsupported = || {
        BioFormatsError::UnsupportedFormat(format!(
            "ICS unsupported {storage_bits}-bit {format} samples"
        ))
    };
    match (storage_bits, format, sign) {
        (32, "real", _) => Ok(PixelType::Float32),
        (64, "real", _) => Ok(PixelType::Float64),
        (_, "real" | "complex", _) => Err(unsupported()),
        (1, _, _) => Ok(PixelType::Bit),
        (8, _, "signed") => Ok(PixelType::Int8),
        (8, _, _) => Ok(PixelType::Uint8),
        (16, _, "signed") => Ok(PixelType::Int16),
        (16, _, _) => Ok(PixelType::Uint16),
        (32, _, "signed") => Ok(PixelType::Int32),
        (32, _, _) => Ok(PixelType::Uint32),
        _ => Err(unsupported()),
    }
}

fn build_metadata(hdr: &IcsHeader) -> Result<ImageMetadata> {
    // ICS axis order: the first axis is usually "bits" (samples per pixel).
    // The remaining axes are spatial/temporal dimensions.
    let axes = &hdr.order;
    let sizes = &hdr.sizes;
    if axes.len() != sizes.len() {
        return Err(BioFormatsError::Format(
            "ICS: order and sizes length mismatch".into(),
        ));
    }

    // Port of ICSReader.java core-metadata construction.
    // sizes default to 0 (matching Java's m.sizeX==0 sentinel used by storedRGB).
    let mut size_x = 0u32;
    let mut size_y = 0u32;
    let mut size_z = 0u32;
    let mut size_c = 0u32;
    let mut size_t = 0u32;

    // dimensionOrder begins as "XY" and gains Z/T/C in axis order (first occurrence).
    let mut dim_order = String::from("XY");
    let mut bits_per_pixel = 0u32;
    // storedRGB: channel axis appears before the X axis.
    let mut stored_rgb = false;
    let mut is_rgb = false;

    for (axis, &sz) in axes.iter().zip(sizes.iter()) {
        match axis.as_str() {
            "bits" => {
                if sz > 64 {
                    return Err(BioFormatsError::UnsupportedFormat(format!(
                        "ICS sample width {sz}"
                    )));
                }
                bits_per_pixel = sz;
                while bits_per_pixel % 8 != 0 {
                    bits_per_pixel += 1;
                }
                if bits_per_pixel == 24 || bits_per_pixel == 48 {
                    bits_per_pixel /= 3;
                }
            }
            "x" | "width" => size_x = sz,
            "y" | "height" => size_y = sz,
            "z" | "depth" => {
                size_z = sz;
                if !dim_order.contains('Z') {
                    dim_order.push('Z');
                }
            }
            "t" | "time" => {
                if size_t == 0 {
                    size_t = sz;
                } else {
                    size_t = size_t.checked_mul(sz).ok_or_else(|| {
                        BioFormatsError::InvalidData("ICS T axis overflow".into())
                    })?;
                }
                if !dim_order.contains('T') {
                    dim_order.push('T');
                }
            }
            // Any other axis (c, ch, channel, p, f, ...) is treated as a channel axis.
            _ => {
                if size_c == 0 {
                    size_c = sz;
                } else {
                    size_c = size_c.checked_mul(sz).ok_or_else(|| {
                        BioFormatsError::InvalidData("ICS channel count overflow".into())
                    })?;
                }
                // storedRGB / rgb depend on whether channel axis preceded X.
                stored_rgb = size_x == 0;
                is_rgb = size_x == 0 && size_c <= 4 && size_c > 1;
                if !dim_order.contains('C') {
                    dim_order.push('C');
                }
            }
        }
    }

    // Java ICSReader treats stored RGB as separate channel planes when each
    // stored channel has an emission wavelength annotation.
    if is_rgb && hdr.em_waves.len() == size_c as usize {
        is_rgb = false;
        stored_rgb = true;
    }

    let mut dimension_order = make_sane_dimension_order(&dim_order);

    if size_z == 0 {
        size_z = 1;
    }
    if size_c == 0 {
        size_c = 1;
    }
    if size_t == 0 {
        size_t = 1;
    }

    // Significant bits: prefer rounded bits-per-pixel from the "bits" axis.
    let sig = if bits_per_pixel != 0 {
        bits_per_pixel as u8
    } else if hdr.significant_bits != 0 {
        hdr.significant_bits
    } else {
        8
    };

    let pixel_type = pixel_type_from_ics(sig, &hdr.format, &hdr.sign)?;

    let _ = stored_rgb;

    let mut series_metadata: HashMap<String, MetadataValue> = hdr
        .extra
        .iter()
        .map(|(k, v)| (k.clone(), MetadataValue::String(v.clone())))
        .collect();
    series_metadata.insert(
        "ics_version".into(),
        MetadataValue::Float(hdr.version as f64),
    );

    // Endianness (ICSReader.java):
    //   littleEndian = real ? first==1 : first!=1
    // i.e. for INTEGER ics, first==1 means BIG-endian.
    let real = hdr.format == "real";
    let mut little_endian = true;
    if let Some(&first) = hdr.byte_order.first() {
        little_endian = if real { first == 1 } else { first != 1 };
    }
    // Sub-32-bit pixels: endianness is unconditionally flipped.
    if (sig as u32) < 32 {
        little_endian = !little_endian;
    }

    let mut is_interleaved = is_rgb;
    let mut modulo_c = None;

    // Java ICSReader Gray Institute lifetime hack. This happens after normal
    // core metadata is populated and before imageCount is finalized.
    if hdr.lifetime {
        if let Some(labels) = hdr.lifetime_labels.as_deref() {
            if labels.eq_ignore_ascii_case("t x y") {
                let bin_count = size_x;
                size_x = size_y;
                size_y = size_z;
                size_z = 1;
                size_c = bin_count;
                dimension_order = DimensionOrder::XYCZT;
                is_interleaved = true;
                modulo_c = Some(crate::common::metadata::ModuloAnnotation {
                    parent_dimension: "C".into(),
                    modulo_type: "lifetime".into(),
                    start: 0.0,
                    step: 1.0,
                    end: bin_count.saturating_sub(1) as f64,
                    unit: String::new(),
                    labels: Vec::new(),
                });
            } else if labels.eq_ignore_ascii_case("x y t") {
                let bin_count = size_z;
                size_z = 1;
                size_c = bin_count;
                dimension_order = DimensionOrder::XYCZT;
                modulo_c = Some(crate::common::metadata::ModuloAnnotation {
                    parent_dimension: "C".into(),
                    modulo_type: "lifetime".into(),
                    start: 0.0,
                    step: 1.0,
                    end: bin_count.saturating_sub(1) as f64,
                    unit: String::new(),
                    labels: Vec::new(),
                });
            }
        }
    }

    // imageCount = sizeZ * sizeT, times sizeC only when not RGB.
    if size_x == 0 || size_y == 0 {
        return Err(BioFormatsError::InvalidData(
            "ICS requires non-zero X and Y sizes".into(),
        ));
    }
    let image_count = size_z
        .checked_mul(size_t)
        .and_then(|n| n.checked_mul(if is_rgb { 1 } else { size_c }))
        .ok_or_else(|| BioFormatsError::InvalidData("ICS plane count overflow".into()))?;

    Ok(ImageMetadata {
        size_x,
        size_y,
        size_z,
        size_c,
        size_t,
        pixel_type,
        bits_per_pixel: if hdr.significant_bits > 0 && hdr.significant_bits <= sig {
            hdr.significant_bits.into()
        } else {
            sig.into()
        },
        image_count,
        dimension_order,
        is_rgb,
        is_interleaved,
        is_indexed: false,
        is_little_endian: little_endian,
        resolution_count: 1,
        thumbnail: false,
        series_metadata,
        lookup_table: None,
        modulo_z: None,
        modulo_c,
        modulo_t: None,
    })
}

// ---- reader -----------------------------------------------------------------

/// A single decoded window allows forward reads across planes and repeated
/// small crops without retaining a complete uncompressed stack.
struct GzipWindow {
    decoder: flate2::read::MultiGzDecoder<File>,
    start: usize,
    bytes: Vec<u8>,
}

struct IcsPixels {
    file: File,
    offset: u64,
    length: usize,
    compressed: bool,
    window: Option<GzipWindow>,
}

impl IcsPixels {
    fn read_gzip(&mut self, mut start: usize, mut out: &mut [u8]) -> std::io::Result<()> {
        const WINDOW: usize = 1024 * 1024;
        if self.window.as_ref().is_none_or(|win| start < win.start) {
            self.file.seek(SeekFrom::Start(self.offset))?;
            self.window = Some(GzipWindow {
                decoder: flate2::read::MultiGzDecoder::new(self.file.try_clone()?),
                start: 0,
                bytes: Vec::new(),
            });
        }
        let win = self.window.as_mut().unwrap();
        while !out.is_empty() {
            let end = win.start + win.bytes.len();
            if start >= end {
                let skip = (start - end) as u64;
                if skip > 0
                    && std::io::copy(
                        &mut Read::by_ref(&mut win.decoder).take(skip),
                        &mut std::io::sink(),
                    )? != skip
                {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                win.start = start;
                win.bytes.resize(WINDOW.min(self.length - start), 0);
                win.decoder.read_exact(&mut win.bytes)?;
                if start + win.bytes.len() == self.length {
                    // Verify the gzip checksum when the last window is loaded.
                    let _ = win.decoder.read(&mut [0])?;
                }
            }
            let bytes = &win.bytes[start - win.start..];
            let n = bytes.len().min(out.len());
            out[..n].copy_from_slice(&bytes[..n]);
            start += n;
            out = &mut out[n..];
        }
        Ok(())
    }

    fn read_at(&mut self, start: usize, out: &mut [u8]) -> Result<()> {
        if start
            .checked_add(out.len())
            .is_none_or(|end| end > self.length)
        {
            return Err(BioFormatsError::InvalidData(
                "ICS pixel span exceeds declared image".into(),
            ));
        }
        if self.compressed {
            match self.read_gzip(start, out) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    self.window = None;
                    // Some raw files falsely declare gzip. Only retry as raw
                    // when the entire stored payload fits that layout exactly.
                    if self.file.metadata()?.len().checked_sub(self.offset)
                        != Some(self.length as u64)
                    {
                        return Err(err.into());
                    }
                    self.compressed = false;
                }
            }
        }
        let at = self
            .offset
            .checked_add(start as u64)
            .ok_or_else(|| BioFormatsError::InvalidData("ICS offset overflow".into()))?;
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(out)?;
        Ok(())
    }
}

pub struct IcsReader {
    pixels: Option<IcsPixels>,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    header: Option<IcsHeader>,
}

impl IcsReader {
    pub fn new() -> Self {
        IcsReader {
            pixels: None,
            path: None,
            meta: None,
            header: None,
        }
    }

    fn header_path(path: &Path) -> PathBuf {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("ids") => {
                // Java ICSReader accepts either side of an ICS1 pair. Given
                // .ids, it derives the .ics path by converting D/d to C/c in
                // the extension, preserving the common all-uppercase case.
                let ics_ext = if ext.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    "ICS"
                } else {
                    "ics"
                };
                path.with_extension(ics_ext)
            }
            _ => path.to_path_buf(),
        }
    }

    fn data_path(ics_path: &Path, hdr: &IcsHeader) -> Result<PathBuf> {
        if hdr.version < 2.0 {
            // ICS1: the companion .ids lives next to the .ics on disk with the
            // same stem (Bio-Formats derives it from the actual file path, not
            // from the `filename` recorded inside the header). Match the .ics
            // extension case so .ICS -> .IDS, .ics -> .ids.
            Ok(match ics_path.extension().and_then(|e| e.to_str()) {
                Some(ext) if ext.chars().next().is_some_and(|c| c.is_ascii_uppercase()) => {
                    ics_path.with_extension("IDS")
                }
                _ => ics_path.with_extension("ids"),
            })
        } else {
            Ok(ics_path.to_path_buf())
        }
    }

    fn plane_coords(meta: &ImageMetadata, plane_index: u32) -> (u32, u32, u32) {
        let c_count = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        let z_count = meta.size_z.max(1);
        let t_count = meta.size_t.max(1);
        let mut rem = plane_index;
        let mut z = 0;
        let mut c = 0;
        let mut t = 0;

        for axis in match meta.dimension_order {
            DimensionOrder::XYCTZ => ['C', 'T', 'Z'],
            DimensionOrder::XYCZT => ['C', 'Z', 'T'],
            DimensionOrder::XYTCZ => ['T', 'C', 'Z'],
            DimensionOrder::XYTZC => ['T', 'Z', 'C'],
            DimensionOrder::XYZCT => ['Z', 'C', 'T'],
            DimensionOrder::XYZTC => ['Z', 'T', 'C'],
        } {
            match axis {
                'Z' => {
                    z = rem % z_count;
                    rem /= z_count;
                }
                'C' => {
                    c = rem % c_count;
                    rem /= c_count;
                }
                'T' => {
                    t = rem % t_count;
                    rem /= t_count;
                }
                _ => {}
            }
        }
        (z, c, t)
    }

    fn axis_coords_for_plane(&self, meta: &ImageMetadata, plane_index: u32) -> Result<Vec<u32>> {
        let hdr = self
            .header
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let (z, mut c_linear, mut t_linear) = Self::plane_coords(meta, plane_index);
        let mut coords = Vec::with_capacity(hdr.order.len());

        for (axis, &size) in hdr.order.iter().zip(hdr.sizes.iter()) {
            let coord = match axis.as_str() {
                "bits" | "x" | "width" | "y" | "height" => 0,
                "z" | "depth" => z,
                "t" | "time" => {
                    let n = size.max(1);
                    let coord = t_linear % n;
                    t_linear /= n;
                    coord
                }
                _ => {
                    if meta.is_rgb {
                        0
                    } else {
                        let n = size.max(1);
                        let coord = c_linear % n;
                        c_linear /= n;
                        coord
                    }
                }
            };
            coords.push(coord);
        }
        Ok(coords)
    }

    fn plane_index_for_coords(meta: &ImageMetadata, z: u32, c: u32, t: u32) -> u32 {
        let mut index = 0u32;
        let mut stride = 1u32;
        let c_count = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        for axis in match meta.dimension_order {
            DimensionOrder::XYCTZ => ['C', 'T', 'Z'],
            DimensionOrder::XYCZT => ['C', 'Z', 'T'],
            DimensionOrder::XYTCZ => ['T', 'C', 'Z'],
            DimensionOrder::XYTZC => ['T', 'Z', 'C'],
            DimensionOrder::XYZCT => ['Z', 'C', 'T'],
            DimensionOrder::XYZTC => ['Z', 'T', 'C'],
        } {
            let (coord, count) = match axis {
                'Z' => (z, meta.size_z.max(1)),
                'C' => (c, c_count),
                'T' => (t, meta.size_t.max(1)),
                _ => (0, 1),
            };
            index += coord * stride;
            stride *= count;
        }
        index
    }

    fn axis_strides(hdr: &IcsHeader) -> Result<Vec<usize>> {
        let mut strides = vec![0usize; hdr.order.len()];
        let mut stride = 1usize;
        for (i, (axis, &size)) in hdr.order.iter().zip(hdr.sizes.iter()).enumerate() {
            if axis == "bits" {
                strides[i] = 0;
                continue;
            }
            strides[i] = stride;
            stride = stride
                .checked_mul(size.max(1) as usize)
                .ok_or_else(|| BioFormatsError::InvalidData("ICS axis size overflow".into()))?;
        }
        Ok(strides)
    }

    fn read_raw_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let hdr = self
            .header
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        crate::common::region::validate_region("ICS", meta.size_x, meta.size_y, x, y, w, h)?;
        let bps = meta.pixel_type.bytes_per_sample();
        let samples = if meta.is_rgb { meta.size_c as usize } else { 1 };
        let overflow = || BioFormatsError::InvalidData("ICS sample offset overflow".into());
        let (base, dx, dy, components) = if hdr.lifetime && meta.modulo_c.is_some() {
            let width = meta.size_x as usize;
            let bins = meta.size_c as usize;
            let time = plane_index as usize / bins;
            let channel = plane_index as usize % bins;
            let area = width * meta.size_y as usize;
            if meta.is_interleaved {
                (time * area * bins + channel, bins, width * bins, vec![0])
            } else {
                (plane_index as usize * area, 1, width, vec![0])
            }
        } else {
            let fixed = self.axis_coords_for_plane(meta, plane_index)?;
            let strides = Self::axis_strides(hdr)?;
            let mut dx = 0;
            let mut dy = 0;
            let mut base = 0usize;
            let mut components = vec![0usize; samples];
            let mut divisor = 1usize;
            for (i, axis) in hdr.order.iter().enumerate() {
                let stride = strides[i];
                let size = hdr.sizes[i].max(1) as usize;
                match axis.as_str() {
                    "x" | "width" => dx = stride,
                    "y" | "height" => dy = stride,
                    "bits" | "z" | "depth" | "time" | "t" => (),
                    _ if meta.is_rgb => {
                        for (sample, offset) in components.iter_mut().enumerate() {
                            *offset += (sample / divisor % size) * stride;
                        }
                        divisor *= size;
                    }
                    _ => (),
                }
                base = base
                    .checked_add(fixed[i] as usize * stride)
                    .ok_or_else(overflow)?;
            }
            (base, dx, dy, components)
        };
        let source = self
            .pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        let row_len = w as usize * samples * bps;
        let mut out = vec![0; row_len * h as usize];
        let first_y = if hdr.invert_y { meta.size_y - y - h } else { y } as usize;
        let first = base + x as usize * dx + first_y * dy;
        let packed = dx == samples && components.iter().copied().eq(0..samples);
        if packed && dy * bps == row_len {
            source.read_at(first * bps, &mut out)?;
        } else {
            // Bound the input buffer even for layouts with very long strides.
            let span = components.last().copied().unwrap_or(0) + 1;
            let mut block = Vec::new();
            for (row, dst) in out.chunks_exact_mut(row_len).enumerate() {
                let start = first + row * dy;
                if packed {
                    source.read_at(start * bps, dst)?;
                    continue;
                }
                if span * bps > 1024 * 1024 {
                    for (col, pixel) in dst.chunks_exact_mut(samples * bps).enumerate() {
                        for (&component, value) in
                            components.iter().zip(pixel.chunks_exact_mut(bps))
                        {
                            source.read_at((start + col * dx + component) * bps, value)?;
                        }
                    }
                    continue;
                }
                let batch = ((1024 * 1024 / bps - span) / dx + 1).min(w as usize);
                for (i, pixels) in dst.chunks_mut(batch * samples * bps).enumerate() {
                    let n = pixels.len() / (samples * bps);
                    block.resize(((n - 1) * dx + span) * bps, 0);
                    source.read_at((start + i * batch * dx) * bps, &mut block)?;
                    for (col, pixel) in pixels.chunks_exact_mut(samples * bps).enumerate() {
                        for (&component, value) in
                            components.iter().zip(pixel.chunks_exact_mut(bps))
                        {
                            let at = (col * dx + component) * bps;
                            value.copy_from_slice(&block[at..at + bps]);
                        }
                    }
                }
            }
        }
        if hdr.invert_y {
            for row in 0..h as usize / 2 {
                let (top, bottom) = out.split_at_mut((h as usize - row - 1) * row_len);
                top[row * row_len..(row + 1) * row_len].swap_with_slice(&mut bottom[..row_len]);
            }
        }
        Ok(out)
    }
}

impl Default for IcsReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for IcsReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ics") || e.eq_ignore_ascii_case("ids"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // ICS header starts with "ics_version" or whitespace-then-ics_version
        let s = std::str::from_utf8(&header[..header.len().min(64)]).unwrap_or("");
        s.trim_start().starts_with("ics_version")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;

        let ics_path = Self::header_path(path);
        let hdr = IcsHeader::parse(&ics_path)?;
        let meta = build_metadata(&hdr)?;
        if hdr.version < 2.0 {
            let ids_path = Self::data_path(&ics_path, &hdr)?;
            if !ids_path.exists() {
                return Err(BioFormatsError::Format("IDS file not found.".into()));
            }
        }
        if hdr.version >= 2.0 && hdr.data_offset == 0 {
            return Err(BioFormatsError::InvalidData(
                "ICS2 missing end of header".into(),
            ));
        }
        let data_path = Self::data_path(&ics_path, &hdr)?;
        let length = hdr
            .order
            .iter()
            .zip(&hdr.sizes)
            .filter(|(axis, _)| axis.as_str() != "bits")
            .try_fold(meta.pixel_type.bytes_per_sample(), |n, (_, size)| {
                n.checked_mul((*size).max(1) as usize)
            })
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| BioFormatsError::InvalidData("ICS image byte size overflow".into()))?;
        let offset = if hdr.version < 2.0 {
            0
        } else {
            hdr.data_offset
        };
        self.pixels = Some(IcsPixels {
            file: File::open(data_path)?,
            offset,
            length,
            compressed: hdr.gzip_compressed,
            window: None,
        });
        self.path = Some(ics_path);
        self.header = Some(hdr);
        self.meta = Some(meta);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.pixels = None;
        self.path = None;
        self.meta = None;
        self.header = None;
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
        let count = self.meta.as_ref().map(|m| m.image_count).unwrap_or(0);
        if plane_index >= count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let m = self.metadata();
        self.read_raw_region(plane_index, 0, 0, m.size_x, m.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let count = self.meta.as_ref().map(|m| m.image_count).unwrap_or(0);
        if plane_index >= count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        self.read_raw_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let hdr = self.header.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        if ome.instruments.is_empty() {
            ome.instruments
                .push(crate::common::ome_metadata::OmeInstrument {
                    id: Some(crate::common::ome_metadata::create_lsid("Instrument", &[0])),
                    objectives: vec![crate::common::ome_metadata::OmeObjective::default()],
                    detectors: vec![crate::common::ome_metadata::OmeDetector::default()],
                    ..Default::default()
                });
        }
        let sensor_value = |name: &str| {
            hdr.extra
                .get(&format!("sensor\ts_params\t{name}"))
                .map(String::as_str)
        };
        let sensor_f64 =
            |name: &str| sensor_value(name).and_then(|value| value.parse::<f64>().ok());
        if let Some(instrument) = ome.instruments.get_mut(0) {
            if instrument.microscope_model.is_none() {
                instrument.microscope_model = hdr.extra.get("sensor\ttype").cloned();
            }
            if instrument.objectives.is_empty() {
                instrument
                    .objectives
                    .push(crate::common::ome_metadata::OmeObjective::default());
            }
            if let Some(objective) = instrument.objectives.get_mut(0) {
                if objective.id.is_none() {
                    objective.id = Some(crate::common::ome_metadata::create_lsid(
                        "Objective",
                        &[0, 0],
                    ));
                }
                if objective.lens_na.is_none() {
                    objective.lens_na = sensor_f64("NumAperture").filter(|v| *v > 0.0);
                }
                if objective.immersion.is_none() {
                    objective.immersion = sensor_f64("RefrInxMedium")
                        .map(|ri| if ri > 1.1 { "Oil" } else { "Air" }.to_string());
                }
            }
            if instrument.detectors.is_empty() {
                instrument
                    .detectors
                    .push(crate::common::ome_metadata::OmeDetector::default());
            }
            if let Some(detector) = instrument.detectors.get_mut(0) {
                if detector.id.is_none() {
                    detector.id = Some(crate::common::ome_metadata::create_lsid(
                        "Detector",
                        &[0, 0],
                    ));
                }
                if detector.offset.is_none() {
                    detector.offset = sensor_f64("DetectorBaseline").filter(|v| v.is_finite());
                }
                if detector.gain.is_none() {
                    detector.gain = sensor_f64("DetectorSensitivity[0]").filter(|v| *v > 0.0);
                }
            }
        }
        let img = ome.images.get_mut(0)?;

        img.name = hdr.image_name.clone();
        img.instrument_ref = Some(0);
        img.objective_ref = Some(0);
        if img.planes.is_empty() {
            let effective_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
            for t in 0..meta.size_t.max(1) {
                for c in 0..effective_c {
                    for z in 0..meta.size_z.max(1) {
                        img.planes.push(crate::common::ome_metadata::OmePlane {
                            the_z: z,
                            the_c: c,
                            the_t: t,
                            delta_t: None,
                            exposure_time: None,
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
        }
        for ch in &mut img.channels {
            ch.detector_ref = Some("Detector:0".into());
            if ch.pinhole_size.is_none() {
                ch.pinhole_size = sensor_f64("PinholeRadius").filter(|v| *v > 0.0);
            }
        }

        // Physical sizes from `parameter scale`, gated on micrometre units, with
        // axis labels taken from `layout order` (Java ICSReader uses `axes`).
        let is_micron = |u: Option<&String>| {
            matches!(
                u.map_or("", String::as_str),
                "" | "um"
                    | "microns"
                    | "micron"
                    | "micrometer"
                    | "micrometers"
                    | "micrometre"
                    | "micrometres"
            )
        };
        let time_scale_seconds = |scale: f64, u: Option<&String>| match u.map_or("", String::as_str)
        {
            "" | "ms" | "millisecond" | "milliseconds" => Some(scale / 1000.0),
            "seconds" | "second" | "s" => Some(scale),
            _ => None,
        };
        let scale_units = if hdr.scale_units.len() + 1 == hdr.scales.len() {
            let mut units = Vec::with_capacity(hdr.scales.len());
            let mut unit_index = 0usize;
            for axis in &hdr.order {
                if axis.eq_ignore_ascii_case("ch") || unit_index >= hdr.scale_units.len() {
                    units.push("nm".to_string());
                } else {
                    units.push(hdr.scale_units[unit_index].clone());
                    unit_index += 1;
                }
            }
            units
        } else {
            hdr.scale_units.clone()
        };

        for (i, &scale) in hdr.scales.iter().enumerate() {
            if scale.is_nan() {
                continue;
            }
            let axis = hdr.order.get(i).map(String::as_str).unwrap_or("");
            let unit = scale_units.get(i);
            match axis {
                "x" if is_micron(unit) => img.physical_size_x = Some(scale),
                "y" if is_micron(unit) => img.physical_size_y = Some(scale),
                "z" | "depth" if is_micron(unit) => img.physical_size_z = Some(scale),
                "t" | "time" => {
                    img.time_increment = time_scale_seconds(scale, unit);
                }
                _ => {}
            }
        }

        // Per-channel emission/excitation wavelengths.
        for (ci, ch) in img.channels.iter_mut().enumerate() {
            if let Some(Some(name)) = hdr.channel_names.get(ci) {
                ch.name = Some(name.clone());
            }
            if let Some(&w) = hdr.em_waves.get(ci) {
                if w > 0.0 {
                    ch.emission_wavelength = Some(w);
                }
            }
            if let Some(&w) = hdr.ex_waves.get(ci) {
                if w > 0.0 {
                    ch.excitation_wavelength = Some(w);
                }
            }
        }

        for (t, timestamp) in hdr.timestamps.iter().enumerate() {
            if t >= meta.size_t as usize {
                break;
            }
            let Some(delta_t) = timestamp.filter(|v| v.is_finite()) else {
                continue;
            };
            let effective_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
            for z in 0..meta.size_z.max(1) {
                for c in 0..effective_c {
                    let plane_index = Self::plane_index_for_coords(meta, z, c, t as u32);
                    if let Some(plane) = img
                        .planes
                        .iter_mut()
                        .find(|p| p.the_z == z && p.the_c == c && p.the_t == t as u32)
                    {
                        plane.delta_t = Some(delta_t);
                    } else {
                        img.planes.push(crate::common::ome_metadata::OmePlane {
                            the_z: z,
                            the_c: c,
                            the_t: t as u32,
                            delta_t: Some(delta_t),
                            exposure_time: None,
                            position_x: None,
                            position_y: None,
                            position_z: None,
                            position_x_unit: None,
                            position_y_unit: None,
                            position_z_unit: None,
                        });
                    }
                    debug_assert!(plane_index < meta.image_count);
                }
            }
        }
        img.planes.sort_by_key(|plane| {
            Self::plane_index_for_coords(meta, plane.the_z, plane.the_c, plane.the_t)
        });

        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bioformats_ics_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ics_rejects_unrepresentable_samples_without_reinterpreting_bytes() {
        assert!(pixel_type_from_ics(64, "integer", "unsigned").is_err());
        assert!(pixel_type_from_ics(16, "real", "signed").is_err());
        assert_eq!(
            pixel_type_from_ics(64, "real", "signed").unwrap(),
            PixelType::Float64
        );
    }

    #[test]
    fn ics_big_endian_payload_matches_metadata_and_significant_bits() {
        let dir = tmp_dir("native_endian");
        let path = dir.join("words.ics");
        let mut bytes=b"ics_version\t2.0\nlayout\torder\tbits x y\nlayout\tsizes\t16 2 1\nlayout\tsignificant_bits\t12\nrepresentation\tformat\tinteger\nrepresentation\tbyte_order\t2 1\nend\n".to_vec();
        bytes.extend([0x01, 0x23, 0x04, 0x56]);
        std::fs::write(&path, bytes).unwrap();
        let mut r = IcsReader::new();
        r.set_id(&path).unwrap();
        assert!(!r.metadata().is_little_endian);
        assert_eq!(r.metadata().bits_per_pixel, 12);
        assert_eq!(r.open_bytes(0).unwrap(), [1, 0x23, 4, 0x56]);
        assert_eq!(r.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [4, 0x56]);
        r.close().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_writer_interleaves_planar_rgb_words() {
        let dir = tmp_dir("rgb_words");
        for name in ["words.ics", "paired.ids"] {
            let path = dir.join(name);
            let mut writer = IcsWriter::new();
            writer
                .set_metadata(&ImageMetadata {
                    size_x: 2,
                    size_y: 1,
                    size_c: 3,
                    is_rgb: true,
                    is_interleaved: false,
                    is_little_endian: false,
                    pixel_type: PixelType::Uint16,
                    bits_per_pixel: 12,
                    ..Default::default()
                })
                .unwrap();
            writer.set_id(&path).unwrap();
            writer
                .save_bytes(0, &[0, 1, 0, 2, 0, 11, 0, 12, 0, 21, 0, 22])
                .unwrap();
            writer.close().unwrap();
            let mut r = IcsReader::new();
            r.set_id(&path).unwrap();
            assert!(r.metadata().is_little_endian && r.metadata().is_interleaved);
            assert_eq!(r.metadata().bits_per_pixel, 12);
            assert_eq!(
                r.open_bytes(0).unwrap(),
                [1, 0, 11, 0, 21, 0, 2, 0, 12, 0, 22, 0]
            );
            assert_eq!(
                r.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
                [2, 0, 12, 0, 22, 0]
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_gzip_window_reuses_forward_stream_and_rewinds() {
        let dir = tmp_dir("stream");
        let path = dir.join("stack.ics");
        let mut bytes=b"ics_version\t2.0\nlayout\torder\tbits x y z\nlayout\tsizes\t8 1024 1024 3\nrepresentation\tcompression\tgzip\nhistory\tsoftware\tSVI\nend\n".to_vec();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for plane in 1..=3 {
            let mut data = vec![plane; 1024 * 1024];
            data[1023 * 1024 + 4] = plane + 10;
            gzip.write_all(&data).unwrap();
        }
        bytes.extend(gzip.finish().unwrap());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 4, 0, 1, 2).unwrap(), [11, 1]);
        assert_eq!(reader.open_bytes_region(1, 4, 0, 1, 2).unwrap(), [12, 2]);
        assert_eq!(reader.open_bytes_region(2, 4, 0, 1, 2).unwrap(), [13, 3]);
        assert!(
            reader
                .pixels
                .as_ref()
                .unwrap()
                .window
                .as_ref()
                .unwrap()
                .bytes
                .len()
                <= 1024 * 1024
        );
        assert_eq!(reader.open_bytes_region(0, 4, 0, 1, 2).unwrap(), [11, 1]);
        reader.close().unwrap();
        assert!(reader.pixels.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_multi_axis_stored_channels_do_not_overlap_pixels() {
        let dir = tmp_dir("multi_c");
        let path = dir.join("planes.ics");
        let mut bytes =
            b"ics_version\t2.0\nlayout\torder\tbits p ch x y\nlayout\tsizes\t8 2 2 2 1\nend\n"
                .to_vec();
        bytes.extend(1u8..=8);
        std::fs::write(&path, bytes).unwrap();
        let mut r = IcsReader::new();
        r.set_id(&path).unwrap();
        assert_eq!(r.open_bytes_region(0, 1, 0, 1, 1).unwrap(), [5, 6, 7, 8]);
        r.close().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_reopen_clears_previous_reader_state() {
        let dir = tmp_dir("failed_reopen");
        let valid_ics = dir.join("valid_then_bad.ics");
        let valid_companion = dir.join("valid_then_bad.ids");
        let bad_ics = dir.join("bad_after_valid.ics");

        std::fs::write(
            &valid_ics,
            "ics_version\t1.0\nlayout\torder\tbits x y\nlayout\tsizes\t8 2 1\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\n",
        )
        .unwrap();
        std::fs::write(&valid_companion, [3, 4]).unwrap();
        std::fs::write(
            &bad_ics,
            "ics_version\t1.0\nlayout\torder\tbits x y\nlayout\tsizes\t8 1 1\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\n",
        )
        .unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&valid_ics).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![3, 4]);

        let err = reader.set_id(&bad_ics).unwrap_err();
        assert!(
            err.to_string().contains("IDS file not found"),
            "unexpected error: {err}"
        );
        assert_eq!(reader.metadata().size_x, 0);
        assert!(reader.ome_metadata().is_none());
        assert!(reader.open_bytes(0).is_err());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ics1_requires_same_stem_ids_and_keeps_header_filename_as_image_name() {
        let dir = tmp_dir("same_stem");
        let ics = dir.join("same_stem_required.ics");
        let matching_companion = dir.join("same_stem_required.ids");
        let mismatched_companion = dir.join("same_stem_required_pixels.ids");

        let header = format!(
            "ics_version\t1.0\nfilename\tfolder/{}\nlayout\torder\tbits x y\nlayout\tsizes\t8 2 2\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\n",
            mismatched_companion.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(&ics, header).unwrap();
        std::fs::write(&mismatched_companion, [9, 9, 9, 9]).unwrap();

        let mut reader = IcsReader::new();
        let err = reader.set_id(&ics).unwrap_err();
        assert!(
            err.to_string().contains("IDS file not found"),
            "unexpected error: {err}"
        );

        std::fs::write(&matching_companion, [1, 2, 3, 4]).unwrap();
        reader.set_id(&ics).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 1).unwrap(), vec![4]);

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(
            ome.images.first().unwrap().name.as_deref(),
            mismatched_companion
                .file_name()
                .and_then(|name| name.to_str())
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ics2_embedded_pixels_ignore_header_filename_and_need_no_companion() {
        let dir = tmp_dir("ics2_embedded");
        let ics = dir.join("embedded.ics");
        let misleading_companion = dir.join("embedded.ids");

        let header = format!(
            "ics_version\t2.0\nfilename\t{}\nlayout\torder\tbits x y\nlayout\tsizes\t8 3 2\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nend\n",
            misleading_companion.file_name().unwrap().to_string_lossy()
        );
        let mut contents = header.into_bytes();
        contents.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        std::fs::write(&ics, contents).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), vec![5, 6]);

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(
            ome.images.first().unwrap().name.as_deref(),
            misleading_companion
                .file_name()
                .and_then(|name| name.to_str())
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rgb_ome_planes_match_logical_image_count_and_nonzero_region() {
        let dir = tmp_dir("rgb_ome");
        let ics = dir.join("rgb_ome_planes.ics");
        let companion = dir.join("rgb_ome_planes.ids");

        let header = format!(
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits ch x y\nlayout\tsizes\t8 3 2 1\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\n",
            companion.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(&ics, header).unwrap();
        std::fs::write(&companion, [1, 2, 3, 4, 5, 6]).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        assert!(reader.metadata().is_rgb);
        assert!(reader.metadata().is_interleaved);
        assert_eq!(reader.metadata().size_c, 3);
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            vec![4, 5, 6]
        );

        let ome = reader.ome_metadata().unwrap();
        let image = ome.images.first().unwrap();
        assert_eq!(image.channels.len(), 1);
        assert_eq!(image.channels[0].samples_per_pixel, 3);
        assert_eq!(image.planes.len(), 1);
        assert_eq!(
            (
                image.planes[0].the_z,
                image.planes[0].the_c,
                image.planes[0].the_t
            ),
            (0, 0, 0)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stored_rgb_with_emission_waves_becomes_separate_channel_planes() {
        let dir = tmp_dir("stored_rgb_waves");
        let ics = dir.join("stored_rgb_with_waves.ics");
        let companion = dir.join("stored_rgb_with_waves.ids");

        let header = format!(
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits ch x y\nlayout\tsizes\t8 2 2 1\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nparameter\tch\tDAPI FITC\nsensor\ts_params\tLambdaEm\t510 620\n",
            companion.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(&ics, header).unwrap();
        std::fs::write(&companion, [1, 11, 2, 12]).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        assert!(!reader.metadata().is_rgb);
        assert_eq!(reader.metadata().size_c, 2);
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![11, 12]);
        assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(), vec![12]);

        let ome = reader.ome_metadata().expect("ICS OME metadata");
        let channels = &ome.images[0].channels;
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].name.as_deref(), Some("DAPI"));
        assert_eq!(channels[1].name.as_deref(), Some("FITC"));
        assert_eq!(channels[0].emission_wavelength, Some(510.0));
        assert_eq!(channels[1].emission_wavelength, Some(620.0));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lifetime_history_labels_x_y_t_remap_z_to_channels_like_java() {
        let dir = tmp_dir("lifetime_xyt");
        let ics = dir.join("lifetime_xyt.ics");
        let companion = dir.join("lifetime_xyt.ids");

        let header = format!(
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits x y z\nlayout\tsizes\t8 2 2 3\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nhistory\ttype\tlifetime\nhistory\tlabels\tx y t\n",
            companion.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(&ics, header).unwrap();
        std::fs::write(&companion, [1, 2, 3, 4, 11, 12, 13, 14, 21, 22, 23, 24]).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.size_t, 1);
        assert_eq!(meta.image_count, 3);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert_eq!(
            meta.modulo_c.as_ref().map(|m| m.modulo_type.as_str()),
            Some("lifetime")
        );
        assert_eq!(reader.open_bytes(1).unwrap(), vec![11, 12, 13, 14]);
        assert_eq!(reader.open_bytes_region(2, 1, 1, 1, 1).unwrap(), vec![24]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lifetime_history_labels_t_x_y_remap_nominal_xyz_like_java() {
        let dir = tmp_dir("lifetime_txy");
        let ics = dir.join("lifetime_txy.ics");
        let companion = dir.join("lifetime_txy.ids");

        let header = format!(
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits x y z\nlayout\tsizes\t8 3 2 2\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nhistory\ttype\tlifetime\nhistory\tlabels\tt x y\n",
            companion.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(&ics, header).unwrap();
        std::fs::write(&companion, [1, 11, 21, 2, 12, 22, 3, 13, 23, 4, 14, 24]).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.size_x, 2);
        assert_eq!(meta.size_y, 2);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.size_t, 1);
        assert_eq!(meta.image_count, 3);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert!(meta.is_interleaved);
        assert_eq!(
            meta.modulo_c.as_ref().map(|m| m.modulo_type.as_str()),
            Some("lifetime")
        );
        assert_eq!(reader.open_bytes(1).unwrap(), vec![11, 12, 13, 14]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 1).unwrap(), vec![4]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn declared_gzip_fallback_replaces_partial_decoder_output() {
        let dir = tmp_dir("gzip_fallback");
        let ics = dir.join("fallback.ics");

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &[9, 8, 7, 6]).unwrap();
        let mut invalid_gzip = encoder.finish().unwrap();
        invalid_gzip.truncate(invalid_gzip.len() - 4);

        let header = format!(
            "ics_version\t2.0\nlayout\torder\tbits x y\nlayout\tsizes\t8 {} 1\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tgzip\nend\n",
            invalid_gzip.len()
        );
        let mut contents = header.into_bytes();
        contents.extend_from_slice(&invalid_gzip);
        std::fs::write(&ics, contents).unwrap();

        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), invalid_gzip);

        let _ = std::fs::remove_dir_all(dir);
    }
}

// ---- writer -----------------------------------------------------------------

pub struct IcsWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl IcsWriter {
    pub fn new() -> Self {
        IcsWriter {
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for IcsWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn ics_plane_coords(meta: &ImageMetadata, plane_index: u32) -> (u32, u32, u32) {
    let size_z = meta.size_z.max(1);
    let size_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
    let size_t = meta.size_t.max(1);
    let mut rem = plane_index;
    let mut z = 0;
    let mut c = 0;
    let mut t = 0;
    for axis in match meta.dimension_order {
        DimensionOrder::XYCTZ => ['C', 'T', 'Z'],
        DimensionOrder::XYCZT => ['C', 'Z', 'T'],
        DimensionOrder::XYTCZ => ['T', 'C', 'Z'],
        DimensionOrder::XYTZC => ['T', 'Z', 'C'],
        DimensionOrder::XYZCT => ['Z', 'C', 'T'],
        DimensionOrder::XYZTC => ['Z', 'T', 'C'],
    } {
        match axis {
            'Z' => {
                z = rem % size_z;
                rem /= size_z;
            }
            'C' => {
                c = rem % size_c;
                rem /= size_c;
            }
            'T' => {
                t = rem % size_t;
                rem /= size_t;
            }
            _ => {}
        }
    }
    (z, c, t)
}

fn ics_xyztc_index(meta: &ImageMetadata, z: u32, c: u32, t: u32) -> usize {
    let size_z = meta.size_z.max(1);
    let size_t = meta.size_t.max(1);
    ((c * size_t + t) * size_z + z) as usize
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

fn ics_writer_byte_order(meta: &ImageMetadata) -> String {
    let bits = meta.pixel_type.bytes_per_sample() * 8;
    let bytes = (bits / 8).max(1);
    let is_float = matches!(meta.pixel_type, PixelType::Float32 | PixelType::Float64);
    // Pixel samples are normalized to little-endian before writing. Java's ICS
    // byte-order convention is inverted for integer samples at 32 bits and up.
    let ascending = bits < 32 || is_float;
    let values: Vec<String> = if ascending {
        (1..=bytes).map(|v| v.to_string()).collect()
    } else {
        (1..=bytes).rev().map(|v| v.to_string()).collect()
    };
    values.join(" ")
}

fn metadata_f64(meta: &ImageMetadata, key: &str) -> Option<f64> {
    meta.series_metadata.get(key).and_then(|v| match v {
        MetadataValue::Float(v) if v.is_finite() => Some(*v),
        MetadataValue::Int(v) => Some(*v as f64),
        MetadataValue::String(s) => s.parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    })
}

fn ics_parameter_scale_and_units(meta: &ImageMetadata) -> (String, String) {
    let physical_x = metadata_f64(meta, "PhysicalSizeX").unwrap_or(1.0);
    let physical_y = metadata_f64(meta, "PhysicalSizeY").unwrap_or(1.0);
    let physical_z = metadata_f64(meta, "PhysicalSizeZ").unwrap_or(1.0);
    let time_increment = metadata_f64(meta, "TimeIncrement");

    // Java ICSWriter emits one leading bits scale, then values in its fixed
    // outputOrder ("XYZTC"), even when RGB layout has a leading "ch" axis.
    let scales = [
        "1".to_string(),
        physical_x.to_string(),
        physical_y.to_string(),
        physical_z.to_string(),
        time_increment.unwrap_or(1.0).to_string(),
        "1".to_string(),
    ];
    let mut units = vec![
        "bits".to_string(),
        "micrometers".to_string(),
        "micrometers".to_string(),
        "micrometers".to_string(),
    ];
    if time_increment.is_some() {
        units.push("seconds".to_string());
    }
    (
        scales.into_iter().collect::<Vec<_>>().join(" "),
        units.join(" "),
    )
}

fn ics_metadata_path_for_ids(path: &Path) -> PathBuf {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.chars().next().is_some_and(|c| c.is_ascii_uppercase()) => {
            path.with_extension("ICS")
        }
        _ => path.with_extension("ics"),
    }
}

impl FormatWriter for IcsWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ics") || e.eq_ignore_ascii_case("ids"))
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        self.meta = Some(meta.clone());
        self.planes.clear();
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
            "ICS",
            meta,
            self.planes.len(),
            idx,
            data.len(),
        )?;
        let plane = if meta.is_rgb && !meta.is_interleaved && meta.size_c > 1 {
            let channels = meta.size_c as usize;
            let bps = meta.pixel_type.bytes_per_sample();
            let plane_bytes = data.len() / channels;
            let mut interleaved = vec![0; data.len()];
            for (pixel, dst) in interleaved.chunks_exact_mut(channels * bps).enumerate() {
                for (c, value) in dst.chunks_exact_mut(bps).enumerate() {
                    let src = c * plane_bytes + pixel * bps;
                    value.copy_from_slice(&data[src..src + bps]);
                    if !meta.is_little_endian {
                        value.reverse();
                    }
                }
            }
            interleaved
        } else {
            bytes_as_little_endian(meta, data)
        };
        self.planes.push(plane);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let _path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("ICS", meta, self.planes.len())?;
        let meta = self.meta.take().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.take().ok_or(BioFormatsError::NotInitialized)?;
        let write_ics1_pair = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ids"))
            .unwrap_or(false);
        let metadata_path = if write_ics1_pair {
            ics_metadata_path_for_ids(&path)
        } else {
            path.clone()
        };

        // Write ICS2 as one .ics file, or Java-style ICS1 as .ics metadata
        // plus a sibling .ids pixel file when the requested path ends in .ids.
        let open = |p: &Path| {
            File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(p)
        };
        let mut f = open(&metadata_path)?;
        let mut pixel_file = if write_ics1_pair {
            Some(open(&path)?)
        } else {
            None
        };
        f.set_len(0)?;
        if let Some(raw) = &pixel_file {
            raw.set_len(0)?;
        }

        let bps = meta.pixel_type.bytes_per_sample() * 8;
        let (format_str, sign_str) = match meta.pixel_type {
            PixelType::Float32 | PixelType::Float64 => ("real", "signed"),
            PixelType::Int8 | PixelType::Int16 | PixelType::Int32 => ("integer", "signed"),
            _ => ("integer", "unsigned"),
        };

        // ICS headers use CRLF line endings. In particular Java's ICSReader v2
        // probe does readString(17).trim() == "ics_version\t2.0", which only
        // matches when this line is exactly "ics_version\t2.0\r\n" (17 bytes);
        // a bare "\n" makes Java fall back to ICS v1 and demand a .ids file.
        if write_ics1_pair {
            write!(f, "ics_version\t1.0\r\n").map_err(BioFormatsError::Io)?;
        } else {
            write!(f, "ics_version\t2.0\r\n").map_err(BioFormatsError::Io)?;
        }
        write!(
            f,
            "filename\t{}\r\n",
            path.file_name().unwrap_or_default().to_string_lossy()
        )
        .map_err(BioFormatsError::Io)?;
        let (order_parts, size_parts) = if meta.is_rgb {
            (
                vec!["bits", "ch", "x", "y", "z", "t"],
                vec![
                    bps.to_string(),
                    meta.size_c.max(1).to_string(),
                    meta.size_x.to_string(),
                    meta.size_y.to_string(),
                    meta.size_z.max(1).to_string(),
                    meta.size_t.max(1).to_string(),
                ],
            )
        } else {
            (
                vec!["bits", "x", "y", "z", "t", "ch"],
                vec![
                    bps.to_string(),
                    meta.size_x.to_string(),
                    meta.size_y.to_string(),
                    meta.size_z.max(1).to_string(),
                    meta.size_t.max(1).to_string(),
                    meta.size_c.max(1).to_string(),
                ],
            )
        };

        write!(f, "layout\tparameters\t{}\r\n", order_parts.len()).map_err(BioFormatsError::Io)?;
        write!(f, "layout\torder\t{}\r\n", order_parts.join(" ")).map_err(BioFormatsError::Io)?;
        write!(f, "layout\tsizes\t{}\r\n", size_parts.join(" ")).map_err(BioFormatsError::Io)?;
        let significant = match meta.bits_per_pixel as usize {
            0 | 8 if bps > 8 => bps,
            n if n > 0 && n <= bps => n,
            _ => bps,
        };
        write!(f, "layout\tsignificant_bits\t{}\r\n", significant).map_err(BioFormatsError::Io)?;
        write!(f, "representation\tformat\t{}\r\n", format_str).map_err(BioFormatsError::Io)?;
        write!(f, "representation\tsign\t{}\r\n", sign_str).map_err(BioFormatsError::Io)?;
        write!(
            f,
            "representation\tbyte_order\t{}\r\n",
            ics_writer_byte_order(&meta)
        )
        .map_err(BioFormatsError::Io)?;
        write!(f, "representation\tcompression\tuncompressed\r\n").map_err(BioFormatsError::Io)?;
        let (scale, units) = ics_parameter_scale_and_units(&meta);
        write!(f, "parameter\tscale\t{}\r\n", scale).map_err(BioFormatsError::Io)?;
        write!(f, "parameter\tunits\t{}\r\n", units).map_err(BioFormatsError::Io)?;
        // The ICS2 terminator MUST end in a bare LF, not CRLF. Java's ICSReader locates
        // the pixel-data offset for ICS v2 with `in.readString(NL)` (NL = "\r\n"),
        // which stops at the FIRST terminator character and consumes only that one
        // byte. With "end\r\n" it stops on the `\r`, leaving the trailing `\n`
        // inside the pixel stream — every plane is then shifted one byte and reads
        // garbage. Java's own ICSWriter emits "\nend\n" (LF) for exactly this
        // reason. The leading `ics_version\t2.0\r\n` line stays CRLF because the v2
        // probe reads a fixed 17 bytes and needs that line to be exactly 17 long.
        writeln!(f, "end").map_err(BioFormatsError::Io)?;
        let mut output_planes = vec![None; self.planes.len()];
        for (input_index, plane) in self.planes.iter().enumerate() {
            let (z, c, t) = ics_plane_coords(&meta, input_index as u32);
            let output_index = ics_xyztc_index(&meta, z, c, t);
            if output_index < output_planes.len() {
                output_planes[output_index] = Some(plane);
            }
        }
        for plane in output_planes {
            let plane = plane.ok_or_else(|| {
                BioFormatsError::Format("ICS writer: internal plane reordering gap".into())
            })?;
            if let Some(pixel_file) = pixel_file.as_mut() {
                pixel_file.write_all(plane).map_err(BioFormatsError::Io)?;
            } else {
                f.write_all(plane).map_err(BioFormatsError::Io)?;
            }
        }
        self.planes.clear();
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}
