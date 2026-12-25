//! ICS (Image Cytometry Standard) reader and writer.
//!
//! Supports ICS version 1.0 (`.ics` + `.ids` pair) and 2.0 (single `.ics` file).
//! Handles gzip-compressed data and all standard pixel types.

use crate::common::io::InputFile;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::date_tools;
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::writer::FormatWriter;

// ---- header parsing ---------------------------------------------------------

// Key token value matching regexes per category, copied verbatim from
// ICSReader.java (DOCUMENT_KEYS ... OTHER_KEYS). The most qualified regex list
// must precede less qualified ones, e.g. { "a", "b" } before { "a" }.
//
// Deliberate deviation: PARAMETER_KEYS also lists { "t" }. Java's table lacks
// it, so Java's `key.equalsIgnoreCase("parameter t")` timestamp branch is dead
// code; listing it lets the intended explicit timestamps be parsed.
const DOCUMENT_KEYS: &[&[&str]] = &[
    &[r"date"],
    &[r"document", r"average"],
    &[r"document"],
    &[r"gmtdate"],
    &[r"label"],
];

const HISTORY_KEYS: &[&[&str]] = &[
    &[r"a\d"],
    &[r"acquisition", r"acquire\..*."],
    &[r"acquisition", r"laserbox\..*."],
    &[r"acquisition", r"modules\(.*."],
    &[r"acquisition", r"objective", r"position"],
    &[r"adc", r"resolution"],
    &[r"atd_hardware", r"ver"],
    &[r"atd_libraries", r"ver"],
    &[r"atd_microscopy", r"ver"],
    &[r"author"],
    &[r"averagecount"],
    &[r"averagequality"],
    &[r"beam", r"zoom"],
    &[r"binning"],
    &[r"bits/pixel"],
    &[r"black", r"level"],
    &[r"black", r"level\*"],
    &[r"black_level"],
    &[r"camera", r"manufacturer"],
    &[r"camera", r"model"],
    &[r"camera"],
    &[r"cfd", r"holdoff"],
    &[r"cfd", r"limit", r"high"],
    &[r"cfd", r"limit", r"low"],
    &[r"cfd", r"zc", r"level"],
    &[r"channel\*"],
    &[r"collection", r"time"],
    &[r"cols"],
    &[r"company"],
    &[r"count", r"increment"],
    &[r"created", r"on"],
    &[r"creation", r"date"],
    &[r"cube", r"descriptio"],
    &[r"cube", r"description"],
    &[r"cube", r"emm", r"nm"],
    &[r"cube", r"exc", r"nm"],
    &[r"cube"],
    &[r"date"],
    &[r"dategmt"],
    &[r"dead", r"time", r"comp"],
    &[r"desc", r"exc", r"turret"],
    &[r"desc", r"emm", r"turret"],
    &[r"detector", r"type"],
    &[r"detector"],
    &[r"dimensions"],
    &[r"direct", r"turret"],
    &[r"dither", r"range"],
    &[r"dwell"],
    &[r"excitationfwhm"],
    &[r"experiment"],
    &[r"experimenter"],
    &[r"expon.", r"order"],
    &[r"exposure"],
    &[r"exposure_time"],
    &[r"ext", r"latch", r"delay"],
    &[r"extents"],
    &[r"filterset", r"dichroic", r"name"],
    &[r"filterset", r"dichroic", r"nm"],
    &[r"filterset", r"emm", r"name"],
    &[r"filterset", r"emm", r"nm"],
    &[r"filterset", r"exc", r"name"],
    &[r"filterset", r"exc", r"nm"],
    &[r"filterset"],
    &[r"filter\*"],
    &[r"firmware"],
    &[r"fret", r"backgr\d"],
    &[r"frametime"],
    &[r"gain"],
    &[r"gain\d"],
    &[r"gain\*"],
    &[r"gamma"],
    &[r"icsviewer", r"ver"],
    &[r"ht\*"],
    &[r"id"],
    &[r"illumination", r"mode", r"laser"],
    &[r"illumination", r"mode"],
    &[r"image", r"bigendian"],
    &[r"image", r"bpp"],
    &[r"image", r"form"],
    &[r"image", r"physical_sizex"],
    &[r"image", r"physical_sizey"],
    &[r"image", r"sizex"],
    &[r"image", r"sizey"],
    &[r"labels"],
    &[r"lamp", r"manufacturer"],
    &[r"lamp", r"model"],
    &[r"laser", r"firmware"],
    &[r"laser", r"manufacturer"],
    &[r"laser", r"model"],
    &[r"laser", r"power"],
    &[r"laser", r"rep", r"rate"],
    &[r"laser", r"type"],
    &[r"laser\d", r"intensity"],
    &[r"laser\d", r"name"],
    &[r"laser\d", r"wavelength"],
    &[r"left"],
    &[r"length"],
    &[r"line", r"compressio"],
    &[r"line", r"compression"],
    &[r"linetime"],
    &[r"magnification"],
    &[r"manufacturer"],
    &[r"max", r"photon", r"coun"],
    &[r"max", r"photon", r"count"],
    &[r"memory", r"bank"],
    &[r"metadata", r"format", r"ver"],
    &[r"microscope", r"built", r"on"],
    &[r"microscope", r"name"],
    &[r"microscope"],
    &[r"mirror", r"\d"],
    &[r"mode"],
    &[r"noiseval"],
    &[r"no.", r"frames"],
    &[r"objective", r"detail"],
    &[r"objective", r"immersion"],
    &[r"objective", r"mag"],
    &[r"objective", r"magnification"],
    &[r"objective", r"na"],
    &[r"objective", r"type"],
    &[r"objective", r"workingdistance"],
    &[r"objective"],
    &[r"offsets"],
    &[r"other", r"text"],
    &[r"passcount"],
    &[r"pinhole"],
    &[r"pixel", r"clock"],
    &[r"pixel", r"time"],
    &[r"pmt"],
    &[r"polarity"],
    &[r"region"],
    &[r"rep", r"period"],
    &[r"repeat", r"time"],
    &[r"revision"],
    &[r"routing", r"chan", r"x"],
    &[r"routing", r"chan", r"y"],
    &[r"rows"],
    &[r"scan", r"borders"],
    &[r"scan", r"flyback"],
    &[r"scan", r"pattern"],
    &[r"scan", r"pixels", r"x"],
    &[r"scan", r"pixels", r"y"],
    &[r"scan", r"pos", r"x"],
    &[r"scan", r"pos", r"y"],
    &[r"scan", r"resolution"],
    &[r"scan", r"speed"],
    &[r"scan", r"zoom"],
    &[r"scanner", r"lag"],
    &[r"scanner", r"pixel", r"time"],
    &[r"scanner", r"resolution"],
    &[r"scanner", r"speed"],
    &[r"scanner", r"xshift"],
    &[r"scanner", r"yshift"],
    &[r"scanner", r"zoom"],
    &[r"shutter\d"],
    &[r"shutter", r"type"],
    &[r"software"],
    &[r"spectral", r"bin_definition"],
    &[r"spectral", r"calibration", r"gain", r"data"],
    &[r"spectral", r"calibration", r"gain", r"mode"],
    &[r"spectral", r"calibration", r"offset", r"data"],
    &[r"spectral", r"calibration", r"offset", r"mode"],
    &[r"spectral", r"calibration", r"sensitivity", r"mode"],
    &[r"spectral", r"central_wavelength"],
    &[r"spectral", r"laser_shield"],
    &[r"spectral", r"laser_shield_width"],
    &[r"spectral", r"resolution"],
    &[r"stage", r"controller"],
    &[r"stage", r"firmware"],
    &[r"stage", r"manufacturer"],
    &[r"stage", r"model"],
    &[r"stage", r"pos"],
    &[r"stage", r"positionx"],
    &[r"stage", r"positiony"],
    &[r"stage", r"positionz"],
    &[r"stage_xyzum"],
    &[r"step\d", r"channel", r"\d"],
    &[r"step\d", r"gain", r"\d"],
    &[r"step\d", r"laser"],
    &[r"step\d", r"name"],
    &[r"step\d", r"pinhole"],
    &[r"step\d", r"pmt", r"ch", r"\d"],
    &[r"step\d", r"shutter", r"\d"],
    &[r"step\d"],
    &[r"stop", r"on", r"o'flow"],
    &[r"stop", r"on", r"time"],
    &[r"study"],
    &[r"sync", r"freq", r"div"],
    &[r"sync", r"holdoff"],
    &[r"sync"],
    &[r"tac", r"gain"],
    &[r"tac", r"limit", r"low"],
    &[r"tac", r"offset"],
    &[r"tac", r"range"],
    &[r"tau\d"],
    &[r"tcspc", r"adc", r"res"],
    &[r"tcspc", r"adc", r"resolution"],
    &[r"tcspc", r"approx", r"adc", r"rate"],
    &[r"tcspc", r"approx", r"cfd", r"rate"],
    &[r"tcspc", r"approx", r"tac", r"rate"],
    &[r"tcspc", r"bh"],
    &[r"tcspc", r"cfd", r"holdoff"],
    &[r"tcspc", r"cfd", r"limit", r"high"],
    &[r"tcspc", r"cfd", r"limit", r"low"],
    &[r"tcspc", r"cfd", r"zc", r"level"],
    &[r"tcspc", r"clock", r"polarity"],
    &[r"tcspc", r"collection", r"time"],
    &[r"tcspc", r"count", r"increment"],
    &[r"tcspc", r"dead", r"time", r"enabled"],
    &[r"tcspc", r"delay"],
    &[r"tcspc", r"dither", r"range"],
    &[r"tcspc", r"left", r"border"],
    &[r"tcspc", r"line", r"compression"],
    &[r"tcspc", r"mem", r"offset"],
    &[r"tcspc", r"operation", r"mode"],
    &[r"tcspc", r"overflow"],
    &[r"tcspc", r"pixel", r"clk", r"divider"],
    &[r"tcspc", r"pixel", r"clock"],
    &[r"tcspc", r"routing", r"x"],
    &[r"tcspc", r"routing", r"y"],
    &[r"tcspc", r"scan", r"x"],
    &[r"tcspc", r"scan", r"y"],
    &[r"tcspc", r"sync", r"divider"],
    &[r"tcspc", r"sync", r"holdoff"],
    &[r"tcspc", r"sync", r"rate"],
    &[r"tcspc", r"sync", r"threshold"],
    &[r"tcspc", r"sync", r"zc", r"level"],
    &[r"tcspc", r"tac", r"gain"],
    &[r"tcspc", r"tac", r"limit", r"high"],
    &[r"tcspc", r"tac", r"limit", r"low"],
    &[r"tcspc", r"tac", r"offset"],
    &[r"tcspc", r"tac", r"range"],
    &[r"tcspc", r"time", r"window"],
    &[r"tcspc", r"top", r"border"],
    &[r"tcspc", r"total", r"frames"],
    &[r"tcspc", r"total", r"time"],
    &[r"tcspc", r"trigger"],
    &[r"tcspc", r"x", r"sync", r"polarity"],
    &[r"tcspc", r"y", r"sync", r"polarity"],
    &[r"text"],
    &[r"time"],
    &[r"title"],
    &[r"top"],
    &[r"transmission"],
    &[r"trigger"],
    &[r"type"],
    &[r"units"],
    &[r"version"],
    &[r"wavelength\*"],
    &[r"x", r"amplitude"],
    &[r"y", r"amplitude"],
    &[r"x", r"delay"],
    &[r"y", r"delay"],
    &[r"x", r"offset"],
    &[r"y", r"offset"],
    &[r"z", r"\(background\)"],
];

const LAYOUT_KEYS: &[&[&str]] = &[
    &[r"coordinates"],
    &[r"order"],
    &[r"parameters"],
    &[r"real_significant_bits"],
    &[r"significant_bits"],
    &[r"significant_channels"],
    &[r"sizes"],
];

const PARAMETER_KEYS: &[&[&str]] = &[
    &[r"allowedlinemodes"],
    &[r"ch"],
    &[r"higher_limit"],
    &[r"labels"],
    &[r"lower_limit"],
    &[r"origin"],
    &[r"range"],
    &[r"sample_width", r"ch"],
    &[r"sample_width"],
    &[r"scale"],
    &[r"t"],
    &[r"units", r"adc-units", r"channels"],
    &[r"units", r"adc-units", r"nm"],
    &[r"units"],
];

const REPRESENTATION_KEYS: &[&[&str]] = &[
    &[r"byte_order"],
    &[r"compression"],
    &[r"format"],
    &[r"sign"],
];

const SENSOR_KEYS: &[&[&str]] = &[
    &[r"model"],
    &[r"s_params", r"channels"],
    &[r"s_params", r"exphotoncnt"],
    &[r"s_params", r"lambdaem"],
    &[r"s_params", r"lambdaex"],
    &[r"s_params", r"numaperture"],
    &[r"s_params", r"pinholeradius"],
    &[r"s_params", r"pinholespacing"],
    &[r"s_params", r"refinxlensmedium"],
    &[r"s_params", r"refinxmedium"],
    &[r"s_params", r"refrinxlensmedium"],
    &[r"s_params", r"refrinxmedium"],
    &[r"type"],
];

const VIEW_KEYS: &[&[&str]] = &[
    &[r"view", r"color", r"lib", r"lut"],
    &[r"view", r"color", r"count"],
    &[r"view", r"color", r"doc", r"scale"],
    &[r"view", r"color", r"mode", r"rgb", r"set"],
    &[r"view", r"color", r"mode", r"rgb"],
    &[r"view", r"color", r"schemes"],
    &[r"view", r"color", r"view", r"active"],
    &[r"view", r"color"],
    &[r"view\d", r"alpha"],
    &[r"view\d", r"alphastate"],
    &[r"view\d", r"annotation", r"annellipse"],
    &[r"view\d", r"annotation", r"annpoint"],
    &[r"view\d", r"autoresize"],
    &[r"view\d", r"axis"],
    &[r"view\d", r"blacklevel"],
    &[r"view\d", r"color"],
    &[r"view\d", r"cursor"],
    &[r"view\d", r"dimviewoption"],
    &[r"view\d", r"gamma"],
    &[r"view\d", r"ignoreaspect"],
    &[r"view\d", r"intzoom"],
    &[r"view\d", r"live"],
    &[r"view\d", r"order"],
    &[r"view\d", r"port"],
    &[r"view\d", r"position"],
    &[r"view\d", r"saturation"],
    &[r"view\d", r"scale"],
    &[r"view\d", r"showall"],
    &[r"view\d", r"showcursor"],
    &[r"view\d", r"showindex"],
    &[r"view\d", r"size"],
    &[r"view\d", r"synchronize"],
    &[r"view\d", r"tile"],
    &[r"view\d", r"useunits"],
    &[r"view\d", r"zoom"],
    &[r"view\d"],
    &[r"view"],
];

const OTHER_KEYS: &[&[&str]] = &[
    &[r"cube", r"descriptio"],
    &[r"cube", r"description"],
    &[r"image", r"form"],
    &[r"refinxlensmedium"],
    &[r"refinxmedium"],
    &[r"scil_type"],
    &[r"source"],
];

/// Java `ICSReader.DATE_FORMATS`.
const DATE_FORMATS: [&str; 5] = [
    "EEEE, MMMM dd, yyyy HH:mm:ss",
    "EEE dd MMMM yyyy HH:mm:ss",
    "EEE MMM dd HH:mm:ss yyyy",
    "EE dd MMM yyyy HH:mm:ss z",
    "HH:mm:ss dd\\MM\\yy",
];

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
    /// Java `date`: history date formatted with `DATE_FORMATS`.
    date: Option<String>,
    /// Per-axis physical scales (from `parameter scale`); NaN where unparsable.
    scales: Vec<f64>,
    /// Per-axis units (from `parameter units`), aligned with `scales`.
    scale_units: Vec<String>,
    /// Per-timepoint timestamps in seconds (from `parameter t`).
    timestamps: Vec<Option<f64>>,
    /// Java `sizes`: physical extents from `history extents`.
    extents: Option<Vec<f64>>,
    /// Java `channelNames` (Hashtable<Integer, String>).
    channel_names: HashMap<usize, String>,
    /// Gray Institute lifetime-data marker from `history type`.
    lifetime: bool,
    /// Gray Institute lifetime dimension labels from `history labels`.
    lifetime_labels: Option<String>,
    /// Java `emWaves` / `exWaves` (Double[] with null entries for bad tokens).
    em_waves: Option<Vec<Option<f64>>>,
    ex_waves: Option<Vec<Option<f64>>>,
    /// Java `pinholes`, `gains`, `wavelengths` hashtables.
    pinholes: HashMap<usize, f64>,
    gains: HashMap<usize, f64>,
    wavelengths: std::collections::BTreeMap<i64, f64>,
    /// Java `stagePos` (Length[] in reference-frame units).
    stage_pos: Option<Vec<Option<f64>>>,
    /// Java `exposureTime` in seconds.
    exposure_time: Option<f64>,
    description: Option<String>,
    magnification: Option<f64>,
    lens_na: Option<f64>,
    working_distance: Option<f64>,
    objective_model: Option<String>,
    immersion: Option<String>,
    last_name: Option<String>,
    laser_model: Option<String>,
    laser_manufacturer: Option<String>,
    laser_power: Option<f64>,
    detector_manufacturer: Option<String>,
    detector_model: Option<String>,
    microscope_model: Option<String>,
    microscope_manufacturer: Option<String>,
    filter_set_model: Option<String>,
    dichroic_model: Option<String>,
    excitation_model: Option<String>,
    emission_model: Option<String>,
    extra: HashMap<String, String>,
}

/// Java `DataTools.parseDouble`: `null` (here `None`) instead of an exception.
fn parse_double(value: &str) -> Option<f64> {
    value.trim().parse::<f64>().ok()
}

impl IcsHeader {
    fn parse(path: &Path) -> Result<IcsHeader> {
        let f = InputFile::open(path)?;
        let mut reader = BufReader::new(f);
        let mut hdr = IcsHeader::default();
        let mut text_block = String::new();

        let mut data_offset = 0u64;

        loop {
            // Java readString(NL) with NL = "\r\n": a line ends at either
            // character. A CRLF pair is consumed as one terminator so ICS2
            // pixel data written after "end\r\n" starts at the right byte.
            let mut raw = Vec::new();
            loop {
                let buf = reader.fill_buf().map_err(BioFormatsError::Io)?;
                let Some(&b) = buf.first() else { break };
                reader.consume(1);
                if b == b'\n' {
                    break;
                }
                if b == b'\r' {
                    if reader.fill_buf().map_err(BioFormatsError::Io)?.first() == Some(&b'\n') {
                        reader.consume(1);
                    }
                    break;
                }
                raw.push(b);
            }
            if raw.is_empty() && reader.fill_buf().map_err(BioFormatsError::Io)?.is_empty() {
                break;
            }

            let line = String::from_utf8_lossy(&raw);
            let line = line.trim();
            if line == "end" {
                // For ICS2, data immediately follows
                data_offset = reader.stream_position().map_err(BioFormatsError::Io)?;
                break;
            }
            if line.is_empty() {
                continue;
            }

            // split the line into tokens
            let tokens = tokenize_ics_line(line);
            if tokens.is_empty() {
                continue;
            }
            let token0 = tokens[0].to_lowercase();

            // version category
            if token0 == "ics_version" {
                let value = concatenate_tokens(&tokens, 1, tokens.len());
                hdr.extra.insert(token0.clone(), value);
                if tokens.len() >= 2 {
                    hdr.version = parse_ics_scalar(&tokens[1], "ics_version")?;
                }
            }
            // filename category
            else if token0 == "filename" {
                let joined = concatenate_tokens(&tokens, 1, tokens.len());
                hdr.extra.insert(token0.clone(), joined.clone());
                // Image name is the basename (Java strips path separators).
                let base = joined
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&joined)
                    .to_string();
                hdr.image_name = Some(base);
                hdr.filename = Some(PathBuf::from(joined));
            }
            // layout category
            else if token0 == "layout" {
                let (key, value) = find_key_value(&tokens, LAYOUT_KEYS);
                hdr.extra.insert(key.clone(), value.clone());

                if key.eq_ignore_ascii_case("layout sizes") {
                    let values: Vec<String> =
                        value.split_whitespace().map(str::to_string).collect();
                    hdr.sizes = parse_ics_list(&values, "layout sizes")?;
                } else if key.eq_ignore_ascii_case("layout order") {
                    hdr.order = value.split_whitespace().map(|s| s.to_lowercase()).collect();
                } else if key.eq_ignore_ascii_case("layout significant_bits") {
                    hdr.significant_bits = parse_ics_scalar(&value, "layout significant_bits")?;
                }
            }
            // representation category
            else if token0 == "representation" {
                let (key, value) = find_key_value(&tokens, REPRESENTATION_KEYS);
                hdr.extra.insert(key.clone(), value.clone());

                if key.eq_ignore_ascii_case("representation byte_order") {
                    let values: Vec<String> =
                        value.split_whitespace().map(str::to_string).collect();
                    hdr.byte_order = parse_ics_list(&values, "representation byte_order")?;
                } else if key.eq_ignore_ascii_case("representation format") {
                    hdr.format = value.to_lowercase();
                } else if key.eq_ignore_ascii_case("representation compression") {
                    hdr.gzip_compressed = value.contains("gzip") || value.contains("gz");
                } else if key.eq_ignore_ascii_case("representation sign") {
                    hdr.sign = value.to_lowercase();
                }
            }
            // parameter category
            else if token0 == "parameter" {
                let (key, value) = find_key_value(&tokens, PARAMETER_KEYS);
                hdr.extra.insert(key.clone(), value.clone());

                if key.eq_ignore_ascii_case("parameter scale") {
                    // parse physical pixel sizes and time increment
                    hdr.scales = value
                        .split_whitespace()
                        .map(|s| parse_double(s).unwrap_or(f64::NAN))
                        .collect();
                } else if key.eq_ignore_ascii_case("parameter t") {
                    // parse explicit timestamps
                    hdr.timestamps = value.split_whitespace().map(parse_double).collect();
                } else if key.eq_ignore_ascii_case("parameter units") {
                    // parse units for scale
                    hdr.scale_units = value.split_whitespace().map(|s| s.to_lowercase()).collect();
                }
                if key.eq_ignore_ascii_case("parameter ch") {
                    for (n, name) in value.split(' ').enumerate() {
                        hdr.channel_names.insert(n, name.trim().to_string());
                    }
                }
            }
            // history category
            else if token0 == "history" {
                let (key, mut value) = find_key_value(&tokens, HISTORY_KEYS);
                hdr.extra.insert(key.clone(), value.clone());

                let double_value = parse_double(&value);
                let lower = key.to_lowercase();

                if lower == "history software" && value.contains("SVI") {
                    // ICS files written by SVI Huygens are inverted on the Y axis
                    hdr.invert_y = true;
                } else if lower == "history date" || lower == "history created on" {
                    if value.find(' ').is_some_and(|i| i > 0) {
                        let date = &value[..value.rfind(' ').unwrap_or(0)];
                        hdr.date = date_tools::format_date_formats(date, &DATE_FORMATS, None);
                    }
                } else if lower == "history creation date" {
                    hdr.date = date_tools::format_date_formats(&value, &DATE_FORMATS, None);
                } else if lower == "history type" {
                    // HACK - support for Gray Institute at Oxford's ICS lifetime data
                    if value.eq_ignore_ascii_case("time resolved")
                        || value.eq_ignore_ascii_case("FluorescenceLifetime")
                    {
                        hdr.lifetime = true;
                    }
                } else if lower == "history labels" {
                    // HACK - support for Gray Institute at Oxford's ICS lifetime data
                    hdr.lifetime_labels = Some(value);
                } else if lower == "history" || lower == "history text" {
                    text_block.push_str(&value);
                    text_block.push('\n');
                    hdr.extra.remove(&key);
                } else if let Some(channel) = key.strip_prefix("history gain") {
                    let mut n = 0i64;
                    if let Ok(v) = channel.trim().parse::<i64>() {
                        n = v - 1;
                    }
                    if let (Some(v), Ok(n)) = (double_value, usize::try_from(n)) {
                        hdr.gains.insert(n, v);
                    }
                } else if key.starts_with("history laser") && key.ends_with("wavelength") {
                    let laser = key[13..]
                        .find(' ')
                        .and_then(|end| key[13..13 + end].parse::<i64>().ok())
                        .map(|v| v - 1);
                    if let (Some(laser), Some(w)) =
                        (laser, parse_double(value.replace("nm", "").trim()))
                    {
                        hdr.wavelengths.insert(laser, w);
                    }
                } else if lower == "history wavelength*" {
                    for (i, wave) in value.split(' ').enumerate() {
                        if let Some(w) = parse_double(wave) {
                            hdr.wavelengths.insert(i as i64, w);
                        }
                    }
                } else if lower == "history laser manufacturer" {
                    hdr.laser_manufacturer = Some(value);
                } else if lower == "history laser model" {
                    hdr.laser_model = Some(value);
                } else if lower == "history laser power" {
                    hdr.laser_power = parse_double(&value);
                } else if lower == "history objective type" || lower == "history objective" {
                    hdr.objective_model = Some(value);
                } else if lower == "history objective immersion" {
                    hdr.immersion = Some(value);
                } else if lower == "history objective na" {
                    hdr.lens_na = double_value;
                } else if lower == "history objective workingdistance" {
                    hdr.working_distance = double_value;
                } else if lower == "history objective magnification"
                    || lower == "history objective mag"
                {
                    hdr.magnification = double_value;
                } else if lower == "history camera manufacturer" {
                    hdr.detector_manufacturer = Some(value);
                } else if lower == "history camera model" {
                    hdr.detector_model = Some(value);
                } else if lower == "history author" || lower == "history experimenter" {
                    hdr.last_name = Some(value);
                } else if lower == "history extents" {
                    hdr.extents = Some(
                        value
                            .split(' ')
                            .map(|v| v.trim().parse::<f64>().unwrap_or(0.0))
                            .collect(),
                    );
                } else if lower == "history stage_xyzum" {
                    hdr.stage_pos = Some(value.split(' ').map(|p| p.parse::<f64>().ok()).collect());
                } else if let Some(axis) = [
                    "history stage positionx",
                    "history stage positiony",
                    "history stage positionz",
                ]
                .iter()
                .position(|k| lower == *k)
                {
                    let pos = hdr.stage_pos.get_or_insert_with(|| vec![None; 3]);
                    // Java throws NumberFormatException on a malformed value;
                    // the position is simply left unset here.
                    if let Some(slot) = pos.get_mut(axis) {
                        *slot = value.trim().parse::<f64>().ok();
                    }
                } else if lower == "history other text" {
                    hdr.description = Some(value);
                } else if key.starts_with("history step") && key.ends_with("name") {
                    if let Some(n) = key[12..]
                        .find(' ')
                        .and_then(|end| key[12..12 + end].parse::<usize>().ok())
                    {
                        hdr.channel_names.insert(n, value);
                    }
                } else if lower == "history cube" {
                    hdr.channel_names.insert(hdr.channel_names.len(), value);
                } else if lower == "history cube emm nm" || lower == "history cube exc nm" {
                    let wave = value.split(' ').nth(1).and_then(parse_double);
                    let waves = if lower == "history cube emm nm" {
                        &mut hdr.em_waves
                    } else {
                        &mut hdr.ex_waves
                    };
                    waves.get_or_insert_with(|| vec![None])[0] = wave;
                } else if lower == "history microscope" {
                    hdr.microscope_model = Some(value);
                } else if lower == "history manufacturer" {
                    hdr.microscope_manufacturer = Some(value);
                } else if lower == "history exposure" {
                    if let Some(space) = value.find(' ') {
                        value.truncate(space);
                    }
                    hdr.exposure_time = parse_double(&value);
                } else if lower == "history filterset" {
                    hdr.filter_set_model = Some(value);
                } else if lower == "history filterset dichroic name" {
                    hdr.dichroic_model = Some(value);
                } else if lower == "history filterset exc name" {
                    hdr.excitation_model = Some(value);
                } else if lower == "history filterset emm name" {
                    hdr.emission_model = Some(value);
                }
            }
            // document category
            else if token0 == "document" {
                let (key, value) = find_key_value(&tokens, DOCUMENT_KEYS);
                hdr.extra.insert(key, value);
            }
            // sensor category
            else if token0 == "sensor" {
                let (key, value) = find_key_value(&tokens, SENSOR_KEYS);
                hdr.extra.insert(key.clone(), value.clone());
                let lower = key.to_lowercase();

                if lower == "sensor s_params lambdaem" || lower == "sensor s_params lambdaex" {
                    let waves = value.split(' ').map(parse_double).collect();
                    if lower == "sensor s_params lambdaem" {
                        hdr.em_waves = Some(waves);
                    } else {
                        hdr.ex_waves = Some(waves);
                    }
                } else if lower == "sensor s_params pinholeradius" {
                    let mut channel = 0;
                    for pin in value.split(' ') {
                        if pin.trim().is_empty() {
                            continue;
                        }
                        if let Some(v) = parse_double(pin) {
                            hdr.pinholes.insert(channel, v);
                        }
                        channel += 1;
                    }
                }
            }
            // view category
            else if token0 == "view" {
                let (key, value) = find_key_value(&tokens, VIEW_KEYS);
                hdr.extra.insert(key, value);
            }
        }

        hdr.extra.insert("history text".into(), text_block);
        hdr.data_offset = data_offset;
        Ok(hdr)
    }
}

/// Java `findKeyValue`: category table, then OTHER_KEYS, then the first token.
fn find_key_value(tokens: &[String], regexes_array: &[&[&str]]) -> (String, String) {
    find_key_value_for_category(tokens, regexes_array)
        .or_else(|| find_key_value_other(tokens, OTHER_KEYS))
        .unwrap_or_else(|| {
            (
                tokens[0].clone(),
                concatenate_tokens(tokens, 1, tokens.len()),
            )
        })
}

/// Java `concatenateTokens`.
fn concatenate_tokens(tokens: &[String], start: usize, stop: usize) -> String {
    let mut value = String::new();
    let mut i = start;
    while i < tokens.len() && i < stop {
        value.push_str(&tokens[i]);
        if i + 1 < stop {
            value.push(' ');
        }
        i += 1;
    }
    value
}

/// Java `findKeyValueForCategory`.
fn find_key_value_for_category(
    tokens: &[String],
    regexes_array: &[&[&str]],
) -> Option<(String, String)> {
    for regexes in regexes_array {
        if compare_tokens(tokens, 1, regexes, 0) {
            let split_index = 1 + regexes.len(); // add one for the category
            let key = concatenate_tokens(tokens, 0, split_index);
            let value = concatenate_tokens(tokens, split_index, tokens.len());
            return Some((key, value));
        }
    }
    None
}

/// Java `findKeyValueOther`.
fn find_key_value_other(tokens: &[String], regexes_array: &[&[&str]]) -> Option<(String, String)> {
    for regexes in regexes_array {
        let mut i = 1;
        while i + regexes.len() < tokens.len() {
            // does token match first regex?
            if regex_matches(&tokens[i].to_lowercase(), regexes[0])
                && (regexes.len() == 1 || compare_tokens(tokens, i + 1, regexes, 1))
            {
                let split_index = i + regexes.len();
                let key = concatenate_tokens(tokens, 0, split_index);
                let value = concatenate_tokens(tokens, split_index, tokens.len());
                return Some((key, value));
            }
            i += 1;
        }
    }
    None
}

/// Java `compareTokens`.
fn compare_tokens(
    tokens: &[String],
    token_index: usize,
    regexes: &[&str],
    regexes_index: usize,
) -> bool {
    let mut i = token_index;
    for regex in &regexes[regexes_index..] {
        if i >= tokens.len() || !regex_matches(&tokens[i].to_lowercase(), regex) {
            return false;
        }
        i += 1;
    }
    true
}

/// Adapter for Java `String.matches(regex)` restricted to the constructs used
/// by the ICS key tables: literals, `.`, `\d`, `\<char>` escapes and `*`.
fn regex_matches(text: &str, regex: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Atom {
        Any,
        Digit,
        Char(char),
    }
    let mut atoms: Vec<(Atom, bool)> = Vec::new();
    let mut chars = regex.chars();
    while let Some(c) = chars.next() {
        let atom = match c {
            '.' => Atom::Any,
            '\\' => match chars.next() {
                Some('d') => Atom::Digit,
                Some(other) => Atom::Char(other),
                None => Atom::Char('\\'),
            },
            '*' => {
                if let Some(last) = atoms.last_mut() {
                    last.1 = true;
                }
                continue;
            }
            other => Atom::Char(other),
        };
        atoms.push((atom, false));
    }
    fn hit(atom: Atom, c: char) -> bool {
        match atom {
            Atom::Any => c != '\n' && c != '\r',
            Atom::Digit => c.is_ascii_digit(),
            Atom::Char(a) => a == c,
        }
    }
    fn go(atoms: &[(Atom, bool)], text: &[char]) -> bool {
        match atoms.split_first() {
            None => text.is_empty(),
            Some((&(atom, true), rest)) => {
                let mut i = 0;
                loop {
                    if go(rest, &text[i..]) {
                        return true;
                    }
                    if i < text.len() && hit(atom, text[i]) {
                        i += 1;
                    } else {
                        return false;
                    }
                }
            }
            Some((&(atom, false), rest)) => {
                !text.is_empty() && hit(atom, text[0]) && go(rest, &text[1..])
            }
        }
    }
    let text: Vec<char> = text.chars().collect();
    go(&atoms, &text)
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

/// Java `tokenize`: whitespace / 0x04 separated tokens; double quotes keep
/// enclosed white space in the token.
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

/// Port of MetadataTools.makeSaneDimensionOrder: keep X/Y/Z/C/T, append any
/// missing axis in the fixed precedence X, Y, C, Z, T, then map to the enum.
fn make_sane_dimension_order(order: &str) -> DimensionOrder {
    let mut s = String::new();
    for c in order.to_uppercase().chars() {
        if matches!(c, 'X' | 'Y' | 'Z' | 'C' | 'T') && !s.contains(c) {
            s.push(c);
        }
    }
    for c in ['X', 'Y', 'C', 'Z', 'T'] {
        if !s.contains(c) {
            s.push(c);
        }
    }
    match s.as_str() {
        "XYCTZ" => DimensionOrder::XYCTZ,
        "XYCZT" => DimensionOrder::XYCZT,
        "XYTCZ" => DimensionOrder::XYTCZ,
        "XYTZC" => DimensionOrder::XYTZC,
        "XYZCT" => DimensionOrder::XYZCT,
        "XYZTC" => DimensionOrder::XYZTC,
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
    if is_rgb
        && hdr
            .em_waves
            .as_ref()
            .is_some_and(|w| w.len() == size_c as usize)
    {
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
                    // ICSReader: m.moduloC.typeDescription = "TCSPC" (with every moduloC).
                    type_description: Some("TCSPC".into()),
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
                    // ICSReader: m.moduloC.typeDescription = "TCSPC".
                    type_description: Some("TCSPC".into()),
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
        false_color: false,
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
    decoder: flate2::read::MultiGzDecoder<InputFile>,
    start: usize,
    bytes: Vec<u8>,
}

struct IcsPixels {
    file: InputFile,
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
                    if self.file.len()?.checked_sub(self.offset) != Some(self.length as u64) {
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

    pub(crate) fn paired_header(path: &Path, logical: &Path) -> Option<PathBuf> {
        crate::common::io::find_companion(path, logical, "ics")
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
        let contiguous_samples = components.iter().copied().eq(0..samples);
        let packed = dx == samples && contiguous_samples;
        if packed && dy * bps == row_len {
            source.read_at(first * bps, &mut out)?;
        } else if packed {
            for (row, dst) in out.chunks_exact_mut(row_len).enumerate() {
                source.read_at((first + row * dy) * bps, dst)?;
            }
        } else {
            // Follow storage order even when Z, time, or a channel axis
            // separates adjacent pixels. Rewinding an internal gzip stream
            // for every output row would repeatedly decode the same plane.
            let pixel_bytes = samples * bps;
            let (inner, outer, step, pitch, dst_step, dst_pitch) = if dy < dx {
                (h as usize, w as usize, dy, dx, row_len, pixel_bytes)
            } else {
                (w as usize, h as usize, dx, dy, pixel_bytes, row_len)
            };
            // Components before the fast spatial axis share a read. Later
            // components are stored in separate runs, e.g. bits y ch x.
            let group = components.partition_point(|&offset| offset < step);
            let span = components[group - 1] + 1;
            let capacity = 1024 * 1024 / bps;
            let batch = ((capacity.saturating_sub(span)) / step + 1).min(inner);
            let mut block = Vec::new();
            for line in 0..outer {
                for (g, offsets) in components.chunks_exact(group).enumerate() {
                    let start = first + line * pitch;
                    let dest = line * dst_pitch + g * group * bps;
                    if span > capacity {
                        for i in 0..inner {
                            for (c, &offset) in offsets.iter().enumerate() {
                                let at = dest + i * dst_step + c * bps;
                                source.read_at(
                                    (start + i * step + offset) * bps,
                                    &mut out[at..at + bps],
                                )?;
                            }
                        }
                        continue;
                    }
                    for pos in (0..inner).step_by(batch) {
                        let n = batch.min(inner - pos);
                        block.resize(((n - 1) * step + span) * bps, 0);
                        source.read_at((start + offsets[0] + pos * step) * bps, &mut block)?;
                        for i in 0..n {
                            let at = dest + (pos + i) * dst_step;
                            let src = i * step * bps;
                            if span == group {
                                out[at..at + group * bps]
                                    .copy_from_slice(&block[src..src + group * bps]);
                            } else {
                                for (c, &offset) in offsets.iter().enumerate() {
                                    let from = src + (offset - offsets[0]) * bps;
                                    let to = at + c * bps;
                                    out[to..to + bps].copy_from_slice(&block[from..from + bps]);
                                }
                            }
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

        let logical = crate::common::io::logical_path(path)?;
        let from_ids = logical
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ids"));
        let ics_path = if from_ids {
            Self::paired_header(path, &logical).unwrap_or_else(|| logical.with_extension("ics"))
        } else {
            path.to_owned()
        };
        let hdr = IcsHeader::parse(&ics_path)?;
        let meta = build_metadata(&hdr)?;
        let data_path = if hdr.version < 2.0 {
            if from_ids {
                path.to_owned()
            } else {
                crate::common::io::find_companion(path, &logical, "ids")
                    .ok_or_else(|| BioFormatsError::Format("IDS file not found.".into()))?
            }
        } else {
            if hdr.data_offset == 0 {
                return Err(BioFormatsError::InvalidData(
                    "ICS2 missing end of header".into(),
                ));
            }
            ics_path.clone()
        };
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
            file: InputFile::open(data_path)?,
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
        if plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        self.read_raw_region(plane_index, 0, 0, meta.size_x, meta.size_y)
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
        self.read_raw_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{
            create_lsid, OmeDetector, OmeDichroic, OmeExperimenter, OmeFilter, OmeFilterSet,
            OmeInstrument, OmeLightSource, OmeObjective, OmePlane,
        };
        let meta = self.meta.as_ref()?;
        let hdr = self.header.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        let effective_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };

        // populate Image data
        {
            let img = ome.images.get_mut(0)?;
            // MetadataTools.populatePixels(store, this, true) names the image
            // after the current file; a header `filename` then replaces it.
            img.name = hdr.image_name.clone().or_else(|| {
                self.path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            });
            // Java: if (date != null) store.setImageAcquisitionDate(new Timestamp(date), 0);
            if let Some(date) = &hdr.date {
                img.acquisition_date = Some(date.clone());
            }
            img.description = hdr.description.clone();
            if img.planes.is_empty() {
                for t in 0..meta.size_t.max(1) {
                    for c in 0..effective_c {
                        for z in 0..meta.size_z.max(1) {
                            img.planes.push(OmePlane {
                                the_z: z,
                                the_c: c,
                                the_t: t,
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }

        // link Instrument and Image
        let mut instrument = OmeInstrument {
            id: Some(create_lsid("Instrument", &[0])),
            microscope_model: hdr.microscope_model.clone(),
            microscope_manufacturer: hdr.microscope_manufacturer.clone(),
            ..Default::default()
        };

        // populate Laser data
        let laser = |i: usize, wavelength: Option<f64>| OmeLightSource {
            id: Some(create_lsid("LightSource", &[0, i])),
            light_source_type: Some("Laser".into()),
            laser_type: Some("Other".into()),
            laser_medium: Some("Other".into()),
            manufacturer: hdr.laser_manufacturer.clone(),
            model: hdr.laser_model.clone(),
            power: hdr.laser_power,
            wavelength: wavelength.filter(|w| *w > 0.0 && w.is_finite()),
            ..Default::default()
        };
        for (i, wave) in hdr.wavelengths.values().enumerate() {
            instrument.light_sources.push(laser(i, Some(*wave)));
        }
        if hdr.wavelengths.is_empty() && hdr.laser_manufacturer.is_some() {
            instrument.light_sources.push(laser(0, None));
        }

        // populate FilterSet data
        if hdr.filter_set_model.is_some() {
            let dichroic_id = create_lsid("Dichroic", &[0, 0]);
            let em_filter_id = create_lsid("Filter", &[0, 0]);
            let ex_filter_id = create_lsid("Filter", &[0, 1]);
            instrument.dichroics.push(OmeDichroic {
                id: Some(dichroic_id.clone()),
                model: hdr.dichroic_model.clone(),
                ..Default::default()
            });
            instrument.filters.push(OmeFilter {
                id: Some(em_filter_id.clone()),
                model: hdr.emission_model.clone(),
                ..Default::default()
            });
            instrument.filters.push(OmeFilter {
                id: Some(ex_filter_id.clone()),
                model: hdr.excitation_model.clone(),
                ..Default::default()
            });
            instrument.filter_sets.push(OmeFilterSet {
                id: Some(create_lsid("FilterSet", &[0, 0])),
                model: hdr.filter_set_model.clone(),
                dichroic_ref: Some(dichroic_id),
                emission_filter_ids: vec![em_filter_id],
                excitation_filter_ids: vec![ex_filter_id],
                ..Default::default()
            });
        }

        // populate Objective data
        instrument.objectives.push(OmeObjective {
            id: Some(create_lsid("Objective", &[0, 0])),
            model: hdr.objective_model.clone(),
            immersion: Some(hdr.immersion.clone().unwrap_or_else(|| "Other".into())),
            lens_na: hdr.lens_na,
            working_distance: hdr.working_distance,
            calibrated_magnification: hdr.magnification,
            correction: Some("Other".into()),
            ..Default::default()
        });

        // populate Detector data
        let detector_id = create_lsid("Detector", &[0, 0]);
        instrument.detectors.push(OmeDetector {
            id: Some(detector_id.clone()),
            manufacturer: hdr.detector_manufacturer.clone(),
            model: hdr.detector_model.clone(),
            detector_type: Some("Other".into()),
            ..Default::default()
        });
        ome.instruments = vec![instrument];

        // populate Experimenter data
        if let Some(last_name) = &hdr.last_name {
            ome.experimenters.push(OmeExperimenter {
                id: Some(create_lsid("Experimenter", &[0])),
                last_name: Some(last_name.clone()),
                ..Default::default()
            });
        }

        let img = ome.images.get_mut(0)?;
        img.instrument_ref = Some(0);
        img.objective_ref = Some(0);

        // populate Dimensions data
        // FormatTools.getPhysicalSize{X,Y,Z} drop non-positive values.
        let physical = |v: f64| (v > 0.0 && v.is_finite()).then_some(v);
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
        if !hdr.scales.is_empty() {
            // correct for missing units
            // sometimes, the units for the C axis are missing entirely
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
                    "x" if is_micron(unit) => {
                        if let Some(v) = physical(scale) {
                            img.physical_size_x = Some(v);
                        }
                    }
                    "y" if is_micron(unit) => {
                        if let Some(v) = physical(scale) {
                            img.physical_size_y = Some(v);
                        }
                    }
                    "z" | "depth" if is_micron(unit) => {
                        if let Some(v) = physical(scale) {
                            img.physical_size_z = Some(v);
                        }
                    }
                    "t" | "time" => {
                        if let Some(v) = time_scale_seconds(scale, unit) {
                            img.time_increment = Some(v);
                        }
                    }
                    _ => {}
                }
            }
        } else if let Some(sizes) = &hdr.extents {
            if let Some(x) = sizes.first().copied().and_then(physical) {
                img.physical_size_x = Some(x);
            }
            if let Some(y) = sizes
                .get(1)
                .map(|y| y / meta.size_y as f64)
                .and_then(physical)
            {
                img.physical_size_y = Some(y);
            }
        }

        // populate Plane data
        // `parameter t` timestamps (see PARAMETER_KEYS note).
        for (t, timestamp) in hdr.timestamps.iter().enumerate() {
            if t >= meta.size_t as usize {
                break;
            }
            let Some(delta_t) = timestamp.filter(|v| v.is_finite()) else {
                continue;
            };
            for plane in img.planes.iter_mut().filter(|p| p.the_t == t as u32) {
                plane.delta_t = Some(delta_t);
            }
        }

        // populate LogicalChannel data
        let wavelength = |waves: &Option<Vec<Option<f64>>>, i: usize| {
            waves
                .as_ref()
                .and_then(|w| w.get(i).copied().flatten())
                .filter(|w| *w > 0.0 && w.is_finite())
        };
        for (i, ch) in img.channels.iter_mut().enumerate() {
            if let Some(name) = hdr.channel_names.get(&i) {
                ch.name = Some(name.clone());
            }
            if let Some(&pinhole) = hdr.pinholes.get(&i) {
                ch.pinhole_size = Some(pinhole);
            }
            if let Some(w) = wavelength(&hdr.em_waves, i) {
                ch.emission_wavelength = Some(w);
            }
            if let Some(w) = wavelength(&hdr.ex_waves, i) {
                ch.excitation_wavelength = Some(w);
            }
            if let Some(&gain) = hdr.gains.get(&i) {
                ch.detector_settings_gain = Some(gain);
                ch.detector_ref = Some(detector_id.clone());
            }
        }

        // populate StagePosition and exposure data
        for plane in img.planes.iter_mut() {
            if let Some(pos) = &hdr.stage_pos {
                let unit = || Some("reference frame".to_string());
                if let Some(&Some(x)) = pos.first() {
                    plane.position_x = Some(x);
                    plane.position_x_unit = unit();
                }
                if let Some(&Some(y)) = pos.get(1) {
                    plane.position_y = Some(y);
                    plane.position_y_unit = unit();
                }
                if let Some(&Some(z)) = pos.get(2) {
                    plane.position_z = Some(z);
                    plane.position_z_unit = unit();
                }
            }
            if hdr.exposure_time.is_some() {
                plane.exposure_time = hdr.exposure_time;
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
    fn ics_calibration_follows_rgb_and_scalar_layouts() {
        let dir = tmp_dir("rgb_calibration");
        for (name, interval, rgb) in [
            ("volume.ics", Some(0.125), true),
            ("volume_pair.ids", None, true),
            ("scalar.ics", None, false),
            ("scalar_pair.ids", None, false),
        ] {
            let path = dir.join(name);
            let mut meta = ImageMetadata {
                size_x: 1,
                size_y: 1,
                size_c: if rgb { 3 } else { 1 },
                size_z: 2,
                size_t: 2,
                image_count: 4,
                is_rgb: rgb,
                is_interleaved: rgb,
                ..Default::default()
            };
            for (key, scale) in [
                ("PhysicalSizeX", 0.25),
                ("PhysicalSizeY", 0.5),
                ("PhysicalSizeZ", 2.0),
            ] {
                meta.series_metadata
                    .insert(key.into(), MetadataValue::Float(scale));
            }
            if let Some(dt) = interval {
                meta.series_metadata
                    .insert("TimeIncrement".into(), MetadataValue::Float(dt));
            }
            let mut writer = IcsWriter::new();
            writer.set_metadata(&meta).unwrap();
            writer.set_id(&path).unwrap();
            for plane in 0..4 {
                writer
                    .save_bytes(plane, &[1, 2, 3][..meta.size_c as usize])
                    .unwrap();
            }
            writer.close().unwrap();
            let mut reader = IcsReader::new();
            reader.set_id(&path).unwrap();
            let ome = reader.ome_metadata().unwrap();
            let image = &ome.images[0];
            assert_eq!(image.physical_size_x, Some(0.25));
            assert_eq!(image.physical_size_y, Some(0.5));
            assert_eq!(image.physical_size_z, Some(2.0));
            assert_eq!(image.time_increment, interval);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_writer_preserves_partial_spatial_calibration() {
        let dir = tmp_dir("partial_calibration");
        for rgb in [false, true] {
            let path = dir.join(if rgb { "color.ics" } else { "scalar.ids" });
            let mut meta = ImageMetadata {
                size_x: 1,
                size_y: 1,
                size_c: if rgb { 3 } else { 1 },
                is_rgb: rgb,
                is_interleaved: rgb,
                ..Default::default()
            };
            meta.series_metadata
                .insert("PhysicalSizeY".into(), MetadataValue::Float(1.0));
            let mut writer = IcsWriter::new();
            writer.set_metadata(&meta).unwrap();
            writer.set_id(&path).unwrap();
            writer
                .save_bytes(0, &[1, 2, 3][..meta.size_c as usize])
                .unwrap();
            writer.close().unwrap();
            let mut reader = IcsReader::new();
            reader.set_id(&path).unwrap();
            let ome = reader.ome_metadata().unwrap();
            let image = &ome.images[0];
            assert_eq!(image.physical_size_x, None);
            assert_eq!(image.physical_size_y, Some(1.0));
            assert_eq!(image.physical_size_z, None);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_writer_keeps_the_open_header_and_planes_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let pixels = dir.path().join("stack.ids");
        let other = dir.path().join("other.ics");
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_t: 2,
            image_count: 2,
            ..Default::default()
        };
        let mut writer = IcsWriter::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&pixels).unwrap();
        assert!(matches!(
            bytes_as_little_endian(&meta, &[1, 2]),
            Cow::Borrowed(_)
        ));
        writer.save_bytes(0, &[1, 2]).unwrap();
        assert!(writer.close().is_err());
        assert!(writer.set_metadata(&ImageMetadata::default()).is_err());
        assert!(writer.set_id(&other).is_err());
        assert!(!other.exists());
        writer.save_bytes(1, &[3, 4]).unwrap();
        writer.close().unwrap();
        assert_eq!(std::fs::read(&pixels).unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn ics_writer_preserves_header_on_failed_pixel_open_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let pixels = dir.path().join("stack.ids");
        let header = pixels.with_extension("ics");
        std::fs::write(&header, b"existing").unwrap();
        std::fs::create_dir(&pixels).unwrap();
        let mut writer = IcsWriter::new();
        writer
            .set_metadata(&ImageMetadata {
                size_x: 2,
                size_y: 1,
                ..Default::default()
            })
            .unwrap();
        assert!(writer.set_id(&pixels).is_err());
        assert_eq!(std::fs::read(&header).unwrap(), b"existing");
        std::fs::remove_dir(&pixels).unwrap();
        std::fs::write(&pixels, b"longer previous pixels").unwrap();
        std::fs::remove_file(&header).unwrap();
        std::fs::create_dir(&header).unwrap();
        assert!(writer.set_id(&pixels).is_err());
        assert_eq!(std::fs::read(&pixels).unwrap(), b"longer previous pixels");
        std::fs::remove_dir(&header).unwrap();
        writer.set_id(&pixels).unwrap();
        writer.save_bytes(0, &[3, 4]).unwrap();
        writer.close().unwrap();
        assert_eq!(std::fs::read(&pixels).unwrap(), [3, 4]);
        let mut reader = IcsReader::new();
        reader.set_id(&header).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [3, 4]);
    }

    #[test]
    fn ics_writer_checks_plane_size_and_count_before_creating_pair() {
        let dir = tempfile::tempdir().unwrap();
        let pixels = dir.path().join("stack.ids");
        let header = pixels.with_extension("ics");
        std::fs::write(&header, b"existing").unwrap();
        let mut writer = IcsWriter::new();
        for meta in [
            // Both the plane and the count fit individually, but their
            // product cannot be represented as a file offset.
            ImageMetadata {
                size_x: 65536,
                size_y: 65536,
                pixel_type: PixelType::Uint16,
                size_t: 1 << 31,
                ..Default::default()
            },
            ImageMetadata {
                size_x: 1 << 31,
                size_y: 1 << 31,
                pixel_type: PixelType::Uint32,
                ..Default::default()
            },
            ImageMetadata {
                size_x: 2,
                size_y: 1,
                size_z: 1 << 31,
                size_t: 2,
                ..Default::default()
            },
        ] {
            writer.set_metadata(&meta).unwrap();
            assert!(writer.set_id(&pixels).is_err());
            assert_eq!(std::fs::read(&header).unwrap(), b"existing");
            assert!(!pixels.exists());
        }
    }

    #[test]
    fn ics_writer_pairs_mixed_case_ids_with_matching_header() {
        let dir = tmp_dir("mixed_case_writer");
        let pixels = dir.join("stack.iDs");
        let header = dir.join("stack.iCs");
        let mut writer = IcsWriter::new();
        writer
            .set_metadata(&ImageMetadata {
                size_x: 2,
                size_y: 1,
                ..Default::default()
            })
            .unwrap();
        writer.set_id(&pixels).unwrap();
        writer.save_bytes(0, &[42, 43]).unwrap();
        writer.close().unwrap();
        for path in [&header, &pixels] {
            let mut reader = crate::registry::open_reader(path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [42, 43]);
        }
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
    fn ics_gzip_y_fast_crop_reads_columns_in_file_order() {
        let dir = tmp_dir("y_fast");
        let path = dir.join("columns.ics");
        let mut bytes = b"ics_version\t2.0\nlayout\torder\tbits y x\nlayout\tsizes\t8 524288 4\nrepresentation\tcompression\tgzip\nend\n".to_vec();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for col in 0..4 {
            let mut data = vec![0; 524288];
            data[1] = col + 1;
            data[2] = col + 5;
            gzip.write_all(&data).unwrap();
        }
        bytes.extend(gzip.finish().unwrap());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 0, 1, 4, 2).unwrap(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        // Both rows of the third and fourth columns share the second
        // decoder window, which starts at the first requested Y sample.
        let window = reader.pixels.as_ref().unwrap().window.as_ref().unwrap();
        assert_eq!(window.start, 1024 * 1024 + 1);
        reader.close().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_gzip_y_fast_strided_channels_keep_forward_window() {
        let dir = tmp_dir("y_strided");
        let path = dir.join("columns.ics");
        let mut bytes = b"ics_version\t2.0\nlayout\torder\tbits z y ch x\nlayout\tsizes\t8 2 262144 2 2\nrepresentation\tcompression\tgzip\nend\n".to_vec();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for run in 0..4 {
            let mut data = vec![0; 524288];
            data[3] = run + 1;
            data[5] = run + 5;
            gzip.write_all(&data).unwrap();
        }
        bytes.extend(gzip.finish().unwrap());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 0, 1, 2, 2).unwrap(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        let window = reader.pixels.as_ref().unwrap().window.as_ref().unwrap();
        assert_eq!(window.start, 1024 * 1024 + 3);
        reader.close().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ics_y_fast_mixed_channel_axes_scatter_whole_samples() {
        let dir = tmp_dir("y_mixed");
        let path = dir.join("columns.ics");
        let mut bytes =
            b"ics_version\t2.0\nlayout\torder\tbits z p y ch x\nlayout\tsizes\t16 2 2 2 2 2\nend\n"
                .to_vec();
        bytes.extend(0u8..64);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
            [34, 35, 38, 39, 50, 51, 54, 55, 42, 43, 46, 47, 58, 59, 62, 63]
        );
        reader.close().unwrap();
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
        assert_eq!(reader.series_count(), 0);
        assert!(matches!(
            reader.set_series(0),
            Err(BioFormatsError::NotInitialized)
        ));
        assert!(reader.ome_metadata().is_none());
        assert!(matches!(
            reader.open_bytes(0),
            Err(BioFormatsError::NotInitialized)
        ));
        assert!(matches!(
            reader.open_bytes_region(0, 0, 0, 1, 1),
            Err(BioFormatsError::NotInitialized)
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ics1_resolves_wrapped_companions_from_either_side() {
        let dir = tmp_dir("wrapped_pair");
        let ics = dir.join("stack.Ics.Gz");
        let ids = dir.join("stack.IDS.Bz2");
        let mut header = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        header.write_all(b"ics_version\t1.0\nlayout\torder\tbits x y\nlayout\tsizes\t8 2 2\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tcompression\tuncompressed\n").unwrap();
        std::fs::write(&ics, header.finish().unwrap()).unwrap();
        // Raw pixels start with TIFF magic. The registry must prefer the ICS pair.
        let mut pixels = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        pixels.write_all(b"II*\0").unwrap();
        std::fs::write(&ids, pixels.finish().unwrap()).unwrap();
        for path in [&ics, &ids] {
            let mut reader = crate::registry::open_reader(path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), b"II*\0");
            let mut cached = crate::registry::detect_reader_without_set_id(path).unwrap();
            cached.set_id(path).unwrap();
            assert_eq!(cached.open_bytes_region(0, 0, 1, 2, 1).unwrap(), b"*\0");
        }
        std::fs::remove_dir_all(dir).unwrap();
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
    fn ics_without_filename_key_names_image_after_current_file() {
        // MetadataTools.populatePixels(store, this, true) names the image
        // after the file when the header has no `filename` line.
        let dir = tmp_dir("no_filename_key");
        let ics = dir.join("unnamed_header.ics");
        std::fs::write(
            &ics,
            "ics_version\t1.0\nlayout\torder\tbits x y\nlayout\tsizes\t8 2 2\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tcompression\tuncompressed\n",
        )
        .unwrap();
        std::fs::write(dir.join("unnamed_header.ids"), [1, 2, 3, 4]).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].name.as_deref(), Some("unnamed_header.ics"));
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
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits x y z\nlayout\tsizes\t8 2 2 3\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nhistory\ttype\tFluorescenceLifetime\nhistory\tlabels\tx y t\n",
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
            "ics_version\t1.0\nfilename\t{}\nlayout\torder\tbits x y z\nlayout\tsizes\t8 3 2 2\nlayout\tsignificant_bits\t8\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nrepresentation\tbyte_order\t1 2 3 4\nrepresentation\tcompression\tuncompressed\nhistory\ttype\ttime resolved\nhistory\tlabels\tt x y\n",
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

    /// Java only enables the Gray Institute lifetime remap for
    /// `history type` "time resolved" / "FluorescenceLifetime".
    #[test]
    fn lifetime_remap_requires_java_history_type_values() {
        let dir = tmp_dir("lifetime_type");
        let ics = dir.join("plain_type.ics");
        let mut bytes = b"\t\nics_version\t2.0\nlayout\torder\tbits x y z\nlayout\tsizes\t8 2 2 3\nrepresentation\tformat\tinteger\nhistory\ttype\tlifetime\nhistory\tlabels\tx y t\nend\n".to_vec();
        bytes.extend(0u8..12);
        std::fs::write(&ics, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.size_z, meta.size_c), (3, 1));
        assert!(meta.modulo_c.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// MetadataTools.makeSaneDimensionOrder appends missing axes as X, Y, C, Z, T.
    #[test]
    fn dimension_order_appends_missing_axes_in_java_precedence() {
        assert_eq!(make_sane_dimension_order("XYT"), DimensionOrder::XYTCZ);
        assert_eq!(make_sane_dimension_order("XY"), DimensionOrder::XYCZT);
        assert_eq!(make_sane_dimension_order("XYZ"), DimensionOrder::XYZCT);
        assert_eq!(make_sane_dimension_order("XYTZ"), DimensionOrder::XYTZC);
    }

    #[test]
    fn key_tables_split_like_java_find_key_value() {
        let t = |s: &str| tokenize_ics_line(s);
        assert_eq!(
            find_key_value(&t("history objective NA 1.4"), HISTORY_KEYS),
            ("history objective NA".to_string(), "1.4".to_string())
        );
        assert_eq!(
            find_key_value(&t("history step1 name GFP"), HISTORY_KEYS),
            ("history step1 name".to_string(), "GFP".to_string())
        );
        assert_eq!(
            find_key_value(&t("history acquisition acquire.foo 3"), HISTORY_KEYS),
            (
                "history acquisition acquire.foo".to_string(),
                "3".to_string()
            )
        );
        // Unknown keys fall back to the category token.
        assert_eq!(
            find_key_value(&t("history zzz 1 2"), HISTORY_KEYS),
            ("history".to_string(), "zzz 1 2".to_string())
        );
        assert!(regex_matches("view3", r"view\d"));
        assert!(!regex_matches("view", r"view\d"));
        assert!(regex_matches("(background)", r"\(background\)"));
    }

    /// Java ICSReader populates plane positions/exposure, case-insensitive
    /// sensor wavelengths, objective/experimenter/gain metadata, and drops
    /// non-positive physical sizes (FormatTools.getPhysicalSize*).
    #[test]
    fn history_and_sensor_metadata_populate_ome_like_java() {
        let dir = tmp_dir("history_meta");
        let ics = dir.join("meta.ics");
        let mut bytes = b"\t\nics_version\t2.0\nfilename\tfoo\nlayout\torder\tbits\tx\ty\tz\nlayout\tsizes\t8\t3\t2\t4\nrepresentation\tformat\tinteger\nrepresentation\tsign\tunsigned\nhistory\tstage_xyzum\t1.5 2.5 3.5\nhistory\tExposure\t0.25 s\nhistory\tauthor\tSmith\nhistory\tobjective\tPlanApo\nhistory\tobjective NA\t1.4\nhistory\tobjective mag\t63\nhistory\tother text\thello\nhistory\tgain1\t2.5\nsensor\ts_params\tlambdaem\t500\nsensor\ts_params\tPinholeRadius\t100\nsensor\ts_params\tNumAperture\t1.2\nparameter\tscale\t1 -0.5 0.6 0.7\nparameter\tunits\tbits um um um\nend\n".to_vec();
        bytes.extend(0u8..24);
        std::fs::write(&ics, bytes).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(image.physical_size_x, None);
        assert_eq!(image.physical_size_y, Some(0.6));
        assert_eq!(image.physical_size_z, Some(0.7));
        assert_eq!(image.description.as_deref(), Some("hello"));
        assert_eq!(image.channels[0].emission_wavelength, Some(500.0));
        assert_eq!(image.channels[0].pinhole_size, Some(100.0));
        assert_eq!(image.channels[0].detector_settings_gain, Some(2.5));
        assert_eq!(image.planes.len(), 4);
        for plane in &image.planes {
            assert_eq!(
                (plane.position_x, plane.position_y, plane.position_z),
                (Some(1.5), Some(2.5), Some(3.5))
            );
            assert_eq!(plane.position_x_unit.as_deref(), Some("reference frame"));
            assert_eq!(plane.exposure_time, Some(0.25));
        }
        let objective = &ome.instruments[0].objectives[0];
        assert_eq!(objective.model.as_deref(), Some("PlanApo"));
        assert_eq!(objective.lens_na, Some(1.4));
        assert_eq!(objective.calibrated_magnification, Some(63.0));
        assert_eq!(objective.immersion.as_deref(), Some("Other"));
        assert_eq!(ome.experimenters[0].last_name.as_deref(), Some("Smith"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Java derives the .ids companion by incrementing the second-to-last
    /// path character, so `.Ics` pairs with `.Ids`.
    #[test]
    fn ics1_companion_keeps_mixed_case_extension_like_java() {
        let dir = tmp_dir("mixed_case");
        let ics = dir.join("Mixed.Ics");
        std::fs::write(&ics, "\t\nics_version\t1.0\nlayout\torder\tbits\tx\ty\nlayout\tsizes\t8\t2\t2\nrepresentation\tformat\tinteger\nend\n").unwrap();
        std::fs::write(dir.join("Mixed.Ids"), [1, 2, 3, 4]).unwrap();
        let mut reader = IcsReader::new();
        reader.set_id(&ics).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4]);
        reader.set_id(&dir.join("Mixed.Ids")).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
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
    meta: Option<ImageMetadata>,
    /// Java `pixels`: the ICS2 file itself, or the ICS1 `.ids` companion.
    pixels: Option<File>,
    /// Java `pixelOffset`: start of plane 0 in `pixels`.
    pixel_offset: u64,
    /// Planes written so far (planes arrive in order, as for the other
    /// stack writers; Java seeks to each plane's XYZTC slot the same way).
    planes_written: usize,
}

impl IcsWriter {
    pub fn new() -> Self {
        IcsWriter {
            meta: None,
            pixels: None,
            pixel_offset: 0,
            planes_written: 0,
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

fn bytes_as_little_endian<'a>(meta: &ImageMetadata, data: &'a [u8]) -> Cow<'a, [u8]> {
    let bps = meta.pixel_type.bytes_per_sample();
    if meta.is_little_endian || bps <= 1 {
        return Cow::Borrowed(data);
    }
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(bps) {
        chunk.reverse();
    }
    Cow::Owned(out)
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
    let physical_x = metadata_f64(meta, "PhysicalSizeX");
    let physical_y = metadata_f64(meta, "PhysicalSizeY");
    let physical_z = metadata_f64(meta, "PhysicalSizeZ");
    let time_increment = metadata_f64(meta, "TimeIncrement");

    // Both ICSReader implementations pair scales with layout axes by
    // position. Move the channel scale with the leading RGB channel axis.
    let mut scales = [
        "1".to_string(),
        physical_x.unwrap_or(1.0).to_string(),
        physical_y.unwrap_or(1.0).to_string(),
        physical_z.unwrap_or(1.0).to_string(),
        time_increment.unwrap_or(1.0).to_string(),
        "1".to_string(),
    ];
    // Both readers interpret absent units as micrometers or milliseconds.
    // Distinguish placeholder scales from explicit 1 µm or 1 s measurements.
    let spatial_unit = |value: Option<f64>| {
        if value.is_some() {
            "micrometers"
        } else {
            "undefined"
        }
    };
    let mut units = [
        "bits",
        spatial_unit(physical_x),
        spatial_unit(physical_y),
        spatial_unit(physical_z),
        if time_increment.is_some() {
            "seconds"
        } else {
            "undefined"
        },
        "channels",
    ];
    if meta.is_rgb {
        scales[1..].rotate_right(1);
        units[1..].rotate_right(1);
    }
    (scales.join(" "), units.join(" "))
}

impl FormatWriter for IcsWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ics") || e.eq_ignore_ascii_case("ids"))
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if self.pixels.is_some() {
            return Err(BioFormatsError::Format(
                "ICS: close the current file first".into(),
            ));
        }
        self.meta = Some(meta.clone());
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        if self.pixels.is_some() {
            return Err(BioFormatsError::Format(
                "ICS: close the current file first".into(),
            ));
        }
        let meta = self
            .meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        let plane_len = crate::formats::stack_writer::expected_plane_len("ICS", meta)?;
        let plane_count = crate::formats::stack_writer::expected_plane_count("ICS", meta)?;
        let write_ics1_pair = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ids"))
            .unwrap_or(false);
        let metadata_path = if write_ics1_pair {
            crate::common::io::companion_path(path, "ics")
        } else {
            path.to_path_buf()
        };

        // Build the header first so the final file size can be validated
        // before opening either destination.
        let mut f = Vec::new();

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
            ics_writer_byte_order(meta)
        )
        .map_err(BioFormatsError::Io)?;
        write!(f, "representation\tcompression\tuncompressed\r\n").map_err(BioFormatsError::Io)?;
        let (scale, units) = ics_parameter_scale_and_units(meta);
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

        // Java: pixelOffset = out.getFilePointer() (ICS2) or 0 (.ids).
        let pixel_offset = if write_ics1_pair { 0 } else { f.len() as u64 };
        (plane_len as u64)
            .checked_mul(u64::from(plane_count))
            .and_then(|n| n.checked_add(pixel_offset))
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or_else(|| BioFormatsError::Format("ICS: output file size overflows".into()))?;
        let pixels = if write_ics1_pair {
            // Opening the second member can fail independently. Preserve
            // existing contents until both handles are available.
            let mut options = File::options();
            options.write(true).create(true).truncate(false);
            let mut header = options.open(metadata_path)?;
            let pixels = options.open(path)?;
            header.set_len(0)?;
            header.write_all(&f)?;
            pixels.set_len(0)?;
            pixels
        } else {
            let mut pixels = File::create(metadata_path)?;
            pixels.write_all(&f)?;
            pixels
        };
        self.pixels = Some(pixels);
        self.pixel_offset = pixel_offset;
        self.planes_written = 0;
        Ok(())
    }

    fn save_bytes(&mut self, idx: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "ICS",
            meta,
            self.planes_written,
            idx,
            data.len(),
        )?;
        let plane_size = data.len();
        let pixels = self
            .pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;

        // Java: realIndex = getIndex(outputOrder="XYZTC", getZCTCoords(order, no)).
        let (z, c, t) = ics_plane_coords(meta, idx);
        let real_index = ics_xyztc_index(meta, z, c, t);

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
            Cow::Owned(interleaved)
        } else {
            bytes_as_little_endian(meta, data)
        };
        pixels.seek(SeekFrom::Start(
            self.pixel_offset + real_index as u64 * plane_size as u64,
        ))?;
        pixels.write_all(&plane)?;
        self.planes_written += 1;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if self.pixels.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
        crate::formats::stack_writer::validate_complete("ICS", meta, self.planes_written)?;
        self.meta = None;
        self.pixels = None;
        self.pixel_offset = 0;
        self.planes_written = 0;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}
