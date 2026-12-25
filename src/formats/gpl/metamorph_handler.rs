//! Port of `loci.formats.in.MetamorphHandler`: the SAX handler that
//! accumulates per-plane metadata from a MetaMorph `<MetaData>` XML comment.
//!
//! Shared by `MetamorphReader` (`metamorph.rs`) and `MetamorphTiffReader`
//! (`tiff_wrappers.rs`), as in Java.

use std::collections::HashMap;

use crate::common::metadata::MetadataValue;

/// Java `MetamorphHandler`. Java hands the handler a reference to the reader's
/// metadata `Hashtable`; Rust owns the table (`metadata`) and the caller merges
/// it back after parsing.
#[derive(Default)]
pub(crate) struct MetamorphHandler {
    // -- Fields --
    pub(crate) metadata: Option<HashMap<String, MetadataValue>>,

    pub(crate) timestamps: Vec<String>,
    pub(crate) image_name: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) wavelengths: Vec<i32>,
    pub(crate) z_positions: Vec<f64>,
    pub(crate) pixel_size_x: f64,
    pub(crate) pixel_size_y: f64,
    pub(crate) temperature: f64,
    pub(crate) lens_na: f64,
    pub(crate) lens_ri: f64,
    pub(crate) binning: Option<String>,
    pub(crate) read_out_rate: f64,
    pub(crate) zoom: f64,
    /// Java `Length positionX` (always `UNITS.REFERENCEFRAME`).
    pub(crate) position_x: Option<f64>,
    /// Java `Length positionY` (always `UNITS.REFERENCEFRAME`).
    pub(crate) position_y: Option<f64>,
    pub(crate) exposures: Vec<Option<f64>>,
    pub(crate) channel_name: Option<String>,
    pub(crate) channel_names: Vec<String>,
    pub(crate) stage_label: Option<String>,
    pub(crate) gain: Option<f64>,
    pub(crate) dual_camera: bool,
}

impl MetamorphHandler {
    // -- Constructor --

    /// Java `MetamorphHandler()`.
    pub(crate) fn new() -> Self {
        Self::with_metadata(None)
    }

    /// Java `MetamorphHandler(Hashtable metadata)`.
    pub(crate) fn with_metadata(metadata: Option<HashMap<String, MetadataValue>>) -> Self {
        MetamorphHandler {
            metadata,
            ..Default::default()
        }
    }

    // -- DefaultHandler API methods --

    /// Java `MetamorphHandler.startElement`.
    pub(crate) fn start_element(&mut self, attributes: &HashMap<String, String>) {
        let id = attributes.get("id").map(String::as_str);
        let value = attributes.get("value").map(String::as_str);
        let mut delim = " #13; #10;";
        if let Some(value) = value {
            if !value.contains(delim) {
                delim = "&#13;&#10;";
            }
        }
        let (Some(id), Some(value)) = (id, value) else {
            return;
        };
        if id == "Description" {
            if let Some(metadata) = self.metadata.as_mut() {
                metadata.remove("Comment");
            }

            let mut k: Option<String> = None;
            let mut freeform = true;
            let mut freeform_description = String::new();

            if value.contains(delim) {
                let mut current_index: isize = -(delim.len() as isize);
                while current_index != -1 {
                    current_index += delim.len() as isize;
                    let start = current_index as usize;
                    let next_index = value[start..].find(delim).map(|n| n + start);

                    let line = match next_index {
                        None => &value[start..],
                        Some(next) => &value[start..next],
                    };
                    current_index = next_index.map(|n| n as isize).unwrap_or(-1);

                    if line.starts_with("Exposure: ") {
                        freeform = false;
                        if let Some(metadata) = self.metadata.as_mut() {
                            metadata.insert(
                                "User Description".to_string(),
                                MetadataValue::String(freeform_description.trim().to_string()),
                            );
                        }
                    }

                    if freeform {
                        freeform_description.push_str(line);
                        freeform_description.push('\n');
                    } else if let Some(colon) = line.find(':') {
                        let key = line[..colon].trim().to_string();
                        let v = line[colon + 1..].trim().to_string();
                        if let Some(metadata) = self.metadata.as_mut() {
                            metadata.insert(key.clone(), MetadataValue::String(v.clone()));
                        }
                        self.check_key(&key, &v);
                        k = Some(key);
                    } else {
                        // prevent non-key/value lines from being lost
                        if let (Some(metadata), Some(k)) = (self.metadata.as_mut(), k.as_ref()) {
                            metadata.insert(k.clone(), MetadataValue::String(k.clone()));
                        }
                    }
                }
            } else {
                let mut value = value.to_string();
                let mut colon = value.find(':');
                while let Some(c) = colon {
                    let k = value[..c].to_string();
                    // value.lastIndexOf(" ", value.indexOf(":", colon + 1))
                    let next_colon = value[c + 1..].find(':').map(|n| n + c + 1);
                    let space = match next_colon {
                        // Java lastIndexOf(" ", -1) is -1.
                        None => None,
                        Some(from) => value[..(from + 1).min(value.len())].rfind(' '),
                    };
                    let space = space.unwrap_or(value.len());
                    let v = if space > c {
                        value[c + 1..space].trim().to_string()
                    } else {
                        String::new()
                    };
                    if let Some(metadata) = self.metadata.as_mut() {
                        metadata.insert(k.clone(), MetadataValue::String(v.clone()));
                    }
                    value = value[space..].trim().to_string();
                    colon = value.find(':');
                    self.check_key(&k, &v);
                }
            }
        } else {
            if let Some(metadata) = self.metadata.as_mut() {
                metadata.insert(id.to_string(), MetadataValue::String(value.to_string()));
            }
            self.check_key(id, value);
        }
    }

    // -- Helper methods --

    /// Java `MetamorphHandler.checkKey`: check if the value needs to be saved.
    fn check_key(&mut self, key: &str, value: &str) {
        if let Some(double_value) = Self::parse_double(value) {
            if key == "Temperature" {
                self.temperature = double_value;
            } else if key == "spatial-calibration-x" {
                self.pixel_size_x = double_value;
            } else if key == "spatial-calibration-y" {
                self.pixel_size_y = double_value;
            } else if key == "z-position" {
                self.z_positions.push(double_value);
            } else if key == "_MagNA_" {
                self.lens_na = double_value;
            } else if key == "_MagRI_" {
                self.lens_ri = double_value;
            } else if key == "Readout Frequency" {
                self.read_out_rate = double_value;
            } else if key == "zoom-percent" {
                self.zoom = double_value;
            } else if key == "stage-position-x" {
                self.position_x = Some(double_value);
                if let Some(metadata) = self.metadata.as_mut() {
                    metadata.insert(
                        "X position for position #1".to_string(),
                        MetadataValue::Float(double_value),
                    );
                }
            } else if key == "stage-position-y" {
                self.position_y = Some(double_value);
                if let Some(metadata) = self.metadata.as_mut() {
                    metadata.insert(
                        "Y position for position #1".to_string(),
                        MetadataValue::Float(double_value),
                    );
                }
            }
        }
        if key == "wavelength" {
            // usually this key represents an integer wavelength in nm
            // sometimes it can be a more descriptive string with no
            // usable value in nm
            if let Ok(w) = value.parse::<i32>() {
                self.wavelengths.push(w);
            }
        } else if key == "acquisition-time-local" {
            self.date = Some(value.to_string());
            self.timestamps.push(value.to_string());
        } else if key == "image-name" {
            self.image_name = Some(value.to_string());
        } else if key == "Binning" {
            self.binning = Some(value.to_string());
        } else if key == "Speed" {
            let value = match value.find(' ') {
                Some(space) if space > 0 => &value[..space],
                _ => value,
            };
            if let Some(rate) = Self::parse_double(value.trim()) {
                self.read_out_rate = rate;
            }
        } else if key == "Exposure" {
            let value = match value.find(' ') {
                Some(space) => &value[..space],
                None => value,
            };
            // exposure times are stored in milliseconds, we want them in seconds
            let exposure = Self::parse_double(value).map(|e| e / 1000.0);
            self.exposures.push(exposure);
        } else if key == "_IllumSetting_" {
            if self.channel_name.is_none() {
                self.channel_name = Some(value.to_string());
            }
            self.channel_names.push(value.to_string());
        } else if key == "stage-label" {
            self.stage_label = Some(value.to_string());
        } else if key.ends_with("Gain") && self.gain.is_none() {
            let cleaned: String = value.chars().filter(|c| *c != 'x' && *c != 'X').collect();
            if let Some(v) = Self::parse_double(&cleaned) {
                self.gain = Some(v);
            }
        } else if key.starts_with("Dual Camera") {
            // Determine if image has been already split by Metamorph.
            // Metamorph seems to add the wavelength number to the end
            // of the Description field when splitting. Example:
            // Dual Camera Time Difference: 7 msec 561
            match value.rfind(' ') {
                // unknown value format, assume dual camera
                None => self.dual_camera = true,
                // Double.parseDouble (not DataTools.parseDouble) is intentional
                Some(space) => match value[space..].trim().parse::<f64>() {
                    // last number is a wavelength and indicates this dual camera
                    // image has been split
                    Ok(_) => self.dual_camera = false,
                    // last token is not a number, so image has not been split
                    Err(_) => self.dual_camera = true,
                },
            }
        }
    }

    /// Java `MetamorphHandler.parseDouble`: remove '+' before parsing doubles.
    /// Scientific notation values may be stored as -1e+006 or similar.
    fn parse_double(v: &str) -> Option<f64> {
        // DataTools.parseDouble -> Double.valueOf (which trims whitespace).
        v.replace('+', "").trim().parse::<f64>().ok()
    }
}

/// Adapter for `loci.common.xml.XMLTools.sanitizeXML`: ISO control characters
/// other than LF, TAB and CR (and undefined characters) become spaces; `&#`
/// loses its `&`.
pub(crate) fn sanitize_xml(s: &str) -> String {
    let mut c: Vec<char> = s.chars().collect();
    for i in 0..c.len() {
        if (c[i].is_control() && c[i] != '\n' && c[i] != '\t' && c[i] != '\r')
            || c[i] == '\u{FFFE}'
            || c[i] == '\u{FFFF}'
        {
            c[i] = ' ';
        }
        // eliminate invalid &# sequences
        if i > 0 && c[i - 1] == '&' && c[i] == '#' {
            c[i - 1] = ' ';
        }
    }
    c.into_iter().collect()
}

/// Adapter for `loci.common.xml.XMLTools.parseXML(String, DefaultHandler)`
/// driving a `MetamorphHandler`: every start element's attributes go to
/// `startElement`. Java swallows parse errors (the callers catch
/// `IOException`, and `parseXML` logs `SAXException`), so a malformed tail
/// simply stops the parse.
pub(crate) fn parse_xml(xml: &str, handler: &mut MetamorphHandler) {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) | Ok(Event::Empty(element)) => {
                let mut attributes = HashMap::new();
                for attribute in element.attributes().flatten() {
                    let name = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
                    if let Some(value) =
                        crate::common::xml::decode_xml_attr(attribute, reader.decoder())
                    {
                        attributes.insert(name, value);
                    }
                }
                handler.start_element(&attributes);
            }
            Ok(Event::Eof) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(handler: &mut MetamorphHandler, id: &str, value: &str) {
        let mut attrs = HashMap::new();
        attrs.insert("id".to_string(), id.to_string());
        attrs.insert("value".to_string(), value.to_string());
        handler.start_element(&attrs);
    }

    #[test]
    fn metamorph_handler_sanitized_description_splits_lines() {
        // XMLTools.sanitizeXML turns "&#13;&#10;" into " #13; #10;", which is
        // Java's default Description line delimiter.
        let xml = "<MetaData><prop id=\"Description\" type=\"string\" value=\"Free text&#13;&#10;Exposure: 50 ms&#13;&#10;Binning: 2 x 2&#13;&#10;Temperature: -8&#13;&#10;\"/><PlaneInfo><prop id=\"spatial-calibration-x\" type=\"float\" value=\"0.65\"/><prop id=\"stage-position-x\" type=\"float\" value=\"70360.2\"/><prop id=\"wavelength\" type=\"float\" value=\"425\"/><prop id=\"acquisition-time-local\" type=\"time\" value=\"20240816 12:49:43.921\"/></PlaneInfo></MetaData>";
        let mut handler = MetamorphHandler::with_metadata(Some(HashMap::new()));
        parse_xml(&sanitize_xml(xml), &mut handler);
        assert_eq!(handler.exposures, vec![Some(0.05)]);
        assert_eq!(handler.binning.as_deref(), Some("2 x 2"));
        assert_eq!(handler.temperature, -8.0);
        assert_eq!(handler.pixel_size_x, 0.65);
        assert_eq!(handler.position_x, Some(70360.2));
        assert_eq!(handler.wavelengths, vec![425]);
        assert_eq!(
            handler.timestamps,
            vec!["20240816 12:49:43.921".to_string()]
        );
        let metadata = handler.metadata.as_ref().unwrap();
        assert!(matches!(
            metadata.get("User Description"),
            Some(MetadataValue::String(s)) if s == "Free text"
        ));
        assert!(matches!(
            metadata.get("Binning"),
            Some(MetadataValue::String(s)) if s == "2 x 2"
        ));
    }

    #[test]
    fn metamorph_handler_single_line_description_and_dual_camera() {
        let mut handler = MetamorphHandler::new();
        prop(&mut handler, "Description", "Exposure: 100 ms Gain: 2x");
        assert_eq!(handler.exposures, vec![Some(0.1)]);
        assert_eq!(handler.gain, Some(2.0));
        prop(&mut handler, "Dual Camera Time Difference", "7 msec 561");
        assert!(!handler.dual_camera);
        prop(&mut handler, "Dual Camera Time Difference", "7 msec");
        assert!(handler.dual_camera);
    }
}
