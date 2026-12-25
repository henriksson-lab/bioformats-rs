//! Whole-slide TIFF-based format reader.
//!
//! Wraps TiffReader and enriches metadata with vendor-specific information:
//! - **Aperio SVS** (.svs) — parses `|key=value` pairs from ImageDescription
//!   for magnification, microns-per-pixel, date, etc.
//! - Also supports: Ventana BIF, Hamamatsu NDPI, Leica SCN, Olympus VSI, AFI.

use std::path::Path;

use crate::common::compressed::{CompressedExtractionSupport, CompressedTile, CompressedTileMode};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{ImageMetadata, MetadataValue};
use crate::common::reader::FormatReader;

pub struct SvsReader {
    inner: crate::tiff::TiffReader,
    public_series: Vec<(usize, usize)>,
    current_public_series: usize,
    current_public_metadata: Option<ImageMetadata>,
    flattened_resolutions: bool,
    /// Java `getMetadataOptions()`.
    metadata_options: crate::common::metadata::MetadataOptions,
}

impl SvsReader {
    pub fn new() -> Self {
        SvsReader {
            inner: crate::tiff::TiffReader::new(),
            public_series: Vec::new(),
            current_public_series: 0,
            current_public_metadata: None,
            flattened_resolutions: true,
            metadata_options: Default::default(),
        }
    }

    fn rebuild_public_series(&mut self) -> Result<()> {
        self.public_series.clear();
        for (series_index, series) in self.inner.series_list().iter().enumerate() {
            let resolution_count = series.metadata.resolution_count.max(1) as usize;
            if self.flattened_resolutions {
                for resolution in 0..resolution_count {
                    self.public_series.push((series_index, resolution));
                }
            } else {
                self.public_series.push((series_index, 0));
            }
        }
        self.set_public_series(0)
    }

    fn set_public_series(&mut self, series: usize) -> Result<()> {
        let &(logical_series, resolution) = self
            .public_series
            .get(series)
            .ok_or(BioFormatsError::SeriesOutOfRange(series))?;
        self.inner.set_series(logical_series)?;
        self.inner.set_resolution(resolution)?;
        let mut meta = self.inner.metadata_at(logical_series, resolution)?;
        if self.flattened_resolutions {
            meta.resolution_count = 1;
        }
        // SVSReader.initStandardMetadata: ms.thumbnail = s != 0 for every core
        // index, so every resolution and extra image after the first is one.
        meta.thumbnail = (logical_series, resolution) != (0, 0);
        self.current_public_series = series;
        self.current_public_metadata = Some(meta);
        Ok(())
    }

    fn current_inner_resolution(&self) -> usize {
        self.public_series
            .get(self.current_public_series)
            .map(|&(_, resolution)| resolution)
            .unwrap_or(0)
    }

    /// Mirror Java `SVSReader.isThisType(String, true)`: when suffix detection
    /// is not enough, inspect the first TIFF IFD's ImageDescription and require
    /// an Aperio description plus more than one IFD.
    fn is_this_type_from_bytes(header: &[u8]) -> bool {
        let cursor = std::io::Cursor::new(header);
        let mut parser = match crate::tiff::parser::TiffParser::new(cursor) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let ifds = match parser.read_ifds() {
            Ok(ifds) => ifds,
            Err(_) => return false,
        };
        if ifds.len() <= 1 {
            return false;
        }
        ifds.first()
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
            .map(|desc| desc.starts_with("Aperio Image"))
            .unwrap_or(false)
    }

    /// Parse Aperio SVS ImageDescription metadata.
    /// Format: "Aperio ...|key=value|key=value|..."
    fn parse_aperio_metadata(&mut self) {
        let desc = {
            let series = self.inner.series_list();
            if series.is_empty() {
                return;
            }
            series[0]
                .metadata
                .series_metadata
                .get("ImageDescription")
                .and_then(|v| {
                    if let MetadataValue::String(s) = v {
                        Some(s.clone())
                    } else {
                        None
                    }
                })
        };
        let Some(desc) = desc else { return };
        if !desc.starts_with("Aperio") {
            return;
        }

        // SVSReader.initStandardMetadata: split lines on '\n' and tokens on
        // '|'; tokens without '=' are the "Comment", others are series
        // metadata under the trimmed key. Java appends repeated Dye values to
        // dyeNames, so keep those separately from the one-value metadata map.
        let mut vendor_meta = std::collections::HashMap::new();
        let mut dye_names = Vec::new();
        let mut comment = None;
        for line in desc.split('\n') {
            // String.split("[|]") drops trailing empty tokens.
            let mut tokens: Vec<&str> = line.split('|').collect();
            while tokens.last() == Some(&"") {
                tokens.pop();
            }
            for t in tokens {
                let Some(eq) = t.find('=') else {
                    comment = Some(t.to_string());
                    continue;
                };
                let key = t[..eq].trim().to_string();
                let val = t[eq + 1..].trim().to_string();
                if key == "Dye" {
                    dye_names.push(val.clone());
                }
                vendor_meta.insert(key, MetadataValue::String(val));
            }
        }

        // Also try to extract microns-per-pixel and magnification as OME-like metadata
        let mpp = vendor_meta.get("MPP").and_then(|v| {
            if let MetadataValue::String(s) = v {
                s.parse::<f64>().ok()
            } else {
                None
            }
        });
        let mag = vendor_meta.get("AppMag").and_then(|v| {
            if let MetadataValue::String(s) = v {
                s.parse::<f64>().ok()
            } else {
                None
            }
        });

        let series = self.inner.series_list_mut();
        if let Some(s) = series.first_mut() {
            // Store vendor metadata under Java's keys; the `aperio.` names
            // are kept as aliases for existing callers.
            if let Some(comment) = comment {
                s.metadata
                    .series_metadata
                    .insert("Comment".into(), MetadataValue::String(comment));
            }
            for (k, v) in vendor_meta {
                s.metadata
                    .series_metadata
                    .insert(format!("aperio.{}", k), v.clone());
                s.metadata.series_metadata.insert(k, v);
            }
            for (i, name) in dye_names.iter().enumerate() {
                s.metadata.series_metadata.insert(
                    format!("aperio.Dye.{i}"),
                    MetadataValue::String(name.clone()),
                );
                s.metadata.series_metadata.insert(
                    format!("channel.{i}.name"),
                    MetadataValue::String(name.clone()),
                );
            }
            if let Some(MetadataValue::String(value)) =
                s.metadata.series_metadata.get("aperio.Emission Wavelength")
            {
                if let Ok(wave) = value.parse::<f64>() {
                    s.metadata.series_metadata.insert(
                        "channel.0.emission_wavelength".into(),
                        MetadataValue::Float(wave),
                    );
                }
            }
            if let Some(MetadataValue::String(value)) = s
                .metadata
                .series_metadata
                .get("aperio.Excitation Wavelength")
            {
                if let Ok(wave) = value.parse::<f64>() {
                    s.metadata.series_metadata.insert(
                        "channel.0.excitation_wavelength".into(),
                        MetadataValue::Float(wave),
                    );
                }
            }
            // Store magnification
            if let Some(m) = mag {
                s.metadata
                    .series_metadata
                    .insert("objective.magnification".into(), MetadataValue::Float(m));
            }
            if let Some(m) = mpp {
                s.metadata
                    .series_metadata
                    .insert("pixel.size.um".into(), MetadataValue::Float(m));
            }
        }
    }
}

impl Default for SvsReader {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Pyramid TIFF (Faas-format) — faithful port of Java
// loci.formats.in.PyramidTiffReader (extends BaseTiffReader).
// ---------------------------------------------------------------------------
/// Pyramid TIFF (`.tif` / `.tiff`).
///
/// Faithful port of Java `loci.formats.in.PyramidTiffReader`. The pyramid is
/// stored as the main IFD chain (one top-level IFD per resolution level, each
/// successively smaller). Java's `initStandardMetadata()` collapses those IFDs
/// into a single series whose `resolutionCount` equals the number of IFDs; we
/// mirror that by regrouping the inner `TiffReader`'s per-IFD series into one
/// multi-resolution series.
///
/// Detection mirrors Java `isThisType(RandomAccessInputStream)`: parse the
/// first IFD's SOFTWARE tag and require it contains the substring `Faas`, so
/// this reader only claims genuine Faas pyramid TIFFs (distinct from Aperio
/// `SvsReader` above and the crate's generic SubIFD-pyramid `TiffReader`).
pub struct PyramidTiffReader {
    inner: crate::tiff::TiffReader,
    thumbnail_ifds: Vec<usize>,
    flattened_resolutions: bool,
    current_public_series: usize,
    flattened_metadata: Option<ImageMetadata>,
    /// Java `getMetadataOptions()`.
    metadata_options: crate::common::metadata::MetadataOptions,
}

impl PyramidTiffReader {
    pub fn new() -> Self {
        PyramidTiffReader {
            inner: crate::tiff::TiffReader::new(),
            thumbnail_ifds: Vec::new(),
            flattened_resolutions: true,
            current_public_series: 0,
            flattened_metadata: None,
            metadata_options: Default::default(),
        }
    }

    /// Mirror Java `PyramidTiffReader.isThisType(RandomAccessInputStream)`:
    /// parse the first IFD, read its SOFTWARE tag, and require it contains the
    /// substring `Faas`. Operates on whatever header bytes are available; if the
    /// SOFTWARE value lies beyond the supplied window the parse fails gracefully
    /// and detection returns `false`.
    fn is_this_type_from_bytes(header: &[u8]) -> bool {
        let cursor = std::io::Cursor::new(header);
        let mut parser = match crate::tiff::parser::TiffParser::new(cursor) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let offset = parser.first_ifd_offset;
        let ifd = match parser.read_ifd(offset) {
            Ok((ifd, _)) => ifd,
            Err(_) => return false,
        };
        match ifd
            .get(crate::tiff::ifd::tag::SOFTWARE)
            .and_then(|v| v.as_str())
        {
            Some(software) => software.contains("Faas"),
            None => false,
        }
    }

    /// Mirror Java `PyramidTiffReader.initStandardMetadata()`: repopulate the
    /// core metadata so the `ifds.size()` top-level IFDs become a single series
    /// with `resolutionCount == ifds.size()` (series 0, level 0 = full
    /// resolution; the remaining IFDs are successively smaller sub-resolutions).
    ///
    /// The inner `TiffReader` already parses each differently-sized top-level
    /// IFD into its own series (`build_series` groups by dimensions). We collapse
    /// those into one multi-resolution series by moving the trailing series'
    /// IFD indices into `sub_resolutions` of the first.
    fn init_standard_metadata(&mut self) -> Result<()> {
        let original = self.inner.metadata().series_metadata.clone();
        // Java builds one resolution core per main IFD, including equally sized IFDs.
        self.inner.split_ifds_into_single_ifd_series_xyczt()?;
        if let Some(first) = self.inner.series_list_mut().first_mut() {
            first.metadata.series_metadata.extend(original);
        }
        // MinimalTiffReader.initFile separates reduced main IFDs from the
        // image IFD list before PyramidTiffReader builds resolution cores.
        self.thumbnail_ifds = (0..self.inner.ifd_count())
            .filter(|index| {
                self.inner.ifd_count() > 1
                    && self
                        .inner
                        .ifd(*index)
                        .and_then(|ifd| ifd.get_u32(crate::tiff::ifd::tag::NEW_SUBFILE_TYPE))
                        == Some(1)
            })
            .collect();
        let mut series: Vec<_> = self
            .inner
            .series_list()
            .iter()
            .filter(|series| !self.thumbnail_ifds.contains(&series.ifd_indices[0]))
            .cloned()
            .collect();
        // PyramidTiffReader.initStandardMetadata: ms.falseColor = false.
        for s in &mut series {
            s.metadata.false_color = false;
        }
        if series.len() <= 1 {
            self.inner.replace_series(series);
            // Single IFD (or empty): nothing to regroup; resolutionCount stays 1.
            return Ok(());
        }

        // Each pre-existing series maps to one pyramid resolution level, in
        // order (Java reads ifds.get(s) for s in 0..seriesCount).
        let mut base = series[0].clone();
        let sub_resolutions: Vec<Vec<usize>> =
            series[1..].iter().map(|s| s.ifd_indices.clone()).collect();
        base.metadata.resolution_count = 1 + sub_resolutions.len() as u32;
        base.sub_resolutions = sub_resolutions;
        // Java sets ms.thumbnail = (s > 0); the full-resolution series 0 is not a
        // thumbnail, matching the inner reader's default for series 0.
        base.metadata.thumbnail = false;

        self.inner.replace_series(vec![base]);
        Ok(())
    }
}

impl Default for PyramidTiffReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for PyramidTiffReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        // Java: suffixSufficient = false, suffixNecessary = false; the .tif/.tiff
        // suffixes are advisory. Real detection is the SOFTWARE-tag byte check.
        matches!(ext.as_deref(), Some("tif") | Some("tiff"))
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        Self::is_this_type_from_bytes(header)
    }

    fn set_metadata_options(&mut self, options: crate::common::metadata::MetadataOptions) {
        self.metadata_options = options.clone();
        self.inner.set_metadata_options(options);
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.close()?;
        self.inner.set_flattened_resolutions(false)?;
        self.inner.set_no_subresolutions(true);
        self.inner.set_id(path)?;
        self.init_standard_metadata()?;
        self.set_series(0)
    }

    fn close(&mut self) -> Result<()> {
        self.current_public_series = 0;
        self.flattened_metadata = None;
        self.thumbnail_ifds.clear();
        self.inner.close()
    }
    fn series_count(&self) -> usize {
        if self.flattened_resolutions && self.inner.series_count() > 0 {
            self.inner.series_list()[0].metadata.resolution_count.max(1) as usize
        } else {
            self.inner.series_count()
        }
    }
    fn set_series(&mut self, series: usize) -> Result<()> {
        if series >= self.series_count() {
            return Err(BioFormatsError::SeriesOutOfRange(series));
        }
        self.current_public_series = series;
        self.inner.set_series(if self.flattened_resolutions {
            0
        } else {
            series
        })?;
        self.flattened_metadata = None;
        if self.flattened_resolutions {
            self.inner.set_resolution(series)?;
            let mut meta = self.inner.metadata().clone();
            meta.resolution_count = 1;
            meta.thumbnail = series > 0;
            self.flattened_metadata = Some(meta);
        }
        Ok(())
    }
    fn series(&self) -> usize {
        self.current_public_series
    }
    fn metadata(&self) -> &ImageMetadata {
        self.flattened_metadata
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }
    fn has_flattened_resolutions(&self) -> bool {
        self.flattened_resolutions
    }
    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if self.inner.series_count() > 0 {
            return Err(BioFormatsError::Format(
                "set_flattened_resolutions must be called before set_id".into(),
            ));
        }
        self.flattened_resolutions = flattened;
        Ok(())
    }
    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner.open_bytes(plane_index)
    }
    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.inner.open_bytes_region(plane_index, x, y, w, h)
    }
    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if self.inner.series_count() == 0 {
            return Err(BioFormatsError::NotInitialized);
        }
        let dimensions = self
            .thumbnail_ifds
            .first()
            .and_then(|index| self.inner.ifd(*index))
            .map(|ifd| {
                (
                    ifd.image_width().unwrap_or(1),
                    ifd.image_length().unwrap_or(1),
                )
            });
        if let Some(index) = self.thumbnail_ifds.get(plane_index as usize).copied() {
            let ifd = self.inner.ifd(index).unwrap();
            let bits = ifd.bits_per_sample();
            let metadata = self.metadata();
            let samples = if metadata.is_rgb {
                metadata.size_c.max(1)
            } else {
                1
            };
            if bits.first().is_some_and(|bits| {
                (*bits as usize).div_ceil(8) == metadata.pixel_type.bytes_per_sample()
            }) && bits.len() == samples as usize
            {
                let (width, height) = dimensions.unwrap();
                return self
                    .inner
                    .read_physical_ifd_region(index, 0, 0, width, height);
            }
        }
        crate::common::thumbnail::open_thumb_bytes(self, plane_index, dimensions)
    }
    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        self.inner.tile_grid(plane)
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        self.inner.open_compressed_bytes(plane, col, row)
    }
    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        if self.flattened_resolutions && level != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(level));
        }
        self.inner.compressed_level_info(
            plane_index,
            if self.flattened_resolutions {
                self.current_public_series as u32
            } else {
                level
            },
        )
    }
    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        if self.flattened_resolutions && level != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(level));
        }
        self.inner.read_compressed_tile(
            plane_index,
            if self.flattened_resolutions {
                self.current_public_series as u32
            } else {
                level
            },
            col,
            row,
            preferred_modes,
        )
    }
    fn resolution_count(&self) -> usize {
        if self.flattened_resolutions {
            1
        } else {
            self.inner.resolution_count()
        }
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        if self.flattened_resolutions {
            return if level == 0 {
                Ok(())
            } else {
                Err(BioFormatsError::PlaneOutOfRange(level as u32))
            };
        }
        self.inner.set_resolution(level)
    }
    fn resolution(&self) -> usize {
        if self.flattened_resolutions {
            0
        } else {
            self.inner.resolution()
        }
    }

    /// Mirror Java `PyramidTiffReader.initMetadataStore()`: name each OME image
    /// "Series 1", "Series 2", …
    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{OmeChannel, OmeImage, OmeMetadata};
        let series = self.inner.series_list();
        if series.is_empty() {
            return None;
        }
        let base_ome = self.inner.ome_metadata().unwrap_or_default();
        let base_calibration = base_ome.images.first().cloned().unwrap_or_default();
        // BaseTiffReader.initMetadataStore: image 0 takes the creation date
        // and, unless MINIMUM, the first IFD comment.
        let base_description = self
            .inner
            .ifd(0)
            .filter(|_| {
                self.metadata_options.level != crate::common::metadata::MetadataLevel::Minimal
            })
            .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
            .map(str::to_string);
        let count = self.series_count();
        let images = (0..count)
            .map(|i| {
                let meta = if self.flattened_resolutions {
                    self.inner
                        .metadata_at(0, i)
                        .unwrap_or_else(|_| series[0].metadata.clone())
                } else {
                    series[i].metadata.clone()
                };
                OmeImage {
                    pixels: Some((&meta).into()),
                    name: Some(format!("Series {}", i + 1)),
                    description: base_description.clone().filter(|_| i == 0),
                    acquisition_date: base_calibration.acquisition_date.clone().filter(|_| i == 0),
                    physical_size_x: base_calibration
                        .physical_size_x
                        .map(|v| v * series[0].metadata.size_x as f64 / meta.size_x as f64),
                    physical_size_y: base_calibration
                        .physical_size_y
                        .map(|v| v * series[0].metadata.size_y as f64 / meta.size_y as f64),
                    channels: vec![OmeChannel {
                        samples_per_pixel: meta.size_c.max(1),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
            })
            .collect();
        Some(OmeMetadata {
            images,
            experimenters: base_ome.experimenters,
            ..Default::default()
        })
    }
}

impl FormatReader for SvsReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("svs"))
    }

    fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
        Self::is_this_type_from_bytes(_header)
    }

    fn set_metadata_options(&mut self, options: crate::common::metadata::MetadataOptions) {
        self.metadata_options = options.clone();
        self.inner.set_metadata_options(options);
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.close()?;
        self.inner.set_flattened_resolutions(false)?;
        self.inner.set_no_subresolutions(true);
        // Java: this reader extends BaseTiffReader.
        self.inner.set_base_tiff_metadata(true);
        self.inner.set_id(path)?;
        // Aperio SVS stores its pyramid as the main IFD chain (differently
        // sized IFDs). TiffReader splits these into separate series by default;
        // regroup them into one multi-resolution series + label/macro series,
        // mirroring SVSReader.java.
        let is_svs = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("svs"))
            .unwrap_or(false);
        if is_svs {
            self.inner.regroup_as_svs_pyramid()?;
        }
        self.parse_aperio_metadata();
        // SVSReader.initStandardMetadata: ms.falseColor = false for every series.
        for s in self.inner.series_list_mut() {
            s.metadata.false_color = false;
        }
        self.rebuild_public_series()
    }

    fn close(&mut self) -> Result<()> {
        self.inner.close()?;
        self.public_series.clear();
        self.current_public_series = 0;
        self.current_public_metadata = None;
        Ok(())
    }
    fn series_count(&self) -> usize {
        self.public_series.len()
    }
    fn set_series(&mut self, series: usize) -> Result<()> {
        self.set_public_series(series)
    }
    fn series(&self) -> usize {
        self.current_public_series
    }
    fn metadata(&self) -> &ImageMetadata {
        self.current_public_metadata
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }
    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner.open_bytes(plane_index)
    }
    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.inner.open_bytes_region(plane_index, x, y, w, h)
    }
    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner.open_thumb_bytes(plane_index)
    }
    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        self.inner.tile_grid(plane)
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        self.inner.open_compressed_bytes(plane, col, row)
    }
    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        if level != 0 {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "SVS flattened public series expose one resolution level".into(),
            });
        }
        self.inner
            .compressed_level_info(plane_index, self.current_inner_resolution() as u32)
    }
    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        if level != 0 {
            return Err(BioFormatsError::Format(format!(
                "resolution level {level} out of range (max 0)"
            )));
        }
        self.inner.read_compressed_tile(
            plane_index,
            self.current_inner_resolution() as u32,
            col,
            row,
            preferred_modes,
        )
    }
    fn resolution_count(&self) -> usize {
        if self.flattened_resolutions {
            1
        } else {
            self.inner.resolution_count()
        }
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        if self.flattened_resolutions {
            if level == 0 {
                Ok(())
            } else {
                Err(BioFormatsError::Format(format!(
                    "resolution level {level} out of range (max 0)"
                )))
            }
        } else {
            self.inner.set_resolution(level)?;
            let &(logical_series, _) = self.public_series.get(self.current_public_series).ok_or(
                BioFormatsError::SeriesOutOfRange(self.current_public_series),
            )?;
            self.current_public_metadata = Some(self.inner.metadata_at(logical_series, level)?);
            Ok(())
        }
    }
    fn resolution(&self) -> usize {
        if self.flattened_resolutions {
            0
        } else {
            self.inner.resolution()
        }
    }
    fn has_flattened_resolutions(&self) -> bool {
        self.flattened_resolutions
    }
    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if !self.public_series.is_empty() {
            return Err(BioFormatsError::Format(
                "set_flattened_resolutions must be called before set_id".into(),
            ));
        }
        self.flattened_resolutions = flattened;
        self.inner.set_flattened_resolutions(flattened)?;
        Ok(())
    }

    /// One OME image per series, mirroring Java `SVSReader.initMetadataStore`
    /// over the values `initStandardMetadata` parses from every series'
    /// first-IFD comment (`|`-separated `key=value` tokens): per-series
    /// `comment` (Description) and `MPP` pixel size (scaled from the parent
    /// level when absent), and the reader-wide `Date`/`Time`, `AppMag`,
    /// wavelengths, `Dye` names, `Left`/`Top` stage offsets and the sorted
    /// unique `OffsetZ` values.
    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{
            create_lsid, OmeChannel, OmeImage, OmeInstrument, OmeMetadata, OmeObjective, OmePlane,
        };
        if self.public_series.is_empty() {
            return None;
        }
        let ifd_comment = |ifd_index: usize| {
            self.inner
                .ifd(ifd_index)
                .and_then(|ifd| ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION))
        };
        // DataTools.parseDouble
        let parse_double = |value: &str| value.trim().parse::<f64>().ok();

        // zPosition: unique OffsetZ (TotalDepth => 0) over the main IFDs, sorted.
        let mut z_position: Vec<f64> = Vec::new();
        for ifd_index in 0..self.inner.ifd_count() {
            let Some(comment) = ifd_comment(ifd_index) else {
                continue;
            };
            let mut z = None;
            for line in comment.split('\n') {
                for t in line.split('|') {
                    let Some(eq) = t.find('=') else {
                        continue;
                    };
                    let key = t[..eq].trim();
                    let value = t[eq + 1..].trim();
                    if key == "TotalDepth" {
                        z = Some(0.0);
                    } else if key == "OffsetZ" {
                        z = parse_double(value);
                    }
                }
            }
            if let Some(z) = z {
                if !z_position.contains(&z) {
                    z_position.push(z);
                }
            }
        }
        z_position.sort_by(f64::total_cmp);

        // initStandardMetadata: every (series, resolution) in core order.
        struct SeriesComment {
            comment: Option<String>,
            pixel_size: Option<f64>,
        }
        let mut per_core: Vec<((usize, usize), SeriesComment)> = Vec::new();
        let mut date: Option<String> = None;
        let mut time: Option<String> = None;
        let mut emission_wavelength: Option<f64> = None;
        let mut excitation_wavelength: Option<f64> = None;
        let mut magnification: Option<f64> = None;
        let mut dye_names: Vec<String> = Vec::new();
        let mut left: Option<f64> = None;
        let mut top: Option<f64> = None;
        let minimum =
            self.metadata_options.level == crate::common::metadata::MetadataLevel::Minimal;
        for (logical_series, series) in self.inner.series_list().iter().enumerate() {
            let resolution_count = 1 + series.sub_resolutions.len();
            for resolution in 0..resolution_count {
                let first_ifd = if resolution == 0 {
                    series.ifd_indices.first().copied()
                } else {
                    series.sub_resolutions[resolution - 1].first().copied()
                };
                let mut entry = SeriesComment {
                    comment: None,
                    pixel_size: None,
                };
                let comment = first_ifd.and_then(ifd_comment).filter(|_| !minimum);
                if let Some(comment) = comment {
                    // String.split drops trailing empty strings.
                    let mut lines: Vec<&str> = comment.split('\n').collect();
                    while lines.last() == Some(&"") {
                        lines.pop();
                    }
                    for line in lines {
                        let mut tokens: Vec<&str> = line.split('|').collect();
                        while tokens.last() == Some(&"") {
                            tokens.pop();
                        }
                        for t in tokens {
                            let Some(eq) = t.find('=') else {
                                entry.comment = Some(t.to_string());
                                continue;
                            };
                            let key = t[..eq].trim();
                            let value = t[eq + 1..].trim();
                            match key {
                                // FormatTools.getPhysicalSizeX: positive and finite
                                "MPP" => {
                                    entry.pixel_size =
                                        parse_double(value).filter(|v| *v > 0.0 && v.is_finite())
                                }
                                "Date" => date = Some(value.to_string()),
                                "Time" => time = Some(value.to_string()),
                                "Emission Wavelength" => emission_wavelength = parse_double(value),
                                "Excitation Wavelength" => {
                                    excitation_wavelength = parse_double(value)
                                }
                                "AppMag" => magnification = parse_double(value),
                                "Dye" => dye_names.push(value.to_string()),
                                "Left" => left = parse_double(value),
                                "Top" => top = parse_double(value),
                                _ => {}
                            }
                        }
                    }
                    if entry.pixel_size.is_none() && resolution > 0 {
                        // FormatTools.getScaledPhysicalSize(parent.pixelSize,
                        // parent.sizeX, ms.sizeX)
                        let parent = per_core
                            .iter()
                            .find(|((ls, r), _)| *ls == logical_series && *r == 0)
                            .and_then(|(_, parent)| parent.pixel_size);
                        let size_x = self
                            .inner
                            .metadata_at(logical_series, resolution)
                            .map(|m| m.size_x)
                            .unwrap_or(0);
                        entry.pixel_size = parent
                            .filter(|_| size_x > 0)
                            .map(|v| v * series.metadata.size_x as f64 / size_x as f64);
                    }
                }
                per_core.push(((logical_series, resolution), entry));
            }
        }
        // getDatestamp(): DateTools.formatDate(date + " " + time, DATE_FORMAT)
        let datestamp = match (&date, &time) {
            (Some(date), Some(time)) => crate::common::date_tools::format_date(
                &format!("{date} {time}"),
                "MM/dd/yy HH:mm:ss",
                None,
            ),
            _ => None,
        };
        let emission = emission_wavelength.filter(|v| *v > 0.0);
        let excitation = excitation_wavelength.filter(|v| *v > 0.0);

        let images = self
            .public_series
            .iter()
            .enumerate()
            .map(|(i, &(logical_series, resolution))| {
                let mut owned_meta = self
                    .inner
                    .metadata_at(logical_series, resolution)
                    .unwrap_or_else(|_| self.inner.series_list()[logical_series].metadata.clone());
                owned_meta.resolution_count = 1;
                let m = &owned_meta;
                let core = per_core
                    .iter()
                    .find(|(key, _)| *key == (logical_series, resolution))
                    .map(|(_, core)| core);
                let pixel_size = core
                    .and_then(|core| core.pixel_size)
                    // `pixelSize.value(MICROMETER) - Constants.EPSILON > 0`
                    .filter(|v| *v - 1.0e-6 > 0.0);
                let name = Some(format!("Series {}", i + 1));
                let effective_size_c = if m.is_rgb { 1 } else { m.size_c.max(1) };
                let channels = (0..effective_size_c as usize)
                    .map(|c| OmeChannel {
                        samples_per_pixel: if m.is_rgb { m.size_c.max(1) } else { 1 },
                        name: dye_names.get(c).cloned(),
                        emission_wavelength: emission,
                        excitation_wavelength: excitation,
                        ..Default::default()
                    })
                    .collect();
                let planes = (0..m.image_count.max(1))
                    .map(|p| OmePlane {
                        the_z: p,
                        // i == 0: FormatTools.getStagePosition(.., MILLIMETER)
                        position_x: left.filter(|_| i == 0),
                        position_x_unit: left.filter(|_| i == 0).map(|_| "mm".to_string()),
                        position_y: top.filter(|_| i == 0),
                        position_y_unit: top.filter(|_| i == 0).map(|_| "mm".to_string()),
                        position_z: z_position
                            .get(p as usize)
                            .copied()
                            .filter(|_| m.image_count > 1),
                        position_z_unit: z_position
                            .get(p as usize)
                            .filter(|_| m.image_count > 1)
                            .map(|_| "reference frame".to_string()),
                        ..Default::default()
                    })
                    .collect();
                OmeImage {
                    name,
                    description: core.and_then(|core| core.comment.clone()),
                    acquisition_date: datestamp.clone(),
                    physical_size_x: pixel_size,
                    physical_size_y: pixel_size,
                    channels,
                    planes,
                    instrument_ref: Some(0),
                    objective_ref: Some(0),
                    ..Default::default()
                }
            })
            .collect();
        Some(OmeMetadata {
            images,
            instruments: vec![OmeInstrument {
                id: Some(create_lsid("Instrument", &[0])),
                objectives: vec![OmeObjective {
                    id: Some(create_lsid("Objective", &[0, 0])),
                    nominal_magnification: magnification,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod pyramid_tiff_tests {
    use super::{PyramidTiffReader, SvsReader};
    use crate::common::reader::FormatReader;
    use crate::tiff::ifd::tag;

    fn push_u16(d: &mut Vec<u8>, v: u16) {
        d.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u32(d: &mut Vec<u8>, v: u32) {
        d.extend_from_slice(&v.to_le_bytes());
    }
    fn push_short(d: &mut Vec<u8>, tag: u16, value: u16) {
        push_u16(d, tag);
        push_u16(d, 3); // SHORT
        push_u32(d, 1);
        push_u16(d, value);
        push_u16(d, 0);
    }
    fn push_long(d: &mut Vec<u8>, tag: u16, value: u32) {
        push_u16(d, tag);
        push_u16(d, 4); // LONG
        push_u32(d, 1);
        push_u32(d, value);
    }
    fn push_ascii_at_offset(d: &mut Vec<u8>, tag: u16, s: &str, value_offset: u32) {
        // ASCII value (count includes the NUL terminator) stored out-of-line at
        // `value_offset`. The caller is responsible for writing the bytes there.
        push_u16(d, tag);
        push_u16(d, 2); // ASCII
        push_u32(d, (s.len() + 1) as u32);
        push_u32(d, value_offset);
    }

    /// Build a classic little-endian TIFF whose main IFD chain encodes a pyramid:
    /// one top-level IFD per resolution level (4x4 full res, then 2x2). The first
    /// IFD carries SOFTWARE = `software`. Single 8-bit grayscale strip per level.
    fn build_pyramid_tiff(software: &str) -> Vec<u8> {
        // Layout: [header 8][IFD0][IFD1][SOFTWARE str][pixels0][pixels1]
        // Each IFD has 9 entries -> 2 + 9*12 + 4 = 114 bytes.
        let dims = [4u32, 2u32];
        let ifd_size = 2 + 9 * 12 + 4;
        let ifd0_off: u32 = 8;
        let ifd1_off: u32 = ifd0_off + ifd_size as u32;
        let sw_off: u32 = ifd1_off + ifd_size as u32;
        let sw_len = (software.len() + 1) as u32; // includes NUL
        let px0_off: u32 = sw_off + sw_len;
        let px0_len = dims[0] * dims[0];
        let px1_off: u32 = px0_off + px0_len;

        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, ifd0_off);

        // -- IFD0 (full resolution, carries SOFTWARE) --
        push_u16(&mut d, 9); // entry count (tags must be ascending)
        push_long(&mut d, tag::IMAGE_WIDTH, dims[0]);
        push_long(&mut d, tag::IMAGE_LENGTH, dims[0]);
        push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
        push_short(&mut d, tag::COMPRESSION, 1); // none
        push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1); // black is zero
        push_long(&mut d, tag::STRIP_OFFSETS, px0_off);
        push_long(&mut d, tag::ROWS_PER_STRIP, dims[0]);
        push_long(&mut d, tag::STRIP_BYTE_COUNTS, px0_len);
        push_ascii_at_offset(&mut d, tag::SOFTWARE, software, sw_off); // tag 305
        push_u32(&mut d, ifd1_off); // next IFD

        // -- IFD1 (half resolution) --
        push_u16(&mut d, 9);
        push_long(&mut d, tag::IMAGE_WIDTH, dims[1]);
        push_long(&mut d, tag::IMAGE_LENGTH, dims[1]);
        push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
        push_short(&mut d, tag::COMPRESSION, 1);
        push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_long(&mut d, tag::STRIP_OFFSETS, px1_off);
        push_long(&mut d, tag::ROWS_PER_STRIP, dims[1]);
        push_long(&mut d, tag::STRIP_BYTE_COUNTS, dims[1] * dims[1]);
        push_ascii_at_offset(&mut d, tag::SOFTWARE, software, sw_off);
        push_u32(&mut d, 0); // end of chain

        // -- out-of-line SOFTWARE value (NUL-terminated) --
        d.extend_from_slice(software.as_bytes());
        d.push(0);

        // -- pixel data --
        d.extend(std::iter::repeat_n(0xABu8, px0_len as usize));
        d.extend(std::iter::repeat_n(0xCDu8, (dims[1] * dims[1]) as usize));
        d
    }

    fn build_svs_z_stack_tiff() -> Vec<u8> {
        let ifds = [
            (
                2u32,
                1u32,
                "Aperio Image|MPP=0.25|OffsetZ=0",
                [0x11u8, 0x12],
            ),
            (
                2u32,
                1u32,
                "Aperio Image|MPP=0.25|OffsetZ=1",
                [0x21u8, 0x22],
            ),
        ];
        let ifd_size = 2 + 9 * 12 + 4;
        let ifd0_off: u32 = 8;
        let desc0_off: u32 = ifd0_off + (ifd_size * ifds.len()) as u32;
        let desc1_off: u32 = desc0_off + ifds[0].2.len() as u32 + 1;
        let px0_off: u32 = desc1_off + ifds[1].2.len() as u32 + 1;
        let px1_off: u32 = px0_off + 2;

        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, ifd0_off);

        for (i, (w, h, desc, _pixels)) in ifds.iter().enumerate() {
            let next = if i + 1 < ifds.len() {
                ifd0_off + ((i + 1) * ifd_size) as u32
            } else {
                0
            };
            let desc_off = if i == 0 { desc0_off } else { desc1_off };
            let px_off = if i == 0 { px0_off } else { px1_off };

            push_u16(&mut d, 9);
            push_long(&mut d, tag::IMAGE_WIDTH, *w);
            push_long(&mut d, tag::IMAGE_LENGTH, *h);
            push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
            push_short(&mut d, tag::COMPRESSION, 1);
            push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1);
            push_ascii_at_offset(&mut d, tag::IMAGE_DESCRIPTION, desc, desc_off);
            push_long(&mut d, tag::STRIP_OFFSETS, px_off);
            push_long(&mut d, tag::ROWS_PER_STRIP, *h);
            push_long(&mut d, tag::STRIP_BYTE_COUNTS, w * h);
            push_u32(&mut d, next);
        }

        d.extend_from_slice(ifds[0].2.as_bytes());
        d.push(0);
        d.extend_from_slice(ifds[1].2.as_bytes());
        d.push(0);
        d.extend_from_slice(&ifds[0].3);
        d.extend_from_slice(&ifds[1].3);
        d
    }

    fn build_svs_rgb_tiff() -> Vec<u8> {
        let desc = "Aperio Image|MPP=0.25|AppMag=20";
        let pixels = [1u8, 10, 100, 2, 20, 110];
        let ifd_size = 2 + 10 * 12 + 4;
        let ifd0_off: u32 = 8;
        let desc_off: u32 = ifd0_off + ifd_size;
        let px_off: u32 = desc_off + desc.len() as u32 + 1;

        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, ifd0_off);

        push_u16(&mut d, 10);
        push_long(&mut d, tag::IMAGE_WIDTH, 2);
        push_long(&mut d, tag::IMAGE_LENGTH, 1);
        push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
        push_short(&mut d, tag::COMPRESSION, 1);
        push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 2);
        push_ascii_at_offset(&mut d, tag::IMAGE_DESCRIPTION, desc, desc_off);
        push_long(&mut d, tag::STRIP_OFFSETS, px_off);
        push_short(&mut d, tag::SAMPLES_PER_PIXEL, 3);
        push_long(&mut d, tag::ROWS_PER_STRIP, 1);
        push_long(&mut d, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
        push_u32(&mut d, 0);

        d.extend_from_slice(desc.as_bytes());
        d.push(0);
        d.extend_from_slice(&pixels);
        d
    }

    fn build_svs_pyramid_tiff() -> Vec<u8> {
        build_svs_pyramid_tiff_with("Aperio Image|MPP=0.25", "Aperio Image")
    }

    fn build_svs_pyramid_tiff_with(desc0: &str, desc1: &str) -> Vec<u8> {
        let ifds = [
            (4u32, 4u32, desc0, vec![0x11u8; 16]),
            (2u32, 2u32, desc1, vec![0x22u8; 4]),
            (1u32, 1u32, "label image", vec![0x33u8]),
            (1u32, 1u32, "macro image", vec![0x44u8]),
        ];
        let ifd_size = 2 + 10 * 12 + 4;
        let ifd0_off: u32 = 8;
        let desc0_off: u32 = ifd0_off + (ifd_size * ifds.len()) as u32;
        let desc1_off: u32 = desc0_off + ifds[0].2.len() as u32 + 1;
        let desc2_off: u32 = desc1_off + ifds[1].2.len() as u32 + 1;
        let desc3_off: u32 = desc2_off + ifds[2].2.len() as u32 + 1;
        let px0_off: u32 = desc3_off + ifds[3].2.len() as u32 + 1;
        let px1_off: u32 = px0_off + ifds[0].3.len() as u32;
        let px2_off: u32 = px1_off + ifds[1].3.len() as u32;
        let px3_off: u32 = px2_off + ifds[2].3.len() as u32;

        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, ifd0_off);

        for (i, (w, h, desc, pixels)) in ifds.iter().enumerate() {
            let next = if i + 1 < ifds.len() {
                ifd0_off + ((i + 1) * ifd_size) as u32
            } else {
                0
            };
            let desc_off = match i {
                0 => desc0_off,
                1 => desc1_off,
                2 => desc2_off,
                _ => desc3_off,
            };
            let px_off = match i {
                0 => px0_off,
                1 => px1_off,
                2 => px2_off,
                _ => px3_off,
            };

            push_u16(&mut d, 10);
            push_long(&mut d, tag::IMAGE_WIDTH, *w);
            push_long(&mut d, tag::IMAGE_LENGTH, *h);
            push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
            push_short(&mut d, tag::COMPRESSION, 1);
            push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1);
            push_ascii_at_offset(&mut d, tag::IMAGE_DESCRIPTION, desc, desc_off);
            push_long(&mut d, tag::TILE_WIDTH, *w);
            push_long(&mut d, tag::TILE_LENGTH, *h);
            push_long(&mut d, tag::TILE_OFFSETS, px_off);
            push_long(&mut d, tag::TILE_BYTE_COUNTS, pixels.len() as u32);
            push_u32(&mut d, next);
        }

        for (_, _, desc, _) in &ifds {
            d.extend_from_slice(desc.as_bytes());
            d.push(0);
        }
        for (_, _, _, pixels) in &ifds {
            d.extend_from_slice(pixels);
        }
        d
    }

    fn build_svs_with_label_macro_tiff() -> Vec<u8> {
        let ifds = [
            (
                2u32,
                2u32,
                "Aperio Image|MPP=0.25|Dye=DAPI|Emission Wavelength=461|Excitation Wavelength=358",
                vec![1u8, 2, 3, 4],
            ),
            (1u32, 1u32, "label image", vec![5u8]),
            (1u32, 1u32, "macro image", vec![6u8]),
        ];
        let ifd_size = 2 + 9 * 12 + 4;
        let ifd0_off: u32 = 8;
        let desc0_off: u32 = ifd0_off + (ifd_size * ifds.len()) as u32;
        let desc1_off: u32 = desc0_off + ifds[0].2.len() as u32 + 1;
        let desc2_off: u32 = desc1_off + ifds[1].2.len() as u32 + 1;
        let px0_off: u32 = desc2_off + ifds[2].2.len() as u32 + 1;
        let px1_off: u32 = px0_off + ifds[0].3.len() as u32;
        let px2_off: u32 = px1_off + ifds[1].3.len() as u32;

        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, ifd0_off);

        for (i, (w, h, desc, pixels)) in ifds.iter().enumerate() {
            let next = if i + 1 < ifds.len() {
                ifd0_off + ((i + 1) * ifd_size) as u32
            } else {
                0
            };
            let desc_off = match i {
                0 => desc0_off,
                1 => desc1_off,
                _ => desc2_off,
            };
            let px_off = match i {
                0 => px0_off,
                1 => px1_off,
                _ => px2_off,
            };

            push_u16(&mut d, 9);
            push_long(&mut d, tag::IMAGE_WIDTH, *w);
            push_long(&mut d, tag::IMAGE_LENGTH, *h);
            push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
            push_short(&mut d, tag::COMPRESSION, 1);
            push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1);
            push_ascii_at_offset(&mut d, tag::IMAGE_DESCRIPTION, desc, desc_off);
            push_long(&mut d, tag::STRIP_OFFSETS, px_off);
            push_long(&mut d, tag::ROWS_PER_STRIP, *h);
            push_long(&mut d, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
            push_u32(&mut d, next);
        }

        for (_, _, desc, _) in &ifds {
            d.extend_from_slice(desc.as_bytes());
            d.push(0);
        }
        for (_, _, _, pixels) in &ifds {
            d.extend_from_slice(pixels);
        }
        d
    }

    #[test]
    fn detects_faas_software_tag() {
        let faas = build_pyramid_tiff("Faas");
        let reader = PyramidTiffReader::new();
        assert!(
            reader.is_this_type_by_bytes(&faas),
            "Faas SOFTWARE tag must be claimed"
        );
    }

    #[test]
    fn rejects_non_faas_tiff() {
        let other = build_pyramid_tiff("ACME");
        let reader = PyramidTiffReader::new();
        assert!(
            !reader.is_this_type_by_bytes(&other),
            "non-Faas SOFTWARE tag must NOT be claimed"
        );
    }

    #[test]
    fn pyramid_tiff_reduced_ifd_is_specialized_thumbnail_not_resolution() {
        let path =
            std::env::temp_dir().join(format!("bf_pyramid_thumbnail_{}.tif", std::process::id()));
        let mut bytes = build_pyramid_tiff("Faas");
        // Replace IFD1's Software entry with NewSubfileType=1. IFD0 still
        // identifies the file as Faas; this IFD belongs to thumbnailIFDs.
        let entry = 8 + (2 + 9 * 12 + 4) + 2 + 8 * 12;
        bytes[entry..entry + 2].copy_from_slice(&tag::NEW_SUBFILE_TYPE.to_le_bytes());
        bytes[entry + 2..entry + 4].copy_from_slice(&4u16.to_le_bytes());
        bytes[entry + 4..entry + 8].copy_from_slice(&1u32.to_le_bytes());
        bytes[entry + 8..entry + 12].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = PyramidTiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0xAB; 16]);
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), vec![0xCD; 4]);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 4));
        reader.close().unwrap();
        std::fs::write(&path, build_pyramid_tiff("Faas")).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), vec![0xAB; 16]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), vec![0xCD; 4]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pyramid_tiff_defaults_to_flattened_series_and_preserves_level_pixels() {
        let path =
            std::env::temp_dir().join(format!("pyramid_faas_flat_{}.tif", std::process::id()));
        std::fs::write(&path, build_pyramid_tiff("Faas")).unwrap();
        let mut reader = PyramidTiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.resolution_count(), 1);
        let base = reader.open_bytes(0).unwrap();
        assert_eq!(base.len(), 16);
        reader.set_series(1).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 2));
        assert_eq!(reader.metadata().resolution_count, 1);
        assert!(reader.is_thumbnail_series());
        assert_eq!(reader.open_bytes(0).unwrap().len(), 4);
        assert!(reader.set_resolution(1).is_err());
        reader.set_resolution(0).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 2);
        assert_eq!(ome.images[1].name.as_deref(), Some("Series 2"));
        assert!(reader.set_flattened_resolutions(false).is_err());
        reader.close().unwrap();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn maps_ifd_chain_to_resolution_levels() {
        let faas = build_pyramid_tiff("Faas");
        let path = std::env::temp_dir().join(format!("pyramid_faas_{}.tif", std::process::id()));
        std::fs::write(&path, &faas).unwrap();

        let mut reader = PyramidTiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();

        // The two top-level IFDs collapse into a single multi-resolution series.
        assert_eq!(reader.series_count(), 1, "expected one pyramid series");
        assert_eq!(
            reader.resolution_count(),
            2,
            "expected two resolution levels (full + half)"
        );

        // Level 0 = full resolution (4x4).
        reader.set_resolution(0).unwrap();
        assert_eq!(reader.metadata().size_x, 4);
        assert_eq!(reader.metadata().size_y, 4);

        // Level 1 = half resolution (2x2).
        reader.set_resolution(1).unwrap();
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.metadata().size_y, 2);

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_name_detection_is_limited_to_svs_suffix() {
        let reader = SvsReader::new();
        assert!(reader.is_this_type_by_name(std::path::Path::new("sample.svs")));
        assert!(!reader.is_this_type_by_name(std::path::Path::new("sample.ndpi")));
        assert!(!reader.is_this_type_by_name(std::path::Path::new("sample.bif")));
        assert!(!reader.is_this_type_by_name(std::path::Path::new("sample.scn")));
    }

    #[test]
    fn svs_byte_detection_requires_aperio_pyramid() {
        let reader = SvsReader::new();
        assert!(reader.is_this_type_by_bytes(&build_svs_z_stack_tiff()));
        assert!(
            !reader.is_this_type_by_bytes(&build_svs_rgb_tiff()),
            "single-IFD Aperio TIFFs are rejected like Java SVSReader"
        );
        assert!(!reader.is_this_type_by_bytes(&build_pyramid_tiff("Faas")));
    }

    #[test]
    fn svs_same_sized_offset_z_ifds_become_planes() {
        let svs = build_svs_z_stack_tiff();
        let path = std::env::temp_dir().join(format!("aperio_z_stack_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!(reader.metadata().size_z, 2);
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x11, 0x12]);
        assert_eq!(reader.open_bytes(1).unwrap(), vec![0x21, 0x22]);

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_strip_thumbnail_in_ifd1_is_removed_after_size_reorder() {
        // Standard Aperio layout: full (tiled), thumbnail (strips), reduced
        // (tiled), label. Java sorts resolutions by size (core.reorder())
        // and then drops the stripped smallest one.
        let ifds = [
            (8u32, 8u32, "Aperio Image|MPP=0.25", vec![0x11u8; 64], true),
            (2, 2, "Aperio Image", vec![0x22; 4], false),
            (4, 4, "Aperio Image", vec![0x33; 16], true),
            (1, 1, "label image", vec![0x44], false),
        ];
        let ifd_size = 2 + 10 * 12 + 4;
        let mut desc_off = 8 + (ifd_size * ifds.len()) as u32;
        let mut px_off = desc_off + ifds.iter().map(|i| i.2.len() as u32 + 1).sum::<u32>();
        let mut d: Vec<u8> = Vec::new();
        d.extend_from_slice(b"II");
        push_u16(&mut d, 42);
        push_u32(&mut d, 8);
        for (i, (w, h, desc, pixels, tiled)) in ifds.iter().enumerate() {
            let next = if i + 1 < ifds.len() {
                8 + ((i + 1) * ifd_size) as u32
            } else {
                0
            };
            push_u16(&mut d, 10);
            push_long(&mut d, tag::IMAGE_WIDTH, *w);
            push_long(&mut d, tag::IMAGE_LENGTH, *h);
            push_short(&mut d, tag::BITS_PER_SAMPLE, 8);
            push_short(&mut d, tag::COMPRESSION, 1);
            push_short(&mut d, tag::PHOTOMETRIC_INTERPRETATION, 1);
            push_ascii_at_offset(&mut d, tag::IMAGE_DESCRIPTION, desc, desc_off);
            if *tiled {
                push_long(&mut d, tag::TILE_WIDTH, *w);
                push_long(&mut d, tag::TILE_LENGTH, *h);
                push_long(&mut d, tag::TILE_OFFSETS, px_off);
                push_long(&mut d, tag::TILE_BYTE_COUNTS, pixels.len() as u32);
            } else {
                push_long(&mut d, tag::STRIP_OFFSETS, px_off);
                push_short(&mut d, tag::SAMPLES_PER_PIXEL, 1);
                push_long(&mut d, tag::ROWS_PER_STRIP, *h);
                push_long(&mut d, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
            }
            push_u32(&mut d, next);
            desc_off += desc.len() as u32 + 1;
            px_off += pixels.len() as u32;
        }
        for (_, _, desc, _, _) in &ifds {
            d.extend_from_slice(desc.as_bytes());
            d.push(0);
        }
        for (_, _, _, pixels, _) in &ifds {
            d.extend_from_slice(pixels);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aperio_thumb.svs");
        std::fs::write(&path, &d).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();
        let sizes: Vec<(u32, u32)> = (0..reader.series_count())
            .map(|s| {
                reader.set_series(s).unwrap();
                (reader.metadata().size_x, reader.metadata().size_y)
            })
            .collect();
        assert_eq!(sizes, vec![(8, 8), (4, 4), (1, 1)]);
        // Java SVSReader: ms.thumbnail = s != 0 (CMU-1-Small-Region.svs: series
        // 1 and 2 report isThumbnailSeries() == true in Bio-Formats 9.0.0).
        let thumbs: Vec<bool> = (0..reader.series_count())
            .map(|s| {
                reader.set_series(s).unwrap();
                reader.metadata().thumbnail
            })
            .collect();
        assert_eq!(thumbs, vec![false, true, true]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x33; 16]);

        let mut nested = SvsReader::new();
        nested.set_flattened_resolutions(false).unwrap();
        nested.set_id(&path).unwrap();
        assert_eq!(nested.resolution_count(), 2);
        nested.set_resolution(1).unwrap();
        assert_eq!((nested.metadata().size_x, nested.metadata().size_y), (4, 4));
    }

    // Expected values: Java SVSReader (9.x) on the same descriptions
    // (.tmp/bt-tiffw/gensvs.py s.svs).
    #[test]
    fn svs_ome_description_date_magnification_and_position_match_java() {
        let svs = build_svs_pyramid_tiff_with(
            "Aperio Image Library v1\r\n4x4 [0,0 4x4] JPEG Q=30|AppMag = 20|MPP = 0.25|\
             Date = 12/29/09|Time = 09:59:15|Left = 1.5|Top = 2.5",
            "Aperio Image Library v1\r\n4x4 -> 2x2 - |",
        );
        let path = std::env::temp_dir().join(format!("aperio_ome_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();
        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(
            ome.images[0].description.as_deref(),
            Some("Aperio Image Library v1")
        );
        // String.split drops the trailing empty token after '|'.
        assert_eq!(ome.images[1].description.as_deref(), Some("4x4 -> 2x2 - "));
        for image in &ome.images[..2] {
            assert_eq!(
                image.acquisition_date.as_deref(),
                Some("2009-12-29T09:59:15")
            );
        }
        assert_eq!(ome.images[0].physical_size_x, Some(0.25));
        assert_eq!(ome.images[1].physical_size_x, Some(0.5));
        assert_eq!(
            ome.instruments[0].objectives[0].nominal_magnification,
            Some(20.0)
        );
        assert_eq!(ome.images[0].planes[0].position_x, Some(1.5));
        assert_eq!(ome.images[0].planes[0].position_y, Some(2.5));
        assert_eq!(
            ome.images[0].planes[0].position_x_unit.as_deref(),
            Some("mm")
        );

        // MINIMUM: none of the comment-derived values.
        let mut reader = SvsReader::new();
        reader.set_metadata_options(crate::common::metadata::MetadataOptions {
            level: crate::common::metadata::MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].description, None);
        assert_eq!(ome.images[0].acquisition_date, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_pyramid_exposes_flattened_resolution_series_like_java_default() {
        let svs = build_svs_pyramid_tiff();
        let path = std::env::temp_dir().join(format!("aperio_pyramid_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();

        assert_eq!(
            reader.series_count(),
            4,
            "full resolution, sub-resolution, label, and macro public series"
        );
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].physical_size_x, Some(0.25));
        assert_eq!(ome.images[1].physical_size_x, Some(0.5));
        assert_eq!(ome.images[1].physical_size_y, Some(0.5));
        assert_eq!(ome.images[2].physical_size_x, None);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 4));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x11; 16]);

        assert!(reader.set_resolution(1).is_err());
        reader.set_series(1).unwrap();
        assert_eq!(reader.resolution(), 0);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (2, 2));
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x22; 4]);

        reader.set_series(2).unwrap();
        assert_eq!(reader.resolution(), 0);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x33]);

        reader.set_series(3).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x44]);

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_rgb_pixels_are_not_channel_separated_twice() {
        let svs = build_svs_rgb_tiff();
        let path = std::env::temp_dir().join(format!("aperio_rgb_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();

        assert!(reader.metadata().is_rgb);
        assert!(!reader.metadata().is_interleaved);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 10, 20, 100, 110]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            vec![2, 20, 110]
        );

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_description_keys_match_java_series_metadata() {
        let svs = build_svs_rgb_tiff();
        let path = std::env::temp_dir().join(format!("aperio_keys_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();
        let md = &reader.metadata().series_metadata;
        let get = |k: &str| match md.get(k) {
            Some(crate::common::metadata::MetadataValue::String(v)) => Some(v.as_str()),
            _ => None,
        };
        assert_eq!(get("MPP"), Some("0.25"));
        assert_eq!(get("AppMag"), Some("20"));
        assert_eq!(get("Comment"), Some("Aperio Image"));
        assert_eq!(get("aperio.MPP"), Some("0.25"));

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_ome_names_match_java_flattened_default_series_names() {
        let svs = build_svs_with_label_macro_tiff();
        let path =
            std::env::temp_dir().join(format!("aperio_label_macro_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();

        let ome = reader.ome_metadata().unwrap();
        let names: Vec<_> = ome
            .images
            .iter()
            .map(|image| image.name.as_deref())
            .collect();
        assert_eq!(
            names,
            vec![Some("Series 1"), Some("Series 2"), Some("Series 3")]
        );
        let channel = &ome.images[0].channels[0];
        assert_eq!(channel.name.as_deref(), Some("DAPI"));
        assert_eq!(channel.emission_wavelength, Some(461.0));
        assert_eq!(channel.excitation_wavelength, Some(358.0));

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn svs_regrouped_series_do_not_inherit_nikon_raw_marker() {
        let svs = build_svs_with_label_macro_tiff();
        let path =
            std::env::temp_dir().join(format!("aperio_no_nikon_marker_{}.svs", std::process::id()));
        std::fs::write(&path, &svs).unwrap();

        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();

        for s in 0..reader.series_count() {
            reader.set_series(s).unwrap();
            assert!(
                !reader
                    .metadata()
                    .series_metadata
                    .contains_key("NikonRawSubIFD"),
                "SVS series {s} must not carry Nikon-only SubIFD metadata"
            );
        }

        reader.close().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    // Java SVSReader sets noSubresolutions: a one-directory JPEG 2000 slide
    // has a single resolution, not levels decoded from the codestream.
    #[test]
    fn single_jpeg2000_svs_has_no_synthetic_levels() {
        let size = 64u32;
        let data = (0..size * size).map(|i| (i % 251) as i32).collect();
        let component = openjp2::ImageComponent::new(size, size, 8, false, data).unwrap();
        let image =
            openjp2::Image::new(size, size, openjp2::ColorSpace::Unknown, vec![component]).unwrap();
        let codestream = openjp2::Encoder::new()
            .resolutions(4)
            .encode(&image)
            .unwrap();
        let desc = b"Aperio Image Library v1|AppMag = 20\0";
        let mut d = Vec::new();
        d.extend_from_slice(b"II");
        d.extend_from_slice(&42u16.to_le_bytes());
        d.extend_from_slice(&8u32.to_le_bytes());
        let entries = 10u32;
        let ifd_end = 8 + 2 + entries * 12 + 4;
        let desc_off = ifd_end;
        let px_off = desc_off + desc.len() as u32;
        d.extend_from_slice(&(entries as u16).to_le_bytes());
        let mut entry = |tag: u16, kind: u16, count: u32, value: u32| {
            d.extend_from_slice(&tag.to_le_bytes());
            d.extend_from_slice(&kind.to_le_bytes());
            d.extend_from_slice(&count.to_le_bytes());
            d.extend_from_slice(&value.to_le_bytes());
        };
        entry(tag::IMAGE_WIDTH, 4, 1, size);
        entry(tag::IMAGE_LENGTH, 4, 1, size);
        entry(tag::BITS_PER_SAMPLE, 3, 1, 8);
        entry(tag::COMPRESSION, 3, 1, 33003);
        entry(tag::PHOTOMETRIC_INTERPRETATION, 3, 1, 1);
        entry(tag::IMAGE_DESCRIPTION, 2, desc.len() as u32, desc_off);
        entry(tag::STRIP_OFFSETS, 4, 1, px_off);
        entry(tag::SAMPLES_PER_PIXEL, 3, 1, 1);
        entry(tag::ROWS_PER_STRIP, 4, 1, size);
        entry(tag::STRIP_BYTE_COUNTS, 4, 1, codestream.len() as u32);
        d.extend_from_slice(&0u32.to_le_bytes());
        d.extend_from_slice(desc);
        d.extend_from_slice(&codestream);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.svs");
        std::fs::write(&path, &d).unwrap();
        let mut reader = SvsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap().len(), (size * size) as usize);

        let path = dir.path().join("single.tif");
        std::fs::write(&path, &d).unwrap();
        let mut reader = PyramidTiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 1);
    }
}
