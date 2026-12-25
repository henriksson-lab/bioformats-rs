//! InCell GE Healthcare HCS reader (.xdce / .xml).
//!
//! Ported from the upstream Java InCellReader. The .xdce XML describes a plate
//! of wells, each with one or more fields, and per-plane Z/C/T structure plus
//! companion TIFF (or .im) pixel files. Each well/field combination becomes a
//! separate series.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata};
use crate::common::ome_metadata::{
    create_lsid, OmeChannel, OmeDetector, OmeImage, OmeInstrument, OmeMetadata, OmeObjective,
    OmePlane, OmePlate, OmePlateAcquisition, OmeWell, OmeWellSample,
};
use crate::common::path::confined_join;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::crop_full_plane;

/// A single image plane referenced by the .xdce metadata.
#[derive(Clone, Default)]
struct ImagePlane {
    filename: Option<PathBuf>,
    is_tiff: bool,
    /// True when Java would hold a non-null `Image` in this slot (it was
    /// listed by an <Identifier> or synthesized from the filter names), even
    /// if the file itself does not exist.
    in_index: bool,
    /// Java `Image.deltaT` (seconds), `Image.exposure` (seconds) and
    /// `Image.zPosition` (reference frame), filled by `InCellHandler`.
    delta_t: Option<f64>,
    exposure: Option<f64>,
    z_position: Option<f64>,
}

pub struct InCellReader {
    path: Option<PathBuf>,
    // One ImageMetadata per series (well/field combination).
    series: Vec<ImageMetadata>,
    current_series: usize,
    // imageFiles[series][plane_index] -> ImagePlane.  Indexed in XYZCT order:
    // plane_index = z + c*sizeZ + t*sizeZ*sizeC.
    image_files: Vec<Vec<ImagePlane>>,
    // Number of fields per well (used to map series -> well/field).
    field_count: usize,
    // List of (row,col) wells that actually appear in the plate map, in order.
    plate_wells: Vec<(usize, usize)>,
    // Channels acquired at each timepoint (mirrors Java channelsPerTimepoint).
    channels_per_timepoint: Vec<u32>,
    // True when timepoints differ in channel count: each timepoint becomes a
    // separate series with its own channel count (Java oneTimepointPerSeries).
    one_timepoint_per_series: bool,
    tiff_reader: crate::tiff::TiffReader,
    tiff_loaded: bool,
    // Captured HCS/OME metadata (built into OmeMetadata on demand).
    hcs: HcsMeta,
}

/// Subset of parsed metadata retained for the OME metadata store.
#[derive(Default, Clone)]
struct HcsMeta {
    well_rows: usize,
    well_cols: usize,
    plate_name: String,
    row_name: String,
    col_name: String,
    channel_names: Vec<String>,
    em_waves: Vec<f64>,
    ex_waves: Vec<f64>,
    nominal_magnification: Option<f64>,
    lens_na: Option<f64>,
    // Objective immersion/correction/manufacturer parsed from objective_name.
    objective_manufacturer: Option<String>,
    objective_correction: Option<String>,
    physical_size_x: Option<f64>,
    physical_size_y: Option<f64>,
    // Detector model (Camera name) plus per-channel detector settings.
    detector_model: Option<String>,
    bin: Option<String>,
    gain: Option<f64>,
    // Acquisition date (Creation date + "T" + time).
    creation_date: Option<String>,
    pos_x: HashMap<usize, f64>,
    pos_y: HashMap<usize, f64>,
    refractive: Option<f64>,
    temperature: Option<f64>,
}

impl InCellReader {
    pub fn new() -> Self {
        InCellReader {
            path: None,
            series: Vec::new(),
            current_series: 0,
            image_files: Vec::new(),
            field_count: 1,
            plate_wells: Vec::new(),
            channels_per_timepoint: Vec::new(),
            one_timepoint_per_series: false,
            tiff_reader: crate::tiff::TiffReader::new(),
            tiff_loaded: false,
            hcs: HcsMeta::default(),
        }
    }
}

impl Default for InCellReader {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
struct InCellMeta {
    well_rows: usize,
    well_cols: usize,
    field_count: usize,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    image_width: u32,
    image_height: u32,
    do_z: bool,
    do_t: bool,
    // plateMap[row][col] = a well exists here
    plate_map: Vec<Vec<bool>>,
    // exclude[row][col] = this well is explicitly excluded via <Exclude>
    exclude: Vec<Vec<bool>>,
    has_exclude: bool,
    // imageFiles[well][field][t][index]
    image_files: Vec<Vec<Vec<Vec<Option<ImagePlane>>>>>,
    total_images: usize,
    // Channels acquired at each timepoint (mirrors Java channelsPerTimepoint).
    // When timepoints differ in channel count, oneTimepointPerSeries kicks in.
    channels_per_timepoint: Vec<u32>,

    // Metadata-store fields (mirrors the Java InCellHandler).
    row_name: String,
    col_name: String,
    plate_name: String,
    channel_names: Vec<String>,
    em_waves: Vec<f64>,
    ex_waves: Vec<f64>,
    // Excitation/emission filter *names* (Java exFilters/emFilters), collected
    // from the <ExcitationFilter>/<EmissionFilter> name attributes.
    ex_filters: Vec<String>,
    em_filters: Vec<String>,
    nominal_magnification: Option<f64>,
    lens_na: Option<f64>,
    objective_manufacturer: Option<String>,
    objective_correction: Option<String>,
    refractive: Option<f64>,
    physical_size_x: Option<f64>,
    physical_size_y: Option<f64>,
    detector_model: Option<String>,
    bin: Option<String>,
    gain: Option<f64>,
    temperature: Option<f64>,
    creation_date: Option<String>,
    total_channels: u32,
    // True when channels were acquired with differing imaging modes ("3-D"
    // vs "2-D"); Java uses this to keep the series count from being collapsed.
    variable_z: bool,
    // posX/posY keyed by field index (offset_point), in reference-frame units.
    pos_x: HashMap<usize, f64>,
    pos_y: HashMap<usize, f64>,
}

fn attr_val(
    e: &quick_xml::events::BytesStart,
    decoder: quick_xml::encoding::Decoder,
    name: &str,
) -> Option<String> {
    for a in e.attributes().flatten() {
        if a.key.as_ref() == name.as_bytes() {
            return crate::common::xml::decode_xml_attr(a, decoder);
        }
    }
    None
}

fn attr_int(
    e: &quick_xml::events::BytesStart,
    decoder: quick_xml::encoding::Decoder,
    name: &str,
) -> Option<i64> {
    attr_val(e, decoder, name).and_then(|s| s.trim().parse::<i64>().ok())
}

fn attr_nonnegative_u32(
    e: &quick_xml::events::BytesStart,
    decoder: quick_xml::encoding::Decoder,
    name: &str,
) -> Result<u32> {
    let value = attr_int(e, decoder, name).unwrap_or(0);
    if value < 0 {
        return Err(BioFormatsError::Format(format!(
            "InCell attribute {name} must be non-negative, got {value}"
        )));
    }
    Ok(value as u32)
}

fn attr_positive_u32(
    e: &quick_xml::events::BytesStart,
    decoder: quick_xml::encoding::Decoder,
    name: &str,
) -> Result<u32> {
    let value = attr_int(e, decoder, name).unwrap_or(0);
    if value <= 0 {
        return Err(BioFormatsError::Format(format!(
            "InCell attribute {name} must be positive, got {value}"
        )));
    }
    Ok(value as u32)
}

fn attr_f64(
    e: &quick_xml::events::BytesStart,
    decoder: quick_xml::encoding::Decoder,
    name: &str,
) -> Option<f64> {
    attr_val(e, decoder, name).and_then(|s| s.trim().parse::<f64>().ok())
}

fn incell_decode_xml_file(path: &Path) -> Result<String> {
    let bytes = crate::common::io::read(path)?;
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        return Ok(String::from_utf8_lossy(&bytes[3..]).into_owned());
    }
    if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }

    let ascii_prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    if let Some(start) = ascii_prefix.find("encoding=\"") {
        let rest = &ascii_prefix[start + "encoding=\"".len()..];
        if let Some(end) = rest.find('"') {
            let label = &rest.as_bytes()[..end];
            if let Some(encoding) = encoding_rs::Encoding::for_label(label) {
                let (decoded, _, _) = encoding.decode(&bytes);
                return Ok(decoded.into_owned());
            }
        }
    }
    if let Some(start) = ascii_prefix.find("encoding='") {
        let rest = &ascii_prefix[start + "encoding='".len()..];
        if let Some(end) = rest.find('\'') {
            let label = &rest.as_bytes()[..end];
            if let Some(encoding) = encoding_rs::Encoding::for_label(label) {
                let (decoded, _, _) = encoding.decode(&bytes);
                return Ok(decoded.into_owned());
            }
        }
    }

    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parse the .xdce / .xml metadata into a usable structure (mirrors Java
/// MinimalInCellHandler).
fn parse_incell_xml(path: &Path) -> Result<InCellMeta> {
    let content = incell_decode_xml_file(path)?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();

    let mut m = InCellMeta {
        do_z: true,
        do_t: true,
        row_name: "A".to_string(),
        col_name: "1".to_string(),
        ..Default::default()
    };
    // Plate name = the input file name without directory or extension.
    m.plate_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    // offset_point index counter (when no explicit index is given).
    let mut offset_point_counter: usize = 0;

    // Current parse state.
    let mut current_image_file: Option<PathBuf> = None;
    let mut well_row: usize = 0;
    let mut well_col: usize = 0;
    let mut channels_per_timepoint: Vec<u32> = Vec::new();
    let mut n_channels: u32 = 0;
    let mut allocated = false;
    // InCellHandler state: timestamp / exposure / zPosition (Java keeps them
    // in fields, so they carry over to later <Image>s that omit them), plus
    // the imageFiles slot the current <Image>'s <Identifier> resolved to.
    let mut timestamp: Option<f64> = None;
    let mut exposure: Option<f64> = None;
    let mut z_position: Option<f64> = None;
    let mut open_image = false;
    let mut current_slot: Option<(usize, usize, usize, usize)> = None;

    let mut reader = XmlReader::from_str(&content);
    reader.config_mut().trim_text(false);

    loop {
        let ev = reader
            .read_event()
            .map_err(|e| BioFormatsError::Format(format!("InCell XML parse error: {e}")))?;
        match ev {
            Event::Eof => break,
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let qname = e.name();
                let qname = qname.as_ref();
                match qname {
                    b"Plate" => {
                        m.well_rows = attr_positive_u32(e, reader.decoder(), "rows")? as usize;
                        m.well_cols = attr_positive_u32(e, reader.decoder(), "columns")? as usize;
                        m.plate_map = vec![vec![false; m.well_cols]; m.well_rows];
                        m.exclude = vec![vec![false; m.well_cols]; m.well_rows];
                    }
                    b"Exclude" => {
                        // Java InCellReader.java:897-901: <Exclude row=… col=…>,
                        // attributes are 1-indexed (subtract 1) and mark a well
                        // to be dropped from the series list.
                        m.has_exclude = true;
                        if m.exclude.is_empty() {
                            m.exclude = vec![vec![false; m.well_cols]; m.well_rows];
                        }
                        let row = attr_positive_u32(e, reader.decoder(), "row")? as usize - 1;
                        let col = attr_positive_u32(e, reader.decoder(), "col")? as usize - 1;
                        if row < m.well_rows && col < m.well_cols {
                            m.exclude[row][col] = true;
                        } else {
                            return Err(BioFormatsError::Format(format!(
                                "InCell Exclude well ({}, {}) is outside declared plate dimensions {}x{}",
                                row + 1,
                                col + 1,
                                m.well_rows,
                                m.well_cols
                            )));
                        }
                    }
                    b"Images" => {
                        // imagesNumber - not strictly needed for assembly
                    }
                    b"Image" => {
                        m.total_images += 1;
                        current_image_file = None;
                        // Java InCellHandler: openImage = true;
                        // timestamp = acquisition_time_ms / 1000.
                        open_image = true;
                        current_slot = None;
                        if let Some(time) = attr_f64(e, reader.decoder(), "acquisition_time_ms") {
                            timestamp = Some(time / 1000.0);
                        }
                        if let Some(file) = attr_val(e, reader.decoder(), "filename") {
                            current_image_file =
                                Some(confined_join(&dir, &file).ok_or_else(|| {
                                    BioFormatsError::Format(format!(
                                        "InCell companion filename escapes image directory: {file}"
                                    ))
                                })?);
                        }
                    }
                    b"Identifier" => {
                        let field =
                            attr_nonnegative_u32(e, reader.decoder(), "field_index")? as usize;
                        let z = attr_nonnegative_u32(e, reader.decoder(), "z_index")?;
                        let c = attr_nonnegative_u32(e, reader.decoder(), "wave_index")?;
                        let t = attr_nonnegative_u32(e, reader.decoder(), "time_index")? as usize;

                        // channels per timepoint is read by Java but the plane
                        // index (with t=0) reduces to z + c*sizeZ regardless.
                        let _channels = channels_per_timepoint
                            .get(t)
                            .copied()
                            .unwrap_or(m.size_c.max(1));
                        let size_z = m.size_z.max(1);
                        // FormatTools.getIndex("XYZCT", ...) with z, c, t=0 => z + c*sizeZ
                        let index = (z + c * size_z) as usize;

                        let filename = current_image_file.clone();
                        let exists = filename.as_ref().map(|p| p.exists()).unwrap_or(false);
                        let is_tiff = filename
                            .as_ref()
                            .and_then(|p| p.extension())
                            .and_then(|e| e.to_str())
                            .map(|e| {
                                e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff")
                            })
                            .unwrap_or(false);
                        let plane = ImagePlane {
                            filename: if exists { filename } else { None },
                            is_tiff,
                            in_index: true,
                            ..Default::default()
                        };

                        if !allocated {
                            allocate_image_files(&mut m, &channels_per_timepoint);
                            allocated = true;
                        }
                        let well = well_row * m.well_cols + well_col;
                        if let Some(w) = m.image_files.get_mut(well) {
                            if let Some(f) = w.get_mut(field) {
                                if let Some(tp) = f.get_mut(t) {
                                    if let Some(slot) = tp.get_mut(index) {
                                        *slot = Some(plane);
                                        current_slot = Some((well, field, t, index));
                                    }
                                }
                            }
                        }
                    }
                    b"offset_point" => {
                        // MinimalInCellHandler counts fields; InCellHandler also
                        // records per-field stage positions. We do both here.
                        m.field_count += 1;
                        let x = attr_f64(e, reader.decoder(), "x");
                        let y = attr_f64(e, reader.decoder(), "y");
                        let index = attr_int(e, reader.decoder(), "index")
                            .map(|v| v as usize)
                            .unwrap_or_else(|| {
                                let i = offset_point_counter;
                                offset_point_counter += 1;
                                i
                            });
                        if let Some(x) = x {
                            m.pos_x.insert(index, x);
                        }
                        if let Some(y) = y {
                            // negate Y to flip center-origin -> top-left origin
                            m.pos_y.insert(index, -y);
                        }
                    }
                    b"TimePoint" => {
                        if m.do_t {
                            m.size_t += 1;
                        }
                    }
                    b"Wavelength" => {
                        let fusion =
                            attr_val(e, reader.decoder(), "fusion_wave").unwrap_or_default();
                        if fusion == "false" {
                            m.size_c += 1;
                        }
                        if let Some(mode) = attr_val(e, reader.decoder(), "imaging_mode") {
                            let is_3d = mode == "3-D";
                            // Java MinimalInCellHandler: record when different
                            // imaging modes are encountered across channels.
                            if !m.variable_z && is_3d != m.do_z && m.size_c > 1 {
                                m.variable_z = true;
                            }
                            if m.size_c == 1 || !m.do_z {
                                m.do_z = is_3d;
                            }
                        }
                    }
                    b"AcqWave" => {
                        n_channels += 1;
                    }
                    b"ZDimensionParameters" => {
                        if let Some(nz) = attr_int(e, reader.decoder(), "number_of_slices") {
                            if nz <= 0 {
                                return Err(BioFormatsError::Format(format!(
                                    "InCell attribute number_of_slices must be positive, got {nz}"
                                )));
                            }
                            if m.do_z {
                                m.size_z = nz as u32;
                            } else {
                                m.size_z = 1;
                            }
                        } else {
                            m.size_z = 1;
                        }
                    }
                    b"Row" => {
                        let row = attr_positive_u32(e, reader.decoder(), "number")? as usize - 1;
                        if !m.plate_map.is_empty() && row >= m.well_rows {
                            return Err(BioFormatsError::Format(format!(
                                "InCell row {} is outside declared plate rows {}",
                                row + 1,
                                m.well_rows
                            )));
                        }
                        well_row = row;
                    }
                    b"Column" => {
                        let col = attr_positive_u32(e, reader.decoder(), "number")? as usize - 1;
                        if !m.plate_map.is_empty() && col >= m.well_cols {
                            return Err(BioFormatsError::Format(format!(
                                "InCell column {} is outside declared plate columns {}",
                                col + 1,
                                m.well_cols
                            )));
                        }
                        well_col = col;
                        if well_row < m.plate_map.len() && well_col < m.well_cols {
                            m.plate_map[well_row][well_col] = true;
                        }
                    }
                    b"Size" => {
                        m.image_width = attr_positive_u32(e, reader.decoder(), "width")?;
                        m.image_height = attr_positive_u32(e, reader.decoder(), "height")?;
                    }
                    b"NamingRows" => {
                        if let Some(begin) = attr_val(e, reader.decoder(), "begin") {
                            m.row_name = begin;
                        }
                    }
                    b"NamingColumns" => {
                        if let Some(begin) = attr_val(e, reader.decoder(), "begin") {
                            m.col_name = begin;
                        }
                    }
                    b"ObjectiveCalibration" => {
                        m.nominal_magnification = attr_f64(e, reader.decoder(), "magnification");
                        m.lens_na = attr_f64(e, reader.decoder(), "numerical_aperture");
                        m.physical_size_x = attr_f64(e, reader.decoder(), "pixel_width");
                        m.physical_size_y = attr_f64(e, reader.decoder(), "pixel_height");
                        // Java InCellHandler: refractive index plus the objective
                        // manufacturer/correction parsed from objective_name
                        // (tokens split on '_'; tokens[0] -> manufacturer,
                        // tokens[2] if present else "Other" -> correction).
                        m.refractive = attr_f64(e, reader.decoder(), "refractive_index");
                        if let Some(objective) = attr_val(e, reader.decoder(), "objective_name") {
                            let tokens: Vec<&str> = objective.split('_').collect();
                            m.objective_manufacturer = tokens.first().map(|s| s.to_string());
                            m.objective_correction = Some(
                                tokens
                                    .get(2)
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "Other".to_string()),
                            );
                        }
                    }
                    b"ExcitationFilter" => {
                        if let Some(w) = attr_f64(e, reader.decoder(), "wavelength") {
                            m.ex_waves.push(w);
                        }
                        // Java MinimalInCellHandler: exFilters.add(name).
                        if let Some(name) = attr_val(e, reader.decoder(), "name") {
                            m.ex_filters.push(name);
                        }
                    }
                    b"EmissionFilter" => {
                        if let Some(w) = attr_f64(e, reader.decoder(), "wavelength") {
                            m.em_waves.push(w);
                        }
                        if let Some(name) = attr_val(e, reader.decoder(), "name") {
                            // Java InCellHandler: channelNames.add(name);
                            // Java MinimalInCellHandler: emFilters.add(name).
                            m.channel_names.push(name.clone());
                            m.em_filters.push(name);
                        }
                    }
                    b"TimeSchedule" => {
                        m.do_t = attr_val(e, reader.decoder(), "enabled")
                            .map(|v| v == "true")
                            .unwrap_or(true);
                    }
                    b"Creation" => {
                        // Java InCellHandler: creationDate = date + "T" + time.
                        let date = attr_val(e, reader.decoder(), "date"); // yyyy-mm-dd
                        let time = attr_val(e, reader.decoder(), "time"); // hh:mm:ss
                        if let (Some(date), Some(time)) = (date, time) {
                            m.creation_date = Some(format!("{date}T{time}"));
                        }
                    }
                    b"Camera" => {
                        // Java InCellHandler: store.setDetectorModel(name, 0, 0).
                        m.detector_model = attr_val(e, reader.decoder(), "name");
                    }
                    b"Binning" => {
                        // Java InCellHandler: bin = getBinning(value).
                        m.bin = attr_val(e, reader.decoder(), "value");
                    }
                    b"Gain" => {
                        // Java InCellHandler: gain = parseDouble(value).
                        m.gain = attr_f64(e, reader.decoder(), "value");
                    }
                    b"FocusPosition" => {
                        // Java InCellHandler: zPosition = new Length(z, REFERENCEFRAME).
                        if let Some(z) = attr_f64(e, reader.decoder(), "z") {
                            z_position = Some(z);
                        }
                    }
                    b"Exposure" if open_image => {
                        // Java InCellHandler: exposure = time / 1000.
                        if let Some(t) = attr_f64(e, reader.decoder(), "time") {
                            exposure = Some(t / 1000.0);
                        }
                    }
                    b"PlateTemperature" => {
                        // Java InCellHandler: temperature = parseDouble(value).
                        m.temperature = attr_f64(e, reader.decoder(), "value");
                    }
                    _ => {}
                }
                if is_empty {
                    // Java SAX emits both startElement and endElement for
                    // self-closing elements; quick-xml reports only Empty.
                    match qname {
                        b"Image" => {
                            current_image_file = None;
                            open_image = false;
                        }
                        b"PlateMap" => {
                            if m.size_t == 0 {
                                m.size_t = 1;
                            }
                            if channels_per_timepoint.is_empty() {
                                channels_per_timepoint.push(m.size_c.max(1));
                            }
                            allocate_image_files(&mut m, &channels_per_timepoint);
                            allocated = true;
                        }
                        b"TimePoint" => {
                            if m.do_t {
                                channels_per_timepoint.push(n_channels);
                                n_channels = 0;
                            }
                        }
                        b"Times" => {
                            if channels_per_timepoint.is_empty() {
                                channels_per_timepoint.push(m.size_c.max(1));
                            }
                            for c in channels_per_timepoint.iter_mut() {
                                if *c == 0 {
                                    *c = m.size_c.max(1);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::End(ref e) => {
                let qname = e.name();
                match qname.as_ref() {
                    b"Image" => {
                        current_image_file = None;
                        // Java InCellHandler.endElement("Image"): img.deltaT =
                        // timestamp; img.exposure = exposure. Java writes these
                        // (and zPosition, at <Identifier>) to slot
                        // [t][z * sizeC + c], which disagrees with the
                        // [t][z + c * sizeZ] slot MinimalInCellHandler stored the
                        // image in, and sets zPosition before the image's own
                        // <FocusPosition> when that follows <Identifier>. Use the
                        // image's own slot and FocusPosition instead of copying
                        // those mismatches.
                        open_image = false;
                        if let Some((well, field, t, index)) = current_slot.take() {
                            if let Some(Some(plane)) = m
                                .image_files
                                .get_mut(well)
                                .and_then(|w| w.get_mut(field))
                                .and_then(|f| f.get_mut(t))
                                .and_then(|tp| tp.get_mut(index))
                            {
                                plane.delta_t = timestamp;
                                plane.exposure = exposure;
                                plane.z_position = z_position;
                            }
                        }
                    }
                    b"PlateMap" => {
                        // End of the plate map: allocate the imageFiles array now,
                        // mirroring Java MinimalInCellHandler.endElement.
                        if m.size_t == 0 {
                            m.size_t = 1;
                        }
                        if channels_per_timepoint.is_empty() {
                            channels_per_timepoint.push(m.size_c.max(1));
                        }
                        allocate_image_files(&mut m, &channels_per_timepoint);
                        allocated = true;
                    }
                    b"TimePoint" => {
                        if m.do_t {
                            channels_per_timepoint.push(n_channels);
                            n_channels = 0;
                        }
                    }
                    b"Times" => {
                        if channels_per_timepoint.is_empty() {
                            channels_per_timepoint.push(m.size_c.max(1));
                        }
                        for c in channels_per_timepoint.iter_mut() {
                            if *c == 0 {
                                *c = m.size_c.max(1);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if m.size_z == 0 {
        m.size_z = 1;
    }
    if m.size_c == 0 {
        m.size_c = 1;
    }
    if m.size_t == 0 {
        m.size_t = 1;
    }
    if m.field_count == 0 {
        m.field_count = 1;
    }
    if channels_per_timepoint.is_empty() {
        channels_per_timepoint.push(m.size_c.max(1));
    }
    m.channels_per_timepoint = channels_per_timepoint;
    // Java initFile: totalChannels = getSizeC().
    m.total_channels = m.size_c.max(1);
    if m.total_images == 0 {
        synthesize_incell_image_files(&mut m, &dir);
    }
    trim_empty_trailing_timepoints(&mut m);

    Ok(m)
}

fn trim_empty_trailing_timepoints(m: &mut InCellMeta) {
    let Some(first_well) = m.image_files.first() else {
        return;
    };
    let Some(first_field) = first_well.first() else {
        return;
    };

    for t in (0..first_field.len()).rev() {
        let all_null = m.image_files.iter().all(|well| {
            well.iter().all(|field| {
                field
                    .get(t)
                    .map(|timepoint| timepoint.iter().all(|plane| plane.is_none()))
                    .unwrap_or(true)
            })
        });
        if all_null && m.size_t > 0 {
            // Java InCellReader.initFile decrements SizeT for each trailing
            // timepoint where every well/field/plane slot is null.
            m.size_t -= 1;
        }
    }
}

/// Allocate the imageFiles[well][field][t][channels*z] structure.
fn allocate_image_files(m: &mut InCellMeta, channels_per_timepoint: &[u32]) {
    let wells = (m.well_rows * m.well_cols).max(1);
    let fields = m.field_count.max(1);
    let size_t = m.size_t.max(1) as usize;
    let size_z = m.size_z.max(1);
    m.image_files = (0..wells)
        .map(|_| {
            (0..fields)
                .map(|_| {
                    (0..size_t)
                        .map(|t| {
                            let channels = channels_per_timepoint
                                .get(t)
                                .copied()
                                .unwrap_or(m.size_c.max(1));
                            vec![None; (channels * size_z) as usize]
                        })
                        .collect()
                })
                .collect()
        })
        .collect();
}

fn incell_well_row_name(mut row: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (row % 26) as u8) as char);
        row /= 26;
        if row == 0 {
            break;
        }
        row -= 1;
    }
    chars.iter().rev().collect()
}

fn synthesize_incell_image_files(m: &mut InCellMeta, dir: &Path) {
    if m.image_files.is_empty() {
        let cpt = m.channels_per_timepoint.clone();
        allocate_image_files(m, &cpt);
    }

    let size_z = m.size_z.max(1);
    let size_c = m.size_c.max(1);
    let size_t = m.size_t.max(1);
    for row in 0..m.well_rows.max(1) {
        for col in 0..m.well_cols.max(1) {
            if row < m.plate_map.len() && col < m.plate_map[row].len() {
                // Java's totalImages == 0 fallback assumes the whole declared
                // plate is populated, then lets missing files remain blank.
                m.plate_map[row][col] = true;
            }
            let well = row * m.well_cols.max(1) + col;
            for field in 0..m.field_count.max(1) {
                for t in 0..size_t {
                    let channels = m
                        .channels_per_timepoint
                        .get(t as usize)
                        .copied()
                        .unwrap_or(size_c)
                        .min(size_c);
                    for c in 0..channels {
                        let Some(ex) = m.ex_filters.get(c as usize) else {
                            continue;
                        };
                        let Some(em) = m.em_filters.get(c as usize) else {
                            continue;
                        };
                        let filename = format!(
                            "{} - {}(fld {} wv {} - {}).tif",
                            incell_well_row_name(row),
                            col + 1,
                            field + 1,
                            ex,
                            em
                        );
                        let path = dir.join(filename);
                        let plane = ImagePlane {
                            filename: path.exists().then_some(path),
                            is_tiff: true,
                            in_index: true,
                            ..Default::default()
                        };
                        for z in 0..size_z {
                            let index = (z + c * size_z) as usize;
                            if let Some(slot) = m
                                .image_files
                                .get_mut(well)
                                .and_then(|w| w.get_mut(field))
                                .and_then(|f| f.get_mut(t as usize))
                                .and_then(|tp| tp.get_mut(index))
                            {
                                *slot = Some(plane.clone());
                            }
                        }
                    }
                }
            }
        }
    }
}

fn iter_image_planes(m: &InCellMeta) -> impl Iterator<Item = &ImagePlane> {
    m.image_files
        .iter()
        .flat_map(|well| well.iter())
        .flat_map(|field| field.iter())
        .flat_map(|timepoint| timepoint.iter())
        .filter_map(|plane| plane.as_ref())
}

fn validate_incell_companions(m: &InCellMeta) -> Result<()> {
    let mut has_existing_companion = false;
    let mut has_tiff_companion = false;
    let mut has_im_companion = false;
    for plane in iter_image_planes(m) {
        if plane.filename.is_some() {
            has_existing_companion = true;
            has_tiff_companion |= plane.is_tiff;
            has_im_companion |= !plane.is_tiff;
        }
    }
    if !has_existing_companion {
        return Err(BioFormatsError::UnsupportedFormat(
            "InCell XML/XDCE does not reference any existing companion image files; no TIFF image files found referenced in index".into(),
        ));
    }
    // Java opens only the first TIFF (in initFile) and never validates every
    // companion at open; build() reads the first TIFF's dimensions, and each
    // remaining file is opened lazily in open_bytes.
    if has_im_companion {
        if m.image_width == 0 || m.image_height == 0 {
            return Err(BioFormatsError::Format(
                "InCell .im companion metadata is missing positive image dimensions".into(),
            ));
        }
    }
    if !has_tiff_companion && !has_im_companion {
        return Err(BioFormatsError::UnsupportedFormat(
            "InCell XML/XDCE does not reference any supported companion image files".into(),
        ));
    }
    Ok(())
}

impl InCellReader {
    /// Build the series list and a flat per-series plane lookup from parsed metadata.
    fn build(&mut self, m: InCellMeta) -> Result<()> {
        let size_z = m.size_z.max(1);
        let size_c = m.size_c.max(1);
        let size_t = m.size_t.max(1);

        // Determine the ordered list of populated wells (matches getWellFromSeries).
        // Wells explicitly listed in <Exclude> are dropped, mirroring Java
        // InCellReader.java:477-498 where excluded wells are skipped when
        // computing seriesCount. We remove them from the well list entirely so
        // both the series count and the well->series mapping stay consistent.
        let mut plate_wells: Vec<(usize, usize)> = Vec::new();
        for row in 0..m.well_rows {
            for col in 0..m.well_cols {
                let populated = m
                    .plate_map
                    .get(row)
                    .and_then(|r| r.get(col))
                    .copied()
                    .unwrap_or(false);
                let excluded = m
                    .exclude
                    .get(row)
                    .and_then(|r| r.get(col))
                    .copied()
                    .unwrap_or(false);
                if populated && !excluded {
                    plate_wells.push((row, col));
                }
            }
        }
        if plate_wells.is_empty() {
            // No plate map: assume a single well at (0,0).
            plate_wells.push((0, 0));
        }
        let field_count = m.field_count.max(1);

        // Detect variable channels-per-timepoint (Java InCellReader.java:519-533).
        // When timepoints differ in channel count, each timepoint becomes its
        // own series with a per-series channel count.
        let channels_per_timepoint: Vec<u32> = if m.channels_per_timepoint.is_empty() {
            vec![size_c]
        } else {
            m.channels_per_timepoint.clone()
        };
        let one_timepoint_per_series = channels_per_timepoint.windows(2).any(|w| w[0] != w[1]);

        // Number of (well, field) combinations. Java primarily derives this
        // from the number of <Image> entries, so sparse plate maps do not
        // create extra blank series.
        let well_field_count = plate_wells.len() * field_count;
        // sizeT used for the channelsPerTimepoint index space. When timepoints
        // differ, Java indexes by channelsPerTimepoint.size(); otherwise sizeT.
        let cpt_len = channels_per_timepoint.len().max(1);
        let mut series_count = if one_timepoint_per_series {
            // Java: seriesCount = (totalImages / imageCount) * sizeT, where the
            // (totalImages/imageCount) factor is the number of well/field combos.
            well_field_count * size_t as usize
        } else {
            well_field_count
        };
        if m.total_images > 0 && (one_timepoint_per_series || !m.variable_z || !m.has_exclude) {
            let expected = if one_timepoint_per_series {
                let image_count: usize = channels_per_timepoint
                    .iter()
                    .map(|&c| c.max(1) as usize * size_z as usize)
                    .sum();
                if image_count > 0 {
                    (m.total_images / image_count) * size_t as usize
                } else {
                    0
                }
            } else {
                let image_count = (size_z as usize)
                    .saturating_mul(size_c as usize)
                    .saturating_mul(size_t as usize);
                if image_count > 0 {
                    m.total_images / image_count
                } else {
                    0
                }
            };
            if expected > 0 {
                series_count = series_count.min(expected);
            }
        }
        let active_wells = if series_count == 0 {
            0
        } else {
            let per_well = field_count * if one_timepoint_per_series { cpt_len } else { 1 };
            series_count.div_ceil(per_well.max(1))
        };
        plate_wells.truncate(active_wells.max(1).min(plate_wells.len()));

        // Determine pixel parameters from the first available TIFF plane.
        let mut size_x = m.image_width;
        let mut size_y = m.image_height;
        let mut pixel_type = PixelType::Uint16;
        let mut bits = 16u16;
        let mut little_endian = true;
        let mut is_tiff_first = false;

        'find: for well in &m.image_files {
            for field in well {
                for tp in field {
                    for p in tp.iter().flatten() {
                        if let Some(fname) = &p.filename {
                            if p.is_tiff {
                                // Java: tiffReader.setId(first file) -- a
                                // failure aborts initFile.
                                let mut tr = crate::tiff::TiffReader::new();
                                tr.set_id(fname).map_err(|e| {
                                    BioFormatsError::Format(format!(
                                        "InCell companion TIFF {} could not be initialized: {e}",
                                        fname.display()
                                    ))
                                })?;
                                let tm = tr.metadata();
                                size_x = tm.size_x;
                                size_y = tm.size_y;
                                pixel_type = tm.pixel_type;
                                bits = tm.bits_per_pixel;
                                little_endian = tm.is_little_endian;
                                is_tiff_first = true;
                                let _ = tr.close();
                                break 'find;
                            }
                        }
                    }
                }
            }
        }
        let _ = is_tiff_first;
        if size_x == 0 || size_y == 0 {
            return Err(BioFormatsError::Format(
                "InCell metadata is missing positive image dimensions".into(),
            ));
        }

        // Captured scalar metadata surfaced into each series' series_metadata.
        // These mirror the Java InCellHandler additions that have no dedicated
        // OmeMetadata field (refractive index, temperature, detector model,
        // binning/gain, acquisition date, total channels, variable-Z flag, and
        // the excitation/emission filter names).
        use crate::common::metadata::MetadataValue;
        let mut common_meta: Vec<(String, MetadataValue)> = Vec::new();
        common_meta.push(("format".to_string(), MetadataValue::String("InCell".into())));
        common_meta.push((
            "totalChannels".to_string(),
            MetadataValue::Int(m.total_channels as i64),
        ));
        common_meta.push((
            "variableZ".to_string(),
            MetadataValue::String(m.variable_z.to_string()),
        ));
        if let Some(v) = m.refractive {
            common_meta.push(("refractiveIndex".to_string(), MetadataValue::Float(v)));
        }
        if let Some(v) = m.temperature {
            common_meta.push(("plateTemperature".to_string(), MetadataValue::Float(v)));
        }
        if let Some(v) = m.gain {
            common_meta.push(("gain".to_string(), MetadataValue::Float(v)));
        }
        if let Some(s) = &m.bin {
            common_meta.push(("binning".to_string(), MetadataValue::String(s.clone())));
        }
        if let Some(s) = &m.detector_model {
            common_meta.push((
                "detectorModel".to_string(),
                MetadataValue::String(s.clone()),
            ));
        }
        if let Some(s) = &m.creation_date {
            common_meta.push(("creationDate".to_string(), MetadataValue::String(s.clone())));
        }
        for (i, f) in m.ex_filters.iter().enumerate() {
            common_meta.push((
                format!("excitationFilter {i}"),
                MetadataValue::String(f.clone()),
            ));
        }
        for (i, f) in m.em_filters.iter().enumerate() {
            common_meta.push((
                format!("emissionFilter {i}"),
                MetadataValue::String(f.clone()),
            ));
        }

        // Build per-series metadata and the flat plane lookup.
        let mut series = Vec::with_capacity(series_count);
        let mut image_files = Vec::with_capacity(series_count);
        for s in 0..series_count {
            // Map the series index to (well, field, timepoint range) following
            // Java getWellFromSeries / getFieldFromSeries / openBytes.
            let (well_idx, field, series_size_c, series_size_t, t_base) =
                if one_timepoint_per_series {
                    // Each timepoint is its own series: series order is well-major,
                    // then field, then timepoint (fastest). See Java lines 519-552,
                    // 807-829: getFieldFromSeries divides by channelsPerTimepoint.size().
                    let s2 = s / cpt_len;
                    let timepoint = s % cpt_len;
                    let (well, fld) =
                        series_to_well_field(s2, &plate_wells, field_count, m.well_cols);
                    let c = channels_per_timepoint
                        .get(timepoint)
                        .copied()
                        .unwrap_or(size_c);
                    (well, fld, c, 1u32, timepoint as u32)
                } else {
                    let (well, fld) =
                        series_to_well_field(s, &plate_wells, field_count, m.well_cols);
                    (well, fld, size_c, size_t, 0u32)
                };

            let meta_map: HashMap<String, MetadataValue> = common_meta.iter().cloned().collect();
            let meta = ImageMetadata {
                size_x,
                size_y,
                size_z,
                size_c: series_size_c,
                size_t: series_size_t,
                pixel_type,
                bits_per_pixel: (bits),
                image_count: size_z * series_size_c * series_size_t,
                dimension_order: DimensionOrder::XYZCT,
                is_rgb: false,
                is_interleaved: false,
                is_indexed: false,
                is_little_endian: little_endian,
                resolution_count: 1,
                thumbnail: false,
                false_color: true,
                series_metadata: meta_map,
                lookup_table: None,
                modulo_z: None,
                modulo_c: None,
                modulo_t: None,
            };
            series.push(meta);

            // Flatten imageFiles[well][field][t][z+c*sizeZ] into XYZCT plane order.
            // For oneTimepointPerSeries the series carries a single timepoint
            // (t_base) and series_size_t == 1.
            let mut planes =
                vec![ImagePlane::default(); (size_z * series_size_c * series_size_t) as usize];
            if let Some(well) = m.image_files.get(well_idx) {
                if let Some(field_planes) = well.get(field) {
                    for t in 0..series_size_t {
                        let src_t = (t_base + t) as usize;
                        let tp = field_planes.get(src_t);
                        for c in 0..series_size_c {
                            for z in 0..size_z {
                                let src_index = (z + c * size_z) as usize;
                                let dst = (z + c * size_z + t * size_z * series_size_c) as usize;
                                if let Some(Some(p)) =
                                    tp.and_then(|tp| tp.get(src_index)).map(|p| p.as_ref())
                                {
                                    planes[dst] = p.clone();
                                }
                            }
                        }
                    }
                }
            }
            image_files.push(planes);
        }

        self.hcs = HcsMeta {
            well_rows: m.well_rows,
            well_cols: m.well_cols,
            plate_name: m.plate_name.clone(),
            row_name: m.row_name.clone(),
            col_name: m.col_name.clone(),
            channel_names: m.channel_names.clone(),
            em_waves: m.em_waves.clone(),
            ex_waves: m.ex_waves.clone(),
            nominal_magnification: m.nominal_magnification,
            lens_na: m.lens_na,
            objective_manufacturer: m.objective_manufacturer.clone(),
            objective_correction: m.objective_correction.clone(),
            physical_size_x: m.physical_size_x,
            physical_size_y: m.physical_size_y,
            detector_model: m.detector_model.clone(),
            bin: m.bin.clone(),
            gain: m.gain,
            creation_date: m.creation_date.clone(),
            pos_x: m.pos_x.clone(),
            pos_y: m.pos_y.clone(),
            refractive: m.refractive,
            temperature: m.temperature,
        };

        self.series = series;
        self.image_files = image_files;
        self.field_count = field_count;
        self.plate_wells = plate_wells;
        self.channels_per_timepoint = channels_per_timepoint;
        self.one_timepoint_per_series = one_timepoint_per_series;
        Ok(())
    }
}

/// Map a flat series index to (well array index, field), matching Java
/// getWellFromSeries / getFieldFromSeries for the uniform case.
fn series_to_well_field(
    series: usize,
    plate_wells: &[(usize, usize)],
    field_count: usize,
    well_cols: usize,
) -> (usize, usize) {
    let well_ordinal = series / field_count;
    let field = series % field_count;
    let (row, col) = plate_wells.get(well_ordinal).copied().unwrap_or((0, 0));
    (row * well_cols.max(1) + col, field)
}

fn read_incell_im_plane(path: &Path, plane_bytes: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = crate::common::io::InputFile::open(path)?;
    let len = f.len()?;
    let mut buf = vec![0u8; plane_bytes];

    // Java InCellReader only seeks past the 128-byte .im header when the file is
    // larger than the expected plane payload. Shorter/equal files leave the
    // caller's zero-filled buffer unchanged.
    if len <= plane_bytes as u64 {
        return Ok(buf);
    }

    let offset = 128u64;
    let end = offset
        .checked_add(plane_bytes as u64)
        .ok_or_else(|| BioFormatsError::InvalidData("InCell .im plane offset overflows".into()))?;
    if end > len {
        return Err(BioFormatsError::InvalidData(format!(
            "InCell .im plane exceeds file length: need bytes {offset}..{end}, file length {len}"
        )));
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(BioFormatsError::Io)?;
    f.read_exact(&mut buf).map_err(BioFormatsError::Io)?;
    Ok(buf)
}

impl FormatReader for InCellReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if matches!(ext.as_deref(), Some("xdce")) {
            return true;
        }
        if matches!(ext.as_deref(), Some("xml")) {
            if let Ok(data) = crate::common::io::read(path) {
                let snippet = std::str::from_utf8(&data[..data.len().min(512)]).unwrap_or("");
                return snippet.contains("<InCell") || snippet.contains("xdce");
            }
        }
        false
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        let snippet = std::str::from_utf8(&header[..header.len().min(2048)]).unwrap_or("");
        snippet.contains("IN Cell Analyzer") || snippet.contains("Cytell")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let m = parse_incell_xml(path)?;
        validate_incell_companions(&m)?;
        self.build(m)?;
        if self.series.is_empty() {
            return Err(BioFormatsError::UnsupportedFormat(
                "InCell XML/XDCE produced no series".into(),
            ));
        }
        self.path = Some(path.to_path_buf());
        self.current_series = 0;
        self.tiff_loaded = false;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.series.clear();
        self.image_files.clear();
        self.plate_wells.clear();
        self.channels_per_timepoint.clear();
        self.one_timepoint_per_series = false;
        self.field_count = 1;
        self.current_series = 0;
        self.hcs = HcsMeta::default();
        if self.tiff_loaded {
            let _ = self.tiff_reader.close();
            self.tiff_loaded = false;
        }
        Ok(())
    }

    fn series_count(&self) -> usize {
        self.series.len()
    }

    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.series.is_empty() {
            Err(BioFormatsError::NotInitialized)
        } else if s >= self.series.len() {
            Err(BioFormatsError::SeriesOutOfRange(s))
        } else {
            self.current_series = s;
            Ok(())
        }
    }

    fn series(&self) -> usize {
        self.current_series
    }

    fn metadata(&self) -> &ImageMetadata {
        self.series
            .get(self.current_series)
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self
            .series
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?;
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let plane_bytes =
            meta.size_x as usize * meta.size_y as usize * meta.pixel_type.bytes_per_sample();
        let size_z = meta.size_z.max(1);

        let plane = self
            .image_files
            .get(self.current_series)
            .and_then(|p| p.get(plane_index as usize))
            .cloned()
            .unwrap_or_default();

        // Resolve the plane to read. When the requested plane is missing and it
        // is a Z>0 section, duplicate the corresponding Z=0 plane (Java
        // InCellReader.java:208-213, duplicatePlanes() defaults to true).
        // Java checks `imageFiles[...] == null`: a listed image whose file is
        // missing returns the blank buffer rather than the Z=0 section.
        let plane = if !plane.in_index {
            let z = plane_index % size_z;
            if z > 0 {
                let z0_index = plane_index - z;
                self.image_files
                    .get(self.current_series)
                    .and_then(|p| p.get(z0_index as usize))
                    .cloned()
                    .unwrap_or_default()
            } else {
                plane
            }
        } else {
            plane
        };

        let Some(tiff_path) = plane.filename else {
            // Missing plane (and no Z=0 fallback): return zero-filled.
            // Java returns the unmodified (zeroed) buffer.
            return Ok(vec![0u8; plane_bytes]);
        };

        if plane.is_tiff {
            if self.tiff_loaded {
                let _ = self.tiff_reader.close();
            }
            self.tiff_reader.set_id(&tiff_path)?;
            self.tiff_loaded = true;
            return self.tiff_reader.open_bytes(0);
        }

        read_incell_im_plane(&tiff_path, plane_bytes)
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
        let meta = self
            .series
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?;
        crop_full_plane("InCell", &full, meta, 1, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self
            .series
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?;
        let tw = meta.size_x.min(256);
        let th = meta.size_y.min(256);
        let tx = (meta.size_x - tw) / 2;
        let ty = (meta.size_y - th) / 2;
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    /// Build the OME HCS metadata: one Plate with Wells/WellSamples mapping each
    /// series (well/field combination) to an Image, plus per-image channel and
    /// physical-size metadata. Mirrors `InCellReader.populateMetadataStore`.
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        if self.series.is_empty() {
            return None;
        }
        let h = &self.hcs;
        let series_count = self.series.len();
        let field_count = self.field_count.max(1);
        let well_cols = h.well_cols.max(1);

        // A single instrument with one objective is shared by all images when
        // the objective calibration was present (mirrors Java InCellReader).
        let has_objective = h.nominal_magnification.is_some() || h.lens_na.is_some();
        // Java always creates a Detector and sets DetectorSettings (gain/binning)
        // per channel; surface a detector when any detector data is present.
        let has_detector = h.detector_model.is_some() || h.gain.is_some() || h.bin.is_some();
        let has_instrument = has_objective || has_detector;
        let instruments = if has_instrument {
            let objectives = if has_objective {
                vec![OmeObjective {
                    id: Some(create_lsid("Objective", &[0, 0])),
                    nominal_magnification: h.nominal_magnification,
                    lens_na: h.lens_na,
                    // Java sets immersion "Other" plus manufacturer/correction
                    // parsed from objective_name.
                    immersion: Some("Other".to_string()),
                    manufacturer: h.objective_manufacturer.clone(),
                    correction: h.objective_correction.clone(),
                    ..Default::default()
                }]
            } else {
                Vec::new()
            };
            let detectors = if has_detector {
                vec![OmeDetector {
                    id: Some(create_lsid("Detector", &[0, 0])),
                    model: h.detector_model.clone(),
                    // Java sets detector type "Other".
                    detector_type: Some("Other".to_string()),
                    ..Default::default()
                }]
            } else {
                Vec::new()
            };
            vec![OmeInstrument {
                id: Some(create_lsid("Instrument", &[0])),
                objectives,
                detectors,
                ..Default::default()
            }]
        } else {
            Vec::new()
        };

        // Per-series OmeImage (name, physical size, channels).
        let mut images: Vec<OmeImage> = Vec::with_capacity(series_count);
        // Under oneTimepointPerSeries, the series index is divided by the number
        // of timepoints before deriving the well/field (Java getWellFromSeries /
        // getFieldFromSeries, lines 807-829).
        let total_timepoints = if self.one_timepoint_per_series {
            self.channels_per_timepoint.len().max(1)
        } else {
            1
        };
        for s in 0..series_count {
            let well_field = s / total_timepoints;
            let well_ordinal = well_field / field_count;
            let field = well_field % field_count;
            let (well_row, well_col) = h_well_coords(self, well_ordinal);

            // Well label, mirroring the Java row/column naming logic.
            let row_label = format_well_label(&h.row_name, well_row);
            let col_label = format_well_label(&h.col_name, well_col);
            let mut name = format!("Well {}-{}, Field #{}", row_label, col_label, field + 1);
            // Java: timepoint = oneTimepointPerSeries ? (i % totalTimepoints) + 1
            // : -1; appended to the image name when >= 0.
            if self.one_timepoint_per_series {
                name.push_str(&format!(", Timepoint #{}", s % total_timepoints + 1));
            }

            // Per-series channel count (varies under oneTimepointPerSeries).
            let size_c = self.series.get(s).map(|m| m.size_c).unwrap_or(1) as usize;
            let mut channels = Vec::with_capacity(size_c);
            for q in 0..size_c {
                channels.push(OmeChannel {
                    name: h.channel_names.get(q).cloned(),
                    samples_per_pixel: 1,
                    color: None,
                    emission_wavelength: h.em_waves.get(q).copied(),
                    excitation_wavelength: h.ex_waves.get(q).copied(),
                    // Java sets DetectorSettings (ID + optional gain/binning) on
                    // every channel when a detector exists.
                    detector_ref: if has_detector {
                        Some(create_lsid("Detector", &[0, 0]))
                    } else {
                        None
                    },
                    detector_settings_gain: if has_detector { h.gain } else { None },
                    detector_settings_binning: if has_detector { h.bin.clone() } else { None },
                    ..Default::default()
                });
            }

            let mut planes = Vec::new();
            if let Some(meta) = self.series.get(s) {
                planes.reserve(meta.image_count as usize);
                for plane_index in 0..meta.image_count {
                    let (the_z, the_c, the_t) = match meta.dimension_order {
                        DimensionOrder::XYZCT => (
                            plane_index % meta.size_z.max(1),
                            (plane_index / meta.size_z.max(1)) % meta.size_c.max(1),
                            plane_index / (meta.size_z.max(1) * meta.size_c.max(1)),
                        ),
                        DimensionOrder::XYZTC => (
                            plane_index % meta.size_z.max(1),
                            plane_index / (meta.size_z.max(1) * meta.size_t.max(1)),
                            (plane_index / meta.size_z.max(1)) % meta.size_t.max(1),
                        ),
                        DimensionOrder::XYCZT => (
                            (plane_index / meta.size_c.max(1)) % meta.size_z.max(1),
                            plane_index % meta.size_c.max(1),
                            plane_index / (meta.size_c.max(1) * meta.size_z.max(1)),
                        ),
                        DimensionOrder::XYCTZ => (
                            plane_index / (meta.size_c.max(1) * meta.size_t.max(1)),
                            plane_index % meta.size_c.max(1),
                            (plane_index / meta.size_c.max(1)) % meta.size_t.max(1),
                        ),
                        DimensionOrder::XYTZC => (
                            (plane_index / meta.size_t.max(1)) % meta.size_z.max(1),
                            plane_index / (meta.size_t.max(1) * meta.size_z.max(1)),
                            plane_index % meta.size_t.max(1),
                        ),
                        DimensionOrder::XYTCZ => (
                            plane_index / (meta.size_t.max(1) * meta.size_c.max(1)),
                            (plane_index / meta.size_t.max(1)) % meta.size_c.max(1),
                            plane_index % meta.size_t.max(1),
                        ),
                    };
                    let mut plane = OmePlane {
                        the_z,
                        the_c,
                        the_t,
                        ..Default::default()
                    };
                    // Java PlaneTiming loop: for each non-null Image set
                    // DeltaT/ExposureTime (seconds) and PositionX/Y (posX/posY of
                    // the field) and PositionZ, all in reference-frame units.
                    if let Some(img) = self
                        .image_files
                        .get(s)
                        .and_then(|p| p.get(plane_index as usize))
                        .filter(|img| img.in_index)
                    {
                        plane.delta_t = img.delta_t;
                        plane.exposure_time = img.exposure;
                        plane.position_x = h.pos_x.get(&field).copied();
                        plane.position_y = h.pos_y.get(&field).copied();
                        plane.position_z = img.z_position;
                        let rf = || Some("reference frame".to_string());
                        if plane.position_x.is_some() {
                            plane.position_x_unit = rf();
                        }
                        if plane.position_y.is_some() {
                            plane.position_y_unit = rf();
                        }
                        if plane.position_z.is_some() {
                            plane.position_z_unit = rf();
                        }
                    }
                    planes.push(plane);
                }
            }

            images.push(OmeImage {
                name: Some(name),
                // Java: store.setImageAcquisitionDate(creationDate).
                acquisition_date: h.creation_date.clone(),
                physical_size_x: h.physical_size_x.filter(|&v| v > 0.0),
                physical_size_y: h.physical_size_y.filter(|&v| v > 0.0),
                channels,
                planes,
                instrument_ref: if has_instrument { Some(0) } else { None },
                objective_ref: if has_objective { Some(0) } else { None },
                // Java: setObjectiveSettingsRefractiveIndex(refractive, i) and
                // setImagingEnvironmentTemperature(temperature, i).
                objective_settings_refractive_index: h.refractive,
                imaging_environment_temperature: h.temperature,
                ..Default::default()
            });
        }

        // Build the Plate -> Wells -> WellSamples structure.
        // Wells are indexed by their ordinal in plate_wells (the populated wells).
        let mut wells: Vec<OmeWell> = Vec::with_capacity(self.plate_wells.len());
        // InCellReader.java:620-626
        let mut plate_acquisition = OmePlateAcquisition {
            id: Some(create_lsid("PlateAcquisition", &[0, 0])),
            // FormatTools.getMaxFieldCount(fieldCount)
            maximum_field_count: (self.field_count > 0).then_some(self.field_count as u32),
            ..Default::default()
        };
        // setPlateAcquisitionWellSampleRef(wellSampleID, 0, 0, i), in series order.
        let mut well_sample_refs: Vec<(usize, String)> = Vec::with_capacity(series_count);
        for (well_ordinal, &(well_row, well_col)) in self.plate_wells.iter().enumerate() {
            let mut well_samples = Vec::with_capacity(field_count * total_timepoints);
            // Each (field, timepoint) maps to one series under oneTimepointPerSeries;
            // otherwise total_timepoints is 1 and this reduces to one per field.
            let mut sample = 0usize;
            for field in 0..field_count {
                for tp in 0..total_timepoints {
                    let series = (well_ordinal * field_count + field) * total_timepoints + tp;
                    if series >= series_count {
                        continue;
                    }
                    well_sample_refs.push((
                        series,
                        create_lsid("WellSample", &[0, well_ordinal, sample]),
                    ));
                    well_samples.push(OmeWellSample {
                        id: Some(create_lsid("WellSample", &[0, well_ordinal, sample])),
                        index: series as u32,
                        image_ref: Some(series),
                        position_x: h.pos_x.get(&field).copied(),
                        position_y: h.pos_y.get(&field).copied(),
                        // posX/posY: new Length(x, UNITS.REFERENCEFRAME)
                        position_x_unit: h
                            .pos_x
                            .contains_key(&field)
                            .then(|| "reference frame".to_string()),
                        position_y_unit: h
                            .pos_y
                            .contains_key(&field)
                            .then(|| "reference frame".to_string()),
                    });
                    sample += 1;
                }
            }
            wells.push(OmeWell {
                id: Some(create_lsid("Well", &[0, well_ordinal])),
                row: well_row as u32,
                column: well_col as u32,
                well_samples,
            });
        }
        let _ = well_cols;
        well_sample_refs.sort_by_key(|(series, _)| *series);
        plate_acquisition.well_sample_refs =
            well_sample_refs.into_iter().map(|(_, id)| id).collect();

        let plate = OmePlate {
            id: Some(create_lsid("Plate", &[0])),
            name: if h.plate_name.is_empty() {
                None
            } else {
                Some(h.plate_name.clone())
            },
            // InCellReader.java:603-606, 615-616:
            // Character.isDigit(rowName.charAt(0)) ? "Number" : "Letter"
            row_naming_convention: Some(
                if h.row_name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
                {
                    "number"
                } else {
                    "letter"
                }
                .to_string(),
            ),
            column_naming_convention: Some(
                if h.col_name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
                {
                    "number"
                } else {
                    "letter"
                }
                .to_string(),
            ),
            rows: h.well_rows as u32,
            columns: h.well_cols as u32,
            // InCellReader.java:809-810 (inside the non-MINIMUM block; this
            // reader has no metadata-level switch):
            // setPlateWellOriginX/Y(new Length(0.5, UNITS.MICROMETER), 0).
            well_origin_x: Some(0.5),
            well_origin_y: Some(0.5),
            well_origin_x_unit: Some("µm".to_string()),
            well_origin_y_unit: Some("µm".to_string()),
            wells,
            plate_acquisitions: vec![plate_acquisition],
            ..Default::default()
        };

        Some(OmeMetadata {
            images,
            instruments,
            plates: vec![plate],
            ..Default::default()
        })
    }
}

/// Coordinates of the n-th populated well (matches `plate_wells` ordering).
fn h_well_coords(reader: &InCellReader, well_ordinal: usize) -> (usize, usize) {
    reader
        .plate_wells
        .get(well_ordinal)
        .copied()
        .unwrap_or((0, 0))
}

/// Format a well row/column label from a naming string such as "A" or "1",
/// offset by `index`. Mirrors the Java InCellReader naming logic: the last
/// character is treated as the base; if it is a digit, add `index`
/// numerically, otherwise advance the character.
fn format_well_label(naming: &str, index: usize) -> String {
    if naming.is_empty() {
        return (index + 1).to_string();
    }
    let Some(last) = naming.chars().last() else {
        return (index + 1).to_string();
    };
    let prefix: String = naming.chars().take(naming.chars().count() - 1).collect();
    if last.is_ascii_digit() {
        let base = last.to_digit(10).unwrap_or(0) as usize;
        format!("{}{}", prefix, index + base)
    } else {
        let ch = (last as u8).wrapping_add(index as u8) as char;
        format!("{}{}", prefix, ch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "bioformats_incell_test_{}_{}_{}",
            std::process::id(),
            nanos,
            name
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn initialized_reader() -> InCellReader {
        let mut reader = InCellReader::new();
        reader.series.push(ImageMetadata {
            size_x: 2,
            size_y: 2,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 1,
            ..Default::default()
        });
        reader.image_files.push(vec![ImagePlane::default()]);
        reader
    }

    #[test]
    fn open_bytes_region_rejects_out_of_bounds_without_panicking() {
        let mut reader = initialized_reader();

        let err = reader.open_bytes_region(0, 1, 0, 2, 1).unwrap_err();

        assert!(
            err.to_string().contains("outside image bounds"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn open_bytes_region_crops_missing_plane_zero_buffer() {
        let mut reader = initialized_reader();

        let crop = reader.open_bytes_region(0, 1, 0, 1, 2).unwrap();

        assert_eq!(crop, vec![0, 0]);
    }

    #[test]
    fn incell_im_file_no_larger_than_plane_returns_zero_buffer_like_java() {
        let dir = temp_dir("short_im_zero");
        let im = dir.join("plane.im");
        std::fs::write(&im, [1u8; 8]).unwrap();

        assert_eq!(read_incell_im_plane(&im, 8).unwrap(), vec![0u8; 8]);

        let mut meta = InCellMeta {
            image_width: 2,
            image_height: 2,
            image_files: vec![vec![vec![vec![Some(ImagePlane {
                filename: Some(im),
                is_tiff: false,
                ..Default::default()
            })]]]],
            ..Default::default()
        };
        meta.plate_map = vec![vec![true]];
        validate_incell_companions(&meta).unwrap();
    }

    #[test]
    fn incell_rejects_companion_filename_that_escapes_directory() {
        for (name, filename) in [
            ("relative", "../outside.tif".to_string()),
            (
                "absolute",
                std::env::temp_dir()
                    .join("outside.tif")
                    .display()
                    .to_string(),
            ),
        ] {
            let dir = temp_dir(&format!("escape_{name}"));
            let xml = dir.join("plate.xdce");
            std::fs::write(
                &xml,
                format!(
                    r#"<InCell><Image filename="{filename}"><Identifier field_index="0" z_index="0" wave_index="0" time_index="0"/></Image></InCell>"#
                ),
            )
            .unwrap();

            let err = match parse_incell_xml(&xml) {
                Ok(_) => panic!("{name}: escaped InCell companion unexpectedly parsed"),
                Err(err) => err,
            };
            assert!(
                err.to_string().contains("escapes image directory"),
                "{name}: unexpected error: {err}"
            );
        }
    }

    #[test]
    fn incell_accepts_confined_relative_companion_filename() {
        let dir = temp_dir("relative_ok");
        let image_dir = dir.join("Images");
        std::fs::create_dir_all(&image_dir).unwrap();
        let image = image_dir.join("a.tif");
        std::fs::write(&image, []).unwrap();
        let xml = dir.join("plate.xdce");
        std::fs::write(
            &xml,
            r#"<InCell><Image filename="Images/a.tif"><Identifier field_index="0" z_index="0" wave_index="0" time_index="0"/></Image></InCell>"#,
        )
        .unwrap();

        let meta = parse_incell_xml(&xml).unwrap();
        let plane = meta.image_files[0][0][0][0].as_ref().unwrap();

        assert_eq!(plane.filename.as_ref(), Some(&image));
        assert!(plane.is_tiff);
    }

    #[test]
    fn incell_exclude_drops_well_from_series() {
        // 1x2 plate, both wells populated; well (row 1, col 2) is excluded.
        // Exclude attributes are 1-indexed, matching Java InCellReader.
        let xml = r#"<InCell>
            <Plate rows="1" columns="2"/>
            <Exclude row="1" col="2"/>
            <Row number="1"><Column number="1"/></Row>
            <Row number="1"><Column number="2"/></Row>
        </InCell>"#;
        let m = {
            let dir = temp_dir("exclude");
            let path = dir.join("plate.xdce");
            std::fs::write(&path, xml).unwrap();
            parse_incell_xml(&path).unwrap()
        };
        // Both wells are populated in the plate map.
        assert!(m.plate_map[0][0]);
        assert!(m.plate_map[0][1]);
        // Only the second well (1-indexed row=1,col=2) is excluded.
        assert!(!m.exclude[0][0]);
        assert!(m.exclude[0][1]);
    }

    #[test]
    fn incell_sparse_plate_map_does_not_create_extra_blank_series() {
        let dir = temp_dir("sparse_plate_series");
        std::fs::write(dir.join("plane.im"), []).unwrap();
        let path = dir.join("plate.xdce");
        std::fs::write(
            &path,
            r#"<InCell>
                <Plate rows="1" columns="2"/>
                <Size width="2" height="1"/>
                <Wavelength fusion_wave="false" imaging_mode="2-D"/>
                <PlateMap>
                    <Row number="1"><Column number="1"/><Column number="2"/></Row>
                </PlateMap>
                <Image filename="plane.im">
                    <Identifier field_index="0" z_index="0" wave_index="0" time_index="0"/>
                </Image>
            </InCell>"#,
        )
        .unwrap();

        let meta = parse_incell_xml(&path).unwrap();
        let mut reader = InCellReader::new();
        reader.build(meta).unwrap();

        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.plate_wells, vec![(0, 0)]);
    }

    #[test]
    fn incell_variable_z_keeps_java_series_count_despite_plane_count_cap() {
        let mut meta = InCellMeta {
            well_rows: 1,
            well_cols: 2,
            field_count: 1,
            size_z: 2,
            size_c: 2,
            size_t: 1,
            image_width: 1,
            image_height: 1,
            plate_map: vec![vec![true, true]],
            image_files: vec![
                vec![vec![vec![
                    Some(ImagePlane::default()),
                    None,
                    Some(ImagePlane::default()),
                    None,
                ]]],
                vec![vec![vec![
                    Some(ImagePlane::default()),
                    None,
                    Some(ImagePlane::default()),
                    None,
                ]]],
            ],
            total_images: 4,
            channels_per_timepoint: vec![2],
            variable_z: true,
            has_exclude: true,
            ..Default::default()
        };
        meta.total_channels = meta.size_c;

        let mut reader = InCellReader::new();
        reader.build(meta).unwrap();

        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.plate_wells, vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn incell_variable_z_without_exclude_uses_java_image_count_series() {
        let mut meta = InCellMeta {
            well_rows: 1,
            well_cols: 2,
            field_count: 1,
            size_z: 2,
            size_c: 2,
            size_t: 1,
            image_width: 1,
            image_height: 1,
            plate_map: vec![vec![true, true]],
            image_files: vec![
                vec![vec![vec![
                    Some(ImagePlane::default()),
                    None,
                    Some(ImagePlane::default()),
                    None,
                ]]],
                vec![vec![vec![
                    Some(ImagePlane::default()),
                    None,
                    Some(ImagePlane::default()),
                    None,
                ]]],
            ],
            total_images: 4,
            channels_per_timepoint: vec![2],
            variable_z: true,
            ..Default::default()
        };
        meta.total_channels = meta.size_c;

        let mut reader = InCellReader::new();
        reader.build(meta).unwrap();

        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.plate_wells, vec![(0, 0)]);
    }

    #[test]
    fn incell_parses_acquisition_environment_and_detector_fields() {
        // Mirrors the Java InCellHandler element parsing for the newly captured
        // data fields: Creation date, ObjectiveCalibration (refractive index +
        // objective_name -> manufacturer/correction), Camera, Binning, Gain,
        // PlateTemperature, and the excitation/emission filter names.
        let xml = r#"<InCell>
            <Plate rows="1" columns="1"/>
            <Creation date="2017-01-02" time="03:04:05"/>
            <ObjectiveCalibration magnification="40" numerical_aperture="0.95"
                pixel_width="0.25" pixel_height="0.25" refractive_index="1.33"
                objective_name="Nikon_40x_PlanApo"/>
            <Camera name="ORCA"/>
            <Binning value="2x2"/>
            <Gain value="1.5"/>
            <PlateTemperature value="37.0"/>
            <ExcitationFilter name="Ex1" wavelength="488"/>
            <EmissionFilter name="Em1" wavelength="525"/>
            <Row number="1"><Column number="1"/></Row>
        </InCell>"#;
        let m = {
            let dir = temp_dir("acq_env");
            let path = dir.join("plate.xdce");
            std::fs::write(&path, xml).unwrap();
            parse_incell_xml(&path).unwrap()
        };
        assert_eq!(m.creation_date.as_deref(), Some("2017-01-02T03:04:05"));
        assert_eq!(m.refractive, Some(1.33));
        assert_eq!(m.objective_manufacturer.as_deref(), Some("Nikon"));
        assert_eq!(m.objective_correction.as_deref(), Some("PlanApo"));
        assert_eq!(m.detector_model.as_deref(), Some("ORCA"));
        assert_eq!(m.bin.as_deref(), Some("2x2"));
        assert_eq!(m.gain, Some(1.5));
        assert_eq!(m.temperature, Some(37.0));
        assert_eq!(m.total_channels, 1);
        // Filter names captured separately from wavelengths and channel names.
        assert_eq!(m.ex_filters, vec!["Ex1".to_string()]);
        assert_eq!(m.em_filters, vec!["Em1".to_string()]);
        assert_eq!(m.channel_names, vec!["Em1".to_string()]);
        assert_eq!(m.ex_waves, vec![488.0]);
        assert_eq!(m.em_waves, vec![525.0]);
    }

    #[test]
    fn incell_objective_correction_defaults_to_other_when_name_has_few_tokens() {
        // Java: correction = tokens.length > 2 ? tokens[2] : "Other".
        let xml = r#"<InCell>
            <Plate rows="1" columns="1"/>
            <ObjectiveCalibration magnification="20" numerical_aperture="0.5"
                objective_name="Leica"/>
            <Row number="1"><Column number="1"/></Row>
        </InCell>"#;
        let m = {
            let dir = temp_dir("obj_other");
            let path = dir.join("plate.xdce");
            std::fs::write(&path, xml).unwrap();
            parse_incell_xml(&path).unwrap()
        };
        assert_eq!(m.objective_manufacturer.as_deref(), Some("Leica"));
        assert_eq!(m.objective_correction.as_deref(), Some("Other"));
    }

    #[test]
    fn incell_variable_z_set_for_mixed_imaging_modes() {
        // Two channels with different imaging modes -> variableZ true
        // (Java MinimalInCellHandler: is3D != doZ && sizeC > 1).
        let xml = r#"<InCell>
            <Plate rows="1" columns="1"/>
            <Wavelength fusion_wave="false" imaging_mode="3-D"/>
            <Wavelength fusion_wave="false" imaging_mode="2-D"/>
            <Row number="1"><Column number="1"/></Row>
        </InCell>"#;
        let m = {
            let dir = temp_dir("variable_z");
            let path = dir.join("plate.xdce");
            std::fs::write(&path, xml).unwrap();
            parse_incell_xml(&path).unwrap()
        };
        assert!(m.variable_z);
    }

    #[test]
    fn incell_empty_timepoints_run_end_element_bookkeeping() {
        // Java SAX calls both startElement and endElement for <TimePoint/>.
        // quick-xml reports Event::Empty, so the parser must still append a
        // channelsPerTimepoint entry for each self-closing timepoint.
        let dir = temp_dir("empty_timepoints");
        std::fs::write(dir.join("plane0.tif"), []).unwrap();
        std::fs::write(dir.join("plane1.tif"), []).unwrap();
        let xml = r#"<InCell>
            <Plate rows="1" columns="1"/>
            <Wavelength fusion_wave="false" imaging_mode="2-D"/>
            <Wavelength fusion_wave="false" imaging_mode="2-D"/>
            <Times>
                <TimePoint/>
                <TimePoint/>
            </Times>
            <PlateMap><Row number="1"><Column number="1"/></Row></PlateMap>
            <Image filename="plane0.tif">
                <Identifier field_index="0" z_index="0" wave_index="0" time_index="0"/>
            </Image>
            <Image filename="plane1.tif">
                <Identifier field_index="0" z_index="0" wave_index="0" time_index="1"/>
            </Image>
        </InCell>"#;
        let path = dir.join("plate.xdce");
        std::fs::write(&path, xml).unwrap();
        let m = parse_incell_xml(&path).unwrap();

        assert_eq!(m.size_t, 2);
        assert_eq!(m.channels_per_timepoint, vec![2, 2]);
    }

    #[test]
    fn incell_trims_trailing_empty_timepoints_like_java() {
        let dir = temp_dir("trim_timepoints");
        let image = dir.join("plane.tif");
        std::fs::write(&image, []).unwrap();
        let path = dir.join("plate.xdce");
        std::fs::write(
            &path,
            r#"<InCell>
                <Plate rows="1" columns="1"/>
                <Wavelength fusion_wave="false" imaging_mode="2-D"/>
                <Times>
                    <TimePoint><AcqWave/></TimePoint>
                    <TimePoint><AcqWave/></TimePoint>
                </Times>
                <PlateMap><Row number="1"><Column number="1"/></Row></PlateMap>
                <Image filename="plane.tif">
                    <Identifier field_index="0" z_index="0" wave_index="0" time_index="0"/>
                </Image>
            </InCell>"#,
        )
        .unwrap();

        let m = parse_incell_xml(&path).unwrap();

        assert_eq!(m.size_t, 1);
        assert_eq!(m.channels_per_timepoint, vec![1, 1]);
    }

    #[test]
    fn incell_byte_detection_matches_java_magic_window() {
        let reader = InCellReader::new();

        let mut header = vec![b' '; 700];
        header.extend_from_slice(b"IN Cell Analyzer");
        assert!(reader.is_this_type_by_bytes(&header));

        let mut cytell = vec![b' '; 1800];
        cytell.extend_from_slice(b"Cytell");
        assert!(reader.is_this_type_by_bytes(&cytell));

        let mut too_late = vec![b' '; 2048];
        too_late.extend_from_slice(b"IN Cell Analyzer");
        assert!(!reader.is_this_type_by_bytes(&too_late));

        assert!(!reader.is_this_type_by_bytes(b"<InCell Width=\"2\" Height=\"2\"/>"));
        assert!(!reader.is_this_type_by_bytes(b"xdce"));
    }

    /// Two wells x two fields x two channels x two Z, one TIFF per plane,
    /// <FocusPosition> after <Identifier> (layout checked against the Java
    /// 9.x InCellReader). Java's InCellHandler writes DeltaT/Exposure to slot
    /// z*sizeC+c (C/Z swapped) and lags PositionZ one image behind; we store
    /// each image's own values in its own plane.
    #[test]
    fn incell_plane_timing_positions_and_lazy_companions() {
        let dir = temp_dir("plane_timing");
        let tiff = |path: &Path, v: u8| {
            let mut w = crate::tiff::TiffWriter::new();
            let meta = ImageMetadata {
                size_x: 3,
                size_y: 2,
                size_z: 1,
                size_c: 1,
                size_t: 1,
                pixel_type: PixelType::Uint8,
                bits_per_pixel: 8,
                image_count: 1,
                ..Default::default()
            };
            crate::common::writer::FormatWriter::set_metadata(&mut w, &meta).unwrap();
            crate::common::writer::FormatWriter::set_id(&mut w, path).unwrap();
            crate::common::writer::FormatWriter::save_bytes(&mut w, 0, &[v; 6]).unwrap();
            crate::common::writer::FormatWriter::close(&mut w).unwrap();
        };
        let mut images = String::new();
        let mut k = 0u32;
        for col in 1..=2u32 {
            for f in 0..2u32 {
                for wv in 0..2u32 {
                    for z in 0..2u32 {
                        let name = format!("A - {col}(fld {} w{wv} z{z}).tif", f + 1);
                        // Leave one file missing: it must not fail set_id.
                        if k != 15 {
                            tiff(&dir.join(&name), k as u8);
                        }
                        images.push_str(&format!(
                            r#"<Image filename="{name}" acquisition_time_ms="{}"><Row number="1"/><Column number="{col}"/><Identifier field_index="{f}" z_index="{z}" wave_index="{wv}" time_index="0"/><FocusPosition z="{}"/><Exposure time="{}" unit="ms"/></Image>"#,
                            1000 * k + 500,
                            10.5 + z as f64 + k as f64,
                            100 + k
                        ));
                        k += 1;
                    }
                }
            }
        }
        let xml = format!(
            r#"<ImageStack><Plate rows="8" columns="12"/>
            <Wavelength fusion_wave="false" imaging_mode="3-D"><ExcitationFilter name="UV" wavelength="350"/><EmissionFilter name="DAPI" wavelength="455"/></Wavelength>
            <Wavelength fusion_wave="false" imaging_mode="3-D"><ExcitationFilter name="Blue" wavelength="490"/><EmissionFilter name="FITC" wavelength="525"/></Wavelength>
            <ZDimensionParameters number_of_slices="2"/>
            <offset_point index="0" x="1.0" y="2.0"/><offset_point index="1" x="3.0" y="4.0"/>
            <TimeSchedule enabled="false"/><Times></Times>
            <PlateMap><Well><Row number="1"/><Column number="1"/></Well><Well><Row number="1"/><Column number="2"/></Well></PlateMap>
            <Images number="16">{images}</Images><PlateTemperature value="37"/></ImageStack>"#
        );
        let xdce = dir.join("plate.xdce");
        std::fs::write(&xdce, xml).unwrap();

        let mut r = InCellReader::new();
        r.set_id(&xdce).unwrap();
        assert_eq!(r.series_count(), 4);
        assert_eq!(r.metadata().size_z, 2);
        assert_eq!(r.metadata().size_c, 2);
        // XYZCT plane 2 = (z0, c1) = k 2.
        assert_eq!(r.open_bytes(2).unwrap(), vec![2u8; 6]);
        r.set_series(3).unwrap();
        // Listed-but-missing image (k 15 = z1,c1): blank, not the Z=0 plane.
        assert_eq!(r.open_bytes(3).unwrap(), vec![0u8; 6]);

        let ome = r.ome_metadata().unwrap();
        // InCellReader.java:620-626 / 719 (checked against bf9 ImageInfo).
        let acquisition = &ome.plates[0].plate_acquisitions[0];
        assert_eq!(acquisition.id.as_deref(), Some("PlateAcquisition:0:0"));
        assert_eq!(acquisition.maximum_field_count, Some(2));
        assert_eq!(
            acquisition.well_sample_refs,
            [
                "WellSample:0:0:0",
                "WellSample:0:0:1",
                "WellSample:0:1:0",
                "WellSample:0:1:1"
            ]
        );
        // InCellReader.java:809-810 and the posX/posY reference-frame lengths.
        let plate = &ome.plates[0];
        assert_eq!(
            (plate.well_origin_x, plate.well_origin_y),
            (Some(0.5), Some(0.5))
        );
        assert_eq!(plate.well_origin_x_unit.as_deref(), Some("µm"));
        let sample = &plate.wells[0].well_samples[0];
        assert_eq!(sample.position_x, Some(1.0));
        assert_eq!(sample.position_x_unit.as_deref(), Some("reference frame"));
        let xml = ome.to_ome_xml(r.metadata());
        assert!(
            xml.contains(r#"WellOriginX="0.5" WellOriginXUnit="µm""#),
            "{xml}"
        );
        assert!(
            xml.contains(r#"PositionX="1" PositionXUnit="reference frame""#),
            "{xml}"
        );
        let img0 = &ome.images[0];
        assert_eq!(img0.imaging_environment_temperature, Some(37.0));
        let p = |i: usize| &img0.planes[i];
        // plane 1 = (z1, c0) = k 1; plane 2 = (z0, c1) = k 2.
        assert_eq!((p(1).the_z, p(1).the_c), (1, 0));
        assert_eq!(p(1).delta_t, Some(1.5));
        assert_eq!(p(1).exposure_time, Some(0.101));
        assert_eq!(p(1).position_z, Some(12.5));
        assert_eq!(p(2).delta_t, Some(2.5));
        assert_eq!(p(2).position_z, Some(12.5));
        assert_eq!(p(0).position_z, Some(10.5));
        assert_eq!(p(0).position_x, Some(1.0));
        assert_eq!(p(0).position_y, Some(-2.0));
        assert_eq!(p(0).position_x_unit.as_deref(), Some("reference frame"));
        assert_eq!(ome.images[1].planes[0].position_x, Some(3.0));
        let _ = std::fs::remove_dir_all(dir);
    }
}
