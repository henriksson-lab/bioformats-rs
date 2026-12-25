//! Reader wrappers that transform pixel data or metadata on the fly.
//!
//! Equivalent to Java Bio-Formats' `ReaderWrapper` hierarchy:
//! `ChannelSeparator`, `ChannelMerger`, `ChannelFiller`, `DimensionSwapper`,
//! `MinMaxCalculator`.

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata, LookupTable};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use std::path::Path;

// Keep the allocating and caller-buffer APIs on the same plane mapping.
// Each wrapper rejects access when its transform would change the samples.
macro_rules! delegate_reader_methods {
    ($($cache:ident)?) => {
        fn axis_orientations(&self) -> [Option<crate::Orientation>; 5] {
            let axes = self.inner.axis_orientations();
            if axes.iter().all(Option::is_none) { return axes; }
            crate::common::orientation::reorder_axes(axes,self.inner.metadata().dimension_order,self.metadata().dimension_order)
        }
        fn suffix_necessary(&self) -> bool {
            self.inner.suffix_necessary()
        }
        fn has_flattened_resolutions(&self) -> bool {
            self.inner.has_flattened_resolutions()
        }
        fn set_flattened_resolutions(&mut self, value: bool) -> Result<()> {
            $(self.$cache = None;)?
            self.inner.set_flattened_resolutions(value)
        }
        fn set_metadata_options(&mut self, options: crate::MetadataOptions) {
            $(self.$cache = None;)?
            self.inner.set_metadata_options(options);
        }
        fn lookup_table(&mut self, plane: u32) -> Result<Option<LookupTable>> {
            match self.compressed_source_plane(plane) {
                Ok(source) => self.inner.lookup_table(source),
                Err(BioFormatsError::UnsupportedFormat(_)) => {
                    Ok(self.metadata().lookup_table.clone())
                }
                Err(err) => Err(err),
            }
        }
        fn compressed_level_info(&self, plane: u32, level: u32) -> Result<crate::CompressedExtractionSupport> {
            let source = match self.compressed_source_plane(plane) {
                Ok(source) => source,
                Err(BioFormatsError::UnsupportedFormat(reason)) => return Ok(crate::CompressedExtractionSupport::NotSupported { reason }),
                Err(err) => return Err(err),
            };
            let mut support = self.inner.compressed_level_info(source, level)?;
            if let crate::CompressedExtractionSupport::Supported(info) = &mut support {
                info.plane_index = plane;
            }
            Ok(support)
        }
        fn read_compressed_tile(&mut self, plane: u32, level: u32, col: u64, row: u64,
            modes: &[crate::CompressedTileMode]) -> Result<crate::CompressedTile> {
            let source = self.compressed_source_plane(plane)?;
            let mut tile = self.inner.read_compressed_tile(source, level, col, row, modes)?;
            tile.plane_index = plane;
            Ok(tile)
        }
        fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
            self.inner.tile_grid(self.compressed_source_plane(plane)?)
        }
        fn open_compressed_bytes(
            &mut self,
            plane: u32,
            col: u32,
            row: u32,
        ) -> Result<Option<Vec<u8>>> {
            let source = self.compressed_source_plane(plane)?;
            self.inner.open_compressed_bytes(source, col, row)
        }
        fn open_compressed_bytes_into(
            &mut self,
            plane: u32,
            col: u32,
            row: u32,
            buf: &mut [u8],
        ) -> Result<Option<usize>> {
            let source = self.compressed_source_plane(plane)?;
            self.inner.open_compressed_bytes_into(source, col, row, buf)
        }
    };
}

fn rgb_channel_count(meta: &ImageMetadata) -> u32 {
    if !meta.is_rgb {
        return 1;
    }
    let zt = meta.size_z.max(1).saturating_mul(meta.size_t.max(1));
    if zt > 0 && meta.image_count >= zt {
        let effective_c = (meta.image_count / zt).max(1);
        if effective_c > 0 && meta.size_c >= effective_c && meta.size_c % effective_c == 0 {
            return (meta.size_c / effective_c).max(1);
        }
    }
    meta.size_c.max(1)
}

fn effective_size_c(meta: &ImageMetadata) -> u32 {
    if meta.is_rgb {
        (meta.size_c / rgb_channel_count(meta)).max(1)
    } else {
        meta.size_c.max(1)
    }
}

fn wrapper_ome_metadata(
    inner: &dyn FormatReader,
    adjusted_meta: Option<&ImageMetadata>,
) -> Option<OmeMetadata> {
    let mut ome = inner.ome_metadata()?;
    if let Some(meta) = adjusted_meta {
        let image_index = inner.series();
        let image_index = if image_index < ome.images.len() {
            image_index
        } else {
            0
        };
        let target = ome.images.get_mut(image_index)?;
        target.pixels = Some(meta.into());
        let existing_channels = std::mem::take(&mut target.channels);
        let source_spp = rgb_channel_count(inner.metadata());
        let samples_per_pixel = rgb_channel_count(meta);
        let channel_count = effective_size_c(meta);
        let split = source_spp > 1 && samples_per_pixel == 1;
        target.channels = (0..channel_count)
            .map(|i| {
                let source = if split { i / source_spp } else { i };
                let mut channel = existing_channels
                    .get(source as usize)
                    .cloned()
                    .unwrap_or_default();
                channel.samples_per_pixel = samples_per_pixel;
                channel
            })
            .collect();
        if split {
            target.planes = target
                .planes
                .iter()
                .flat_map(|plane| {
                    (0..source_spp).map(move |sample| crate::OmePlane {
                        the_c: plane
                            .the_c
                            .saturating_mul(source_spp)
                            .saturating_add(sample),
                        ..plane.clone()
                    })
                })
                .collect();
        } else if channel_count < effective_size_c(inner.metadata()) {
            target.planes.retain(|p| p.the_c < channel_count);
        }
    }
    Some(ome)
}

// ── ChannelSeparator ────────────────────────────────────────────────────────

struct SourceRegion {
    plane: u32,
    bounds: [u32; 4],
    data: Vec<u8>,
}

/// Splits interleaved RGB planes into separate per-channel planes.
///
/// If the underlying reader returns interleaved RGB data (3 channels per plane),
/// the ChannelSeparator presents each channel as its own plane.
/// For a reader with `image_count = N` interleaved RGB planes, the separator
/// exposes `image_count = N * C` planes, where C is the channel count.
///
/// Non-RGB readers pass through unchanged.
pub struct ChannelSeparator {
    last_region: Option<SourceRegion>,
    inner: Box<dyn FormatReader>,
    adjusted_meta: Option<ImageMetadata>,
}

impl ChannelSeparator {
    pub fn new(inner: Box<dyn FormatReader>) -> Self {
        ChannelSeparator {
            last_region: None,
            inner,
            adjusted_meta: None,
        }
    }

    /// Java ChannelSeparator separates whenever `reader.isRGB() && !reader.isIndexed()`,
    /// regardless of interleaving. The split factor is `getRGBChannelCount()`,
    /// not total `SizeC`; RGB readers may still have multiple effective C planes.
    fn should_split(meta: &ImageMetadata) -> bool {
        meta.is_rgb && !meta.is_indexed && rgb_channel_count(meta) > 1
    }

    fn rebuild_meta(&mut self) {
        self.last_region = None;
        let meta = self.inner.metadata();
        if Self::should_split(meta) {
            let mut adjusted = meta.clone();
            // Java getImageCount() = getRGBChannelCount() * reader.getImageCount().
            adjusted.image_count = meta.image_count * rgb_channel_count(meta);
            adjusted.dimension_order = channel_first_dimension_order(meta.dimension_order);
            adjusted.is_interleaved = false;
            adjusted.is_rgb = false;
            self.adjusted_meta = Some(adjusted);
        } else {
            self.adjusted_meta = None;
        }
    }

    /// Extract one channel using `ImageTools.splitChannels` semantics, handling
    /// both interleaved (RGBRGB…) and planar (RRR…GGG…BBB…) source layouts.
    ///
    /// `n_channels` is the RGB channel count (split factor), `bps` is bytes per
    /// sample. For planar data the channel is one contiguous block of length
    /// `data.len() / n_channels`; for interleaved data the channel's samples are
    /// strided by `n_channels * bps`.
    fn extract_channel(
        data: &[u8],
        channel: usize,
        n_channels: usize,
        bps: usize,
        interleaved: bool,
    ) -> Vec<u8> {
        if n_channels <= 1 {
            return data.to_vec();
        }
        let channel_length = data.len() / n_channels;
        if !interleaved {
            // Planar: contiguous block at channel_length * channel.
            let start = channel_length * channel;
            let end = (start + channel_length).min(data.len());
            if start >= data.len() {
                return vec![0u8; channel_length];
            }
            let mut out = data[start..end].to_vec();
            out.resize(channel_length, 0);
            out
        } else {
            // Interleaved: pick `bps` bytes every `n_channels * bps` bytes.
            let stride = n_channels * bps;
            let mut out = Vec::with_capacity(channel_length);
            let mut i = 0;
            while i < data.len() {
                for k in 0..bps {
                    let src = i + channel * bps + k;
                    if out.len() < channel_length && src < data.len() {
                        out.push(data[src]);
                    }
                }
                i += stride;
            }
            out.resize(channel_length, 0);
            out
        }
    }

    fn source_plane_for_separated_plane(meta: &ImageMetadata, plane_index: u32) -> Result<u32> {
        let rgb_channels = rgb_channel_count(meta);
        let effective_c = effective_size_c(meta);
        let adjusted_count = meta
            .image_count
            .checked_mul(rgb_channels)
            .ok_or_else(|| BioFormatsError::InvalidData("separated plane count overflow".into()))?;
        if plane_index >= adjusted_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        let adjusted_order = channel_first_dimension_order(meta.dimension_order);
        let (z, c, t) = decompose_plane(
            plane_index,
            meta.size_z.max(1),
            meta.size_c.max(1),
            meta.size_t.max(1),
            adjusted_order,
        );
        let source_c = c / rgb_channels;
        if source_c >= effective_c {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        let source = compose_plane(
            z,
            source_c,
            t,
            meta.size_z.max(1),
            effective_c,
            meta.size_t.max(1),
            meta.dimension_order,
        );
        if source >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(source));
        }
        Ok(source)
    }
}

impl ChannelSeparator {
    fn separated_region(&mut self, index: u32, bounds: [u32; 4], full: bool) -> Result<Vec<u8>> {
        const LIMIT: usize = 8 * 1024 * 1024;
        let meta = self.inner.metadata();
        let plane = Self::source_plane_for_separated_plane(meta, index)?;
        let nc = rgb_channel_count(meta) as usize;
        let bps = meta.pixel_type.bytes_per_sample();
        let channel = index as usize % nc;
        let interleaved = meta.is_interleaved;
        let extract = |data: &[u8]| Self::extract_channel(data, channel, nc, bps, interleaved);
        if let Some(last) = &self.last_region {
            if last.plane == plane && last.bounds == bounds {
                return Ok(extract(&last.data));
            }
        }
        self.last_region = None;
        let [x, y, w, h] = bounds;
        let row = (w as usize).saturating_mul(nc).saturating_mul(bps);
        let strip = (LIMIT / row.max(1)).max(1) as u32;
        if h > strip {
            crate::common::region::validate_region(
                "ChannelSeparator",
                meta.size_x,
                meta.size_y,
                x,
                y,
                w,
                h,
            )?;
            let mut out = Vec::new();
            for offset in (0..h).step_by(strip as usize) {
                let data =
                    self.inner
                        .open_bytes_region(plane, x, y + offset, w, strip.min(h - offset))?;
                out.extend(extract(&data));
            }
            return Ok(out);
        }
        let data = if full {
            self.inner.open_bytes(plane)?
        } else {
            self.inner.open_bytes_region(plane, x, y, w, h)?
        };
        let out = extract(&data);
        if data.capacity() <= LIMIT {
            self.last_region = Some(SourceRegion {
                plane,
                bounds,
                data,
            });
        }
        Ok(out)
    }

    fn compressed_source_plane(&self, plane: u32) -> Result<u32> {
        // A stored block cannot represent a transformed channel layout.
        if Self::should_split(self.inner.metadata()) {
            return Err(BioFormatsError::UnsupportedFormat(
                "ChannelSeparator changes the source tile channels".into(),
            ));
        }
        Ok(plane)
    }
}

impl FormatReader for ChannelSeparator {
    delegate_reader_methods!(last_region);
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.last_region = None;
        self.inner.set_id(path)?;
        self.rebuild_meta();
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.last_region = None;
        self.adjusted_meta = None;
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.inner.series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        self.inner.set_series(series)?;
        self.rebuild_meta();
        Ok(())
    }

    fn series(&self) -> usize {
        self.inner.series()
    }

    fn metadata(&self) -> &ImageMetadata {
        self.adjusted_meta
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.inner.metadata();
        if !Self::should_split(meta) {
            return self.inner.open_bytes(plane_index);
        }
        self.separated_region(plane_index, [0, 0, meta.size_x, meta.size_y], true)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if !Self::should_split(self.inner.metadata()) {
            return self.inner.open_bytes_region(plane_index, x, y, w, h);
        }
        self.separated_region(plane_index, [x, y, w, h], false)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let (is_split, nc, bps, interleaved) = {
            let meta = self.inner.metadata();
            (
                Self::should_split(meta),
                rgb_channel_count(meta),
                meta.pixel_type.bytes_per_sample(),
                meta.is_interleaved,
            )
        };
        if is_split {
            let real_plane =
                Self::source_plane_for_separated_plane(self.inner.metadata(), plane_index)?;
            let channel = (plane_index % nc) as usize;
            let data = self.inner.open_thumb_bytes(real_plane)?;
            Ok(Self::extract_channel(
                &data,
                channel,
                nc as usize,
                bps,
                interleaved,
            ))
        } else {
            self.inner.open_thumb_bytes(plane_index)
        }
    }

    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)?;
        self.rebuild_meta();
        Ok(())
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        wrapper_ome_metadata(self.inner.as_ref(), self.adjusted_meta.as_ref())
    }
}

// ── ChannelMerger ───────────────────────────────────────────────────────────

/// Merges separate per-channel planes into interleaved RGB planes.
///
/// If the underlying reader returns separate grayscale planes for each channel,
/// the ChannelMerger reads N consecutive planes and interleaves them into one
/// RGB plane. Exposes `image_count = original_count / C`.
///
/// Only activates when the reader has multiple channels that are NOT interleaved.
pub struct ChannelMerger {
    inner: Box<dyn FormatReader>,
    adjusted_meta: Option<ImageMetadata>,
}

impl ChannelMerger {
    pub fn new(inner: Box<dyn FormatReader>) -> Self {
        ChannelMerger {
            inner,
            adjusted_meta: None,
        }
    }

    /// Java ChannelMerger.canMerge(): `c > 1 && c <= 4 && !reader.isRGB()`.
    fn can_merge(meta: &ImageMetadata) -> bool {
        meta.size_c > 1 && meta.size_c <= 4 && !meta.is_rgb
    }

    fn rebuild_meta(&mut self) -> Result<()> {
        let meta = self.inner.metadata();
        if Self::can_merge(meta) {
            if meta.image_count % meta.size_c != 0 {
                return Err(BioFormatsError::InvalidData(format!(
                    "cannot merge {} planes into {} channels",
                    meta.image_count, meta.size_c
                )));
            }
            let expected_count = meta
                .size_z
                .checked_mul(meta.size_c)
                .and_then(|v| v.checked_mul(meta.size_t))
                .ok_or_else(|| BioFormatsError::InvalidData("Z/C/T plane count overflow".into()))?;
            if expected_count != meta.image_count {
                return Err(BioFormatsError::InvalidData(format!(
                    "metadata Z/C/T plane count {expected_count} does not match image count {}",
                    meta.image_count
                )));
            }
            let mut adjusted = meta.clone();
            // Java: getImageCount() divides by getSizeC() when canMerge().
            adjusted.image_count = meta.image_count / meta.size_c;
            adjusted.dimension_order = channel_first_dimension_order(meta.dimension_order);
            // Java isRGB() returns true and isInterleaved() returns false when merging.
            adjusted.is_rgb = true;
            adjusted.is_interleaved = false;
            // Java isIndexed(): !canMerge() && reader.isIndexed().
            adjusted.is_indexed = false;
            self.adjusted_meta = Some(adjusted);
        } else {
            self.adjusted_meta = None;
        }
        Ok(())
    }

    /// Concatenate N channel buffers into one planar/contiguous buffer.
    ///
    /// Java ChannelMerger.openBytes copies each channel as a contiguous block:
    /// `System.arraycopy(b, 0, buf, c * b.length, b.length)`. The result is
    /// non-interleaved (channel 0 bytes, then channel 1 bytes, ...).
    fn concatenate(channels: &[Vec<u8>]) -> Vec<u8> {
        let total: usize = channels.iter().map(|c| c.len()).sum();
        let mut out = Vec::with_capacity(total);
        for ch in channels {
            out.extend_from_slice(ch);
        }
        out
    }

    fn source_plane_for_channel(&self, plane_index: u32, channel: u32) -> Result<u32> {
        let meta = self.inner.metadata();
        let target_count = meta
            .size_z
            .checked_mul(meta.size_t)
            .ok_or_else(|| BioFormatsError::InvalidData("Z/T plane count overflow".into()))?;
        if plane_index >= target_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if channel >= meta.size_c {
            return Err(BioFormatsError::PlaneOutOfRange(channel));
        }

        let (z, t) = decompose_plane_without_channel(
            plane_index,
            meta.size_z,
            meta.size_t,
            meta.dimension_order,
        );
        let source = compose_plane(
            z,
            channel,
            t,
            meta.size_z,
            meta.size_c,
            meta.size_t,
            meta.dimension_order,
        );
        if source >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(source));
        }
        Ok(source)
    }
}

impl ChannelMerger {
    fn compressed_source_plane(&self, plane: u32) -> Result<u32> {
        // A stored block cannot represent a transformed channel layout.
        if self.adjusted_meta.is_some() {
            return Err(BioFormatsError::UnsupportedFormat(
                "ChannelMerger changes the source tile channels".into(),
            ));
        }
        Ok(plane)
    }
}

impl FormatReader for ChannelMerger {
    delegate_reader_methods!();
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.set_id(path)?;
        self.rebuild_meta()
    }

    fn close(&mut self) -> Result<()> {
        self.adjusted_meta = None;
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.inner.series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        self.inner.set_series(series)?;
        self.rebuild_meta()
    }

    fn series(&self) -> usize {
        self.inner.series()
    }

    fn metadata(&self) -> &ImageMetadata {
        self.adjusted_meta
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let (is_merge, nc) = {
            let meta = self.inner.metadata();
            (self.adjusted_meta.is_some(), meta.size_c)
        };
        if is_merge {
            let mut channels = Vec::with_capacity(nc as usize);
            for c in 0..nc {
                let source = self.source_plane_for_channel(plane_index, c)?;
                channels.push(self.inner.open_bytes(source)?);
            }
            Ok(Self::concatenate(&channels))
        } else {
            self.inner.open_bytes(plane_index)
        }
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let (is_merge, nc) = {
            let meta = self.inner.metadata();
            (self.adjusted_meta.is_some(), meta.size_c)
        };
        if is_merge {
            let mut channels = Vec::with_capacity(nc as usize);
            for c in 0..nc {
                let source = self.source_plane_for_channel(plane_index, c)?;
                channels.push(self.inner.open_bytes_region(source, x, y, w, h)?);
            }
            Ok(Self::concatenate(&channels))
        } else {
            self.inner.open_bytes_region(plane_index, x, y, w, h)
        }
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let (is_merge, nc) = {
            let meta = self.inner.metadata();
            (self.adjusted_meta.is_some(), meta.size_c)
        };
        if is_merge {
            let mut channels = Vec::with_capacity(nc as usize);
            for c in 0..nc {
                let source = self.source_plane_for_channel(plane_index, c)?;
                channels.push(self.inner.open_thumb_bytes(source)?);
            }
            Ok(Self::concatenate(&channels))
        } else {
            self.inner.open_thumb_bytes(plane_index)
        }
    }

    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)?;
        self.rebuild_meta()
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        wrapper_ome_metadata(self.inner.as_ref(), self.adjusted_meta.as_ref())
    }
}

// ── DimensionSwapper ────────────────────────────────────────────────────────

/// Swaps dimension order of the metadata, remapping plane indices accordingly.
///
/// The underlying pixel data is unchanged — only the interpretation of which
/// plane corresponds to which (Z, C, T) coordinate changes.
pub struct DimensionSwapper {
    inner: Box<dyn FormatReader>,
    target_order: DimensionOrder,
    adjusted_meta: Option<ImageMetadata>,
}

impl DimensionSwapper {
    pub fn new(inner: Box<dyn FormatReader>, target_order: DimensionOrder) -> Self {
        DimensionSwapper {
            inner,
            target_order,
            adjusted_meta: None,
        }
    }

    fn rebuild_meta(&mut self) {
        let meta = self.inner.metadata();
        let mut adjusted = meta.clone();
        adjusted.dimension_order = self.target_order;
        self.adjusted_meta = Some(adjusted);
    }

    /// Convert a linear plane index from the target dimension order to the
    /// source dimension order.
    fn remap_plane(&self, plane_index: u32) -> Result<u32> {
        let meta = self.inner.metadata();
        let (sz, sc, st) = (meta.size_z, meta.size_c, meta.size_t);
        if sz == 0 || sc == 0 || st == 0 {
            return Err(BioFormatsError::InvalidData(format!(
                "zero dimension in Z/C/T sizes: {sz}/{sc}/{st}"
            )));
        }

        let sc = effective_size_c(meta);
        let plane_count = sz
            .checked_mul(sc)
            .and_then(|v| v.checked_mul(st))
            .ok_or_else(|| BioFormatsError::InvalidData("Z/C/T plane count overflow".into()))?;
        if plane_index >= plane_count || plane_index >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }

        // Decompose plane_index according to target order
        let (z, c, t) = decompose_plane(plane_index, sz, sc, st, self.target_order);
        // Recompose according to source order
        Ok(compose_plane(z, c, t, sz, sc, st, meta.dimension_order))
    }
}

/// Decompose a linear plane index into (z, c, t) given a dimension order.
fn decompose_plane(
    index: u32,
    sz: u32,
    sc: u32,
    st: u32,
    order: DimensionOrder,
) -> (u32, u32, u32) {
    match order {
        DimensionOrder::XYZCT => {
            let z = index % sz;
            let c = (index / sz) % sc;
            let t = index / (sz * sc);
            (z, c, t)
        }
        DimensionOrder::XYZTC => {
            let z = index % sz;
            let t = (index / sz) % st;
            let c = index / (sz * st);
            (z, c, t)
        }
        DimensionOrder::XYCZT => {
            let c = index % sc;
            let z = (index / sc) % sz;
            let t = index / (sc * sz);
            (z, c, t)
        }
        DimensionOrder::XYCTZ => {
            let c = index % sc;
            let t = (index / sc) % st;
            let z = index / (sc * st);
            (z, c, t)
        }
        DimensionOrder::XYTCZ => {
            let t = index % st;
            let c = (index / st) % sc;
            let z = index / (st * sc);
            (z, c, t)
        }
        DimensionOrder::XYTZC => {
            let t = index % st;
            let z = (index / st) % sz;
            let c = index / (st * sz);
            (z, c, t)
        }
    }
}

fn channel_first_dimension_order(order: DimensionOrder) -> DimensionOrder {
    match order {
        DimensionOrder::XYZCT | DimensionOrder::XYZTC | DimensionOrder::XYCZT => {
            DimensionOrder::XYCZT
        }
        DimensionOrder::XYCTZ | DimensionOrder::XYTCZ | DimensionOrder::XYTZC => {
            DimensionOrder::XYCTZ
        }
    }
}

fn decompose_plane_without_channel(
    index: u32,
    sz: u32,
    st: u32,
    order: DimensionOrder,
) -> (u32, u32) {
    match order {
        DimensionOrder::XYZCT | DimensionOrder::XYZTC | DimensionOrder::XYCZT => {
            let z = index % sz;
            let t = index / sz;
            (z, t)
        }
        DimensionOrder::XYCTZ | DimensionOrder::XYTCZ | DimensionOrder::XYTZC => {
            let t = index % st;
            let z = index / st;
            (z, t)
        }
    }
}

/// Compose (z, c, t) into a linear plane index given a dimension order.
fn compose_plane(z: u32, c: u32, t: u32, sz: u32, sc: u32, st: u32, order: DimensionOrder) -> u32 {
    match order {
        DimensionOrder::XYZCT => t * sz * sc + c * sz + z,
        DimensionOrder::XYZTC => c * sz * st + t * sz + z,
        DimensionOrder::XYCZT => t * sc * sz + z * sc + c,
        DimensionOrder::XYCTZ => z * sc * st + t * sc + c,
        DimensionOrder::XYTCZ => z * st * sc + c * st + t,
        DimensionOrder::XYTZC => c * st * sz + z * st + t,
    }
}

impl DimensionSwapper {
    fn compressed_source_plane(&self, plane: u32) -> Result<u32> {
        self.remap_plane(plane)
    }
}

impl FormatReader for DimensionSwapper {
    delegate_reader_methods!();
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.set_id(path)?;
        self.rebuild_meta();
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.adjusted_meta = None;
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.inner.series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        self.inner.set_series(series)?;
        self.rebuild_meta();
        Ok(())
    }

    fn series(&self) -> usize {
        self.inner.series()
    }

    fn metadata(&self) -> &ImageMetadata {
        self.adjusted_meta
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let remapped = self.remap_plane(plane_index)?;
        self.inner.open_bytes(remapped)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let remapped = self.remap_plane(plane_index)?;
        self.inner.open_bytes_region(remapped, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let remapped = self.remap_plane(plane_index)?;
        self.inner.open_thumb_bytes(remapped)
    }

    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)?;
        self.rebuild_meta();
        Ok(())
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        wrapper_ome_metadata(self.inner.as_ref(), self.adjusted_meta.as_ref())
    }
}

// ── MinMaxCalculator ────────────────────────────────────────────────────────

/// Computes per-channel min/max pixel values, caching results after first read.
///
/// After reading a plane, the min/max values for each channel are available
/// via `channel_min_max()`. Values are lazily computed — only planes that have
/// been read contribute to the statistics.
pub struct MinMaxCalculator {
    inner: Box<dyn FormatReader>,
    /// Per-channel (min, max) as f64 for the active (series, resolution).
    /// Updated on each `open_bytes` call.
    channel_stats: Vec<(f64, f64)>,
    /// Java keeps `chanMin/chanMax[coreIndex]` for every core while reading;
    /// statistics of inactive (series, resolution) pairs are parked here.
    other_stats: std::collections::HashMap<(usize, usize), Vec<(f64, f64)>>,
}

impl MinMaxCalculator {
    pub fn new(inner: Box<dyn FormatReader>) -> Self {
        MinMaxCalculator {
            inner,
            channel_stats: Vec::new(),
            other_stats: std::collections::HashMap::new(),
        }
    }

    /// Return per-channel (min, max) values computed so far.
    pub fn channel_min_max(&self) -> &[(f64, f64)] {
        &self.channel_stats
    }

    /// Update per-channel min/max statistics for one plane.
    ///
    /// Ports `MinMaxCalculator.updateMinMax`. The plane's channel coordinate
    /// selects which `chanMin/chanMax` slots to update:
    /// `cBase = getZCTCoords(no)[1] * numRGB`. Each of the `numRGB` samples in
    /// the plane updates `chanMax[cBase + c]`. `numRGB` is the RGB channel count
    /// (`size_c` when RGB, else 1); the per-channel stat array therefore has
    /// `effectiveSizeC * numRGB == size_c` slots. Sample addressing follows Java:
    /// `idx = bpp * (interleaved ? i*numRGB + c : c*pixels + i)`.
    fn update_stats(&mut self, plane_index: u32, data: &[u8]) {
        let meta = self.inner.metadata();
        let bps = meta.pixel_type.bytes_per_sample();
        if bps == 0 {
            return;
        }
        let pt = meta.pixel_type;
        let little_endian = meta.is_little_endian;
        // numRGB = getRGBChannelCount(); effectiveSizeC = size_c / numRGB.
        let num_rgb = rgb_channel_count(meta) as usize;
        let total_channels = meta.size_c.max(1) as usize;
        let interleaved = meta.is_interleaved && meta.is_rgb;

        // Determine the plane's C coordinate (Java getZCTCoords(no)[1]).
        let (sz, sc, st) = (
            meta.size_z.max(1),
            // effectiveSizeC: the number of distinct C planes.
            effective_size_c(meta),
            meta.size_t.max(1),
        );
        let plane_count = (sz as usize) * (sc as usize) * (st as usize);
        let c_coord = if (plane_index as usize) < plane_count {
            let (_z, c, _t) = decompose_plane(plane_index, sz, sc, st, meta.dimension_order);
            c as usize
        } else {
            0
        };
        let c_base = c_coord * num_rgb;

        while self.channel_stats.len() < total_channels {
            self.channel_stats.push((f64::INFINITY, f64::NEG_INFINITY));
        }

        let pixels = data.len() / (bps * num_rgb).max(1);
        for i in 0..pixels {
            for c in 0..num_rgb {
                let sample = if interleaved {
                    i * num_rgb + c
                } else {
                    c * pixels + i
                };
                let offset = bps * sample;
                let val = match read_sample_checked(data, offset, pt, little_endian) {
                    Some(v) => v,
                    None => continue,
                };
                let slot = c_base + c;
                if slot < self.channel_stats.len() {
                    let (ref mut mn, ref mut mx) = self.channel_stats[slot];
                    if val < *mn {
                        *mn = val;
                    }
                    if val > *mx {
                        *mx = val;
                    }
                }
            }
        }
    }
}

/// Decode one sample at `offset`, returning `None` if the buffer is too short
/// to hold a full sample of `pt` (rather than panicking on a truncated plane).
fn read_sample_checked(
    data: &[u8],
    offset: usize,
    pt: PixelType,
    little_endian: bool,
) -> Option<f64> {
    let n = pt.bytes_per_sample().max(1);
    let slice = data.get(offset..offset + n)?;
    let value = match pt {
        PixelType::Uint8 => slice[0] as f64,
        PixelType::Int8 => slice[0] as i8 as f64,
        PixelType::Uint16 => {
            let bytes = [slice[0], slice[1]];
            (if little_endian {
                u16::from_le_bytes(bytes)
            } else {
                u16::from_be_bytes(bytes)
            }) as f64
        }
        PixelType::Int16 => {
            let bytes = [slice[0], slice[1]];
            (if little_endian {
                i16::from_le_bytes(bytes)
            } else {
                i16::from_be_bytes(bytes)
            }) as f64
        }
        PixelType::Uint32 => {
            let bytes = [slice[0], slice[1], slice[2], slice[3]];
            (if little_endian {
                u32::from_le_bytes(bytes)
            } else {
                u32::from_be_bytes(bytes)
            }) as f64
        }
        PixelType::Int32 => {
            let bytes = [slice[0], slice[1], slice[2], slice[3]];
            (if little_endian {
                i32::from_le_bytes(bytes)
            } else {
                i32::from_be_bytes(bytes)
            }) as f64
        }
        PixelType::Float32 => {
            let bytes = [slice[0], slice[1], slice[2], slice[3]];
            (if little_endian {
                f32::from_le_bytes(bytes)
            } else {
                f32::from_be_bytes(bytes)
            }) as f64
        }
        PixelType::Float64 => {
            let bytes = [
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ];
            if little_endian {
                f64::from_le_bytes(bytes)
            } else {
                f64::from_be_bytes(bytes)
            }
        }
        PixelType::Bit => {
            if slice[0] != 0 {
                1.0
            } else {
                0.0
            }
        }
    };
    Some(value)
}

impl MinMaxCalculator {
    fn compressed_source_plane(&self, plane: u32) -> Result<u32> {
        Ok(plane)
    }
}

impl FormatReader for MinMaxCalculator {
    delegate_reader_methods!();
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.channel_stats.clear();
        self.other_stats.clear();
        self.inner.set_id(path)
    }

    fn close(&mut self) -> Result<()> {
        self.channel_stats.clear();
        self.other_stats.clear();
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.inner.series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        let old = (self.inner.series(), self.inner.resolution());
        self.inner.set_series(series)?;
        let new = (self.inner.series(), self.inner.resolution());
        if old != new {
            let stats = std::mem::take(&mut self.channel_stats);
            self.other_stats.insert(old, stats);
            self.channel_stats = self.other_stats.remove(&new).unwrap_or_default();
        }
        Ok(())
    }

    fn series(&self) -> usize {
        self.inner.series()
    }
    fn metadata(&self) -> &ImageMetadata {
        self.inner.metadata()
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let data = self.inner.open_bytes(plane_index)?;
        self.update_stats(plane_index, &data);
        Ok(data)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let data = self.inner.open_bytes_region(plane_index, x, y, w, h)?;
        self.update_stats(plane_index, &data);
        Ok(data)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner.open_thumb_bytes(plane_index)
    }

    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        let old = (self.inner.series(), self.inner.resolution());
        self.inner.set_resolution(level)?;
        let new = (self.inner.series(), self.inner.resolution());
        if old != new {
            let stats = std::mem::take(&mut self.channel_stats);
            self.other_stats.insert(old, stats);
            self.channel_stats = self.other_stats.remove(&new).unwrap_or_default();
        }
        Ok(())
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        wrapper_ome_metadata(self.inner.as_ref(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockReader {
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        meta: ImageMetadata,
        planes: Vec<Vec<u8>>,
        ome: Option<OmeMetadata>,
        luts: Vec<LookupTable>,
    }

    impl MockReader {
        fn new(meta: ImageMetadata, planes: Vec<Vec<u8>>) -> Self {
            Self {
                meta,
                planes,
                reads: Default::default(),
                ome: None,
                luts: Vec::new(),
            }
        }

        fn with_ome(mut self, ome: OmeMetadata) -> Self {
            self.ome = Some(ome);
            self
        }

        fn with_luts(mut self, luts: Vec<LookupTable>) -> Self {
            self.luts = luts;
            self
        }
    }

    struct MultiResolutionMockReader {
        metas: Vec<ImageMetadata>,
        planes: Vec<Vec<Vec<u8>>>,
        resolution: usize,
    }

    impl MultiResolutionMockReader {
        fn new(metas: Vec<ImageMetadata>, planes: Vec<Vec<Vec<u8>>>) -> Self {
            Self {
                metas,
                planes,
                resolution: 0,
            }
        }
    }

    impl FormatReader for MultiResolutionMockReader {
        fn is_this_type_by_name(&self, _path: &Path) -> bool {
            true
        }
        fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
            true
        }
        fn set_id(&mut self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn series_count(&self) -> usize {
            1
        }
        fn set_series(&mut self, _series: usize) -> Result<()> {
            Ok(())
        }
        fn series(&self) -> usize {
            0
        }
        fn metadata(&self) -> &ImageMetadata {
            &self.metas[self.resolution]
        }
        fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
            self.planes
                .get(self.resolution)
                .and_then(|planes| planes.get(plane_index as usize))
                .cloned()
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))
        }
        fn open_bytes_region(
            &mut self,
            plane_index: u32,
            _x: u32,
            _y: u32,
            _w: u32,
            _h: u32,
        ) -> Result<Vec<u8>> {
            self.open_bytes(plane_index)
        }
        fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
            self.open_bytes(plane_index)
        }
        fn resolution_count(&self) -> usize {
            self.metas.len()
        }
        fn set_resolution(&mut self, level: usize) -> Result<()> {
            if level >= self.metas.len() {
                return Err(BioFormatsError::InvalidData(format!(
                    "resolution {level} out of range"
                )));
            }
            self.resolution = level;
            Ok(())
        }
        fn resolution(&self) -> usize {
            self.resolution
        }
    }

    impl FormatReader for MockReader {
        fn is_this_type_by_name(&self, _path: &Path) -> bool {
            true
        }
        fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
            true
        }
        fn set_id(&mut self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn series_count(&self) -> usize {
            1
        }
        fn set_series(&mut self, _series: usize) -> Result<()> {
            Ok(())
        }
        fn series(&self) -> usize {
            0
        }
        fn metadata(&self) -> &ImageMetadata {
            &self.meta
        }

        fn open_compressed_bytes(&mut self, plane: u32, _: u32, _: u32) -> Result<Option<Vec<u8>>> {
            self.open_bytes(plane).map(Some)
        }

        fn compressed_level_info(
            &self,
            plane_index: u32,
            level: u32,
        ) -> Result<crate::CompressedExtractionSupport> {
            Ok(crate::CompressedExtractionSupport::Supported(
                crate::CompressedLevelInfo {
                    plane_index,
                    level,
                    width: 1,
                    height: 1,
                    tile_width: 1,
                    tile_height: 1,
                    tiles_across: 1,
                    tiles_down: 1,
                    codec: crate::LossyCodec::JpegXr,
                    modes: vec![crate::CompressedTileMode::OriginalBytes],
                    constraints: vec![],
                },
            ))
        }
        fn read_compressed_tile(
            &mut self,
            plane_index: u32,
            level: u32,
            col: u64,
            row: u64,
            _: &[crate::CompressedTileMode],
        ) -> Result<crate::CompressedTile> {
            Ok(crate::CompressedTile {
                plane_index,
                level,
                col,
                row,
                origin_x: 0,
                origin_y: 0,
                width: 1,
                height: 1,
                nominal_tile_width: 1,
                nominal_tile_height: 1,
                codec: crate::LossyCodec::JpegXr,
                mode: crate::CompressedTileMode::OriginalBytes,
                bytes: crate::CompressedBytes::Owned(self.open_bytes(plane_index)?),
            })
        }
        fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.planes
                .get(plane_index as usize)
                .cloned()
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))
        }

        fn open_bytes_region(
            &mut self,
            plane_index: u32,
            _x: u32,
            _y: u32,
            _w: u32,
            _h: u32,
        ) -> Result<Vec<u8>> {
            self.open_bytes(plane_index)
        }

        fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
            self.open_bytes(plane_index)
        }

        fn ome_metadata(&self) -> Option<OmeMetadata> {
            self.ome.clone()
        }

        fn lookup_table(&mut self, plane_index: u32) -> Result<Option<LookupTable>> {
            Ok(self
                .luts
                .get(plane_index as usize)
                .cloned()
                .or_else(|| self.meta.lookup_table.clone()))
        }
    }

    #[test]
    fn minmax_calculator_uses_big_endian_multi_byte_samples() {
        let mut meta = ImageMetadata::default();
        meta.size_x = 3;
        meta.size_y = 1;
        meta.pixel_type = PixelType::Uint16;
        meta.bits_per_pixel = 16;
        meta.is_little_endian = false;

        let data = vec![0x00, 0x02, 0x01, 0x00, 0x00, 0x10];
        let inner = Box::new(MockReader::new(meta, vec![data]));
        let mut calc = MinMaxCalculator::new(inner);

        calc.open_bytes(0).expect("open_bytes");

        assert_eq!(calc.channel_min_max(), &[(2.0, 256.0)]);
    }

    #[test]
    fn dimension_swapper_rgb_uses_effective_channels_for_pixels_and_tiles() {
        let meta = ImageMetadata {
            is_rgb: true,
            size_z: 2,
            size_t: 1,
            size_c: 3,
            image_count: 2,
            dimension_order: DimensionOrder::XYZCT,
            ..Default::default()
        };
        let mut reader = DimensionSwapper::new(
            Box::new(MockReader::new(meta, vec![vec![1, 2, 3], vec![4, 5, 6]])),
            DimensionOrder::XYCZT,
        );
        assert_eq!(reader.open_bytes(1).unwrap(), [4, 5, 6]);
        let mut buf = [0; 3];
        assert_eq!(
            reader
                .open_compressed_bytes_into(1, 0, 0, &mut buf)
                .unwrap(),
            Some(3)
        );
        assert_eq!(buf, [4, 5, 6]);
        assert!(reader.open_compressed_bytes(2, 0, 0).is_err());
    }

    #[test]
    fn dimension_swapper_rejects_zero_ztc_dimensions() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 0;
        meta.size_c = 1;
        meta.size_t = 1;

        let inner = Box::new(MockReader::new(meta, vec![vec![0]]));
        let mut swapper = DimensionSwapper::new(inner, DimensionOrder::XYZTC);

        let err = swapper.open_bytes(0).expect_err("zero Z must be rejected");
        assert!(matches!(err, BioFormatsError::InvalidData(_)));
    }

    #[test]
    fn dimension_swapper_rejects_out_of_range_target_plane() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 2;
        meta.size_c = 2;
        meta.size_t = 1;
        meta.dimension_order = DimensionOrder::XYZCT;
        meta.image_count = 4;

        let planes = vec![vec![0], vec![1], vec![2], vec![3]];
        let inner = Box::new(MockReader::new(meta, planes));
        let mut swapper = DimensionSwapper::new(inner, DimensionOrder::XYCZT);

        assert_eq!(
            swapper.open_compressed_bytes(1, 0, 0).unwrap().unwrap(),
            vec![2]
        );
        let err = swapper.open_bytes(4).expect_err("plane 4 is outside 0..4");
        assert!(matches!(err, BioFormatsError::PlaneOutOfRange(4)));
    }

    #[test]
    fn channel_merger_uses_dimension_order_for_source_planes() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 2;
        meta.size_c = 2;
        meta.size_t = 1;
        meta.image_count = 4;
        meta.dimension_order = DimensionOrder::XYZCT;
        meta.is_rgb = false;
        meta.is_interleaved = false;

        let planes = vec![vec![10], vec![20], vec![30], vec![40]];
        let inner = Box::new(MockReader::new(meta, planes));
        let mut merger = ChannelMerger::new(inner);
        merger.rebuild_meta().expect("merge metadata");

        assert!(matches!(
            merger.open_compressed_bytes(0, 0, 0),
            Err(BioFormatsError::UnsupportedFormat(_))
        ));
        let z0 = merger.open_bytes(0).expect("z0");
        let z1 = merger.open_bytes(1).expect("z1");

        assert_eq!(z0, vec![10, 30]);
        assert_eq!(z1, vec![20, 40]);
    }

    #[test]
    fn channel_merger_rejects_non_divisible_stacks() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 1;
        meta.size_c = 2;
        meta.size_t = 1;
        meta.image_count = 3;
        meta.is_rgb = false;
        meta.is_interleaved = false;

        let inner = Box::new(MockReader::new(meta, vec![vec![1], vec![2], vec![3]]));
        let mut merger = ChannelMerger::new(inner);

        let err = merger
            .rebuild_meta()
            .expect_err("non-divisible channel stack must fail");
        assert!(matches!(err, BioFormatsError::InvalidData(_)));
    }

    #[test]
    fn separated_siblings_reuse_source_and_inherit_their_channel() {
        let meta = ImageMetadata {
            is_rgb: true,
            is_interleaved: true,
            size_x: 1,
            size_y: 1,
            size_z: 1,
            size_t: 1,
            size_c: 6,
            image_count: 2,
            ..Default::default()
        };
        let mut ome = OmeMetadata::from_image_metadata(&meta);
        ome.images[0].channels[0].emission_wavelength = Some(520.);
        ome.images[0].channels[1].emission_wavelength = Some(610.);
        let inner = MockReader::new(meta, vec![vec![1, 2, 3], vec![4, 5, 6]]).with_ome(ome);
        let reads = inner.reads.clone();
        let mut r = ChannelSeparator::new(Box::new(inner));
        r.rebuild_meta();
        for p in 0..6 {
            assert_eq!(r.open_bytes_region(p, 0, 0, 1, 1).unwrap(), [p as u8 + 1]);
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
        r.set_series(0).unwrap();
        assert_eq!(r.open_bytes(5).unwrap(), [6]);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);
        let ome = r.ome_metadata().unwrap();
        let emissions: Vec<_> = ome.images[0]
            .channels
            .iter()
            .map(|c| c.emission_wavelength.unwrap())
            .collect();
        assert_eq!(emissions, [520., 520., 520., 610., 610., 610.]);
        assert!(matches!(
            r.compressed_level_info(0, 0).unwrap(),
            crate::CompressedExtractionSupport::NotSupported { .. }
        ));
    }

    #[test]
    fn dimension_swapper_moves_orientation_with_z() {
        let path =
            std::env::temp_dir().join(format!("bf-swap-axis-{}.fake.ini", std::process::id()));
        std::fs::write(&path,"sizeX=3\nsizeY=2\ndimOrder=XYZCT\n[series_0]\nAxisOrientationType_2=anatomical\nAxisOrientationTerm_2=inferior-to-superior\n").unwrap();
        let mut r = DimensionSwapper::new(
            Box::new(crate::formats::bsd::fake::FakeReader::new()),
            DimensionOrder::XYCTZ,
        );
        r.set_id(&path).unwrap();
        let axes = r.axis_orientations();
        assert_eq!(
            axes[4].unwrap().term,
            crate::AnatomicalOrientation::InferiorToSuperior
        );
        assert!(axes[2].is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn swapped_compressed_tiles_and_ome_follow_target_order() {
        let meta = ImageMetadata {
            size_z: 2,
            size_c: 2,
            size_t: 1,
            image_count: 4,
            dimension_order: DimensionOrder::XYZCT,
            ..Default::default()
        };
        let ome = OmeMetadata::from_image_metadata(&meta);
        let inner = MockReader::new(meta, vec![vec![0], vec![1], vec![2], vec![3]]).with_ome(ome);
        let mut r = DimensionSwapper::new(Box::new(inner), DimensionOrder::XYCZT);
        r.rebuild_meta();
        assert_eq!(
            r.ome_metadata().unwrap().images[0]
                .pixels
                .as_ref()
                .unwrap()
                .dimension_order,
            DimensionOrder::XYCZT
        );
        let crate::CompressedExtractionSupport::Supported(info) =
            r.compressed_level_info(1, 0).unwrap()
        else {
            panic!()
        };
        assert_eq!(info.plane_index, 1);
        let tile = r.read_compressed_tile(1, 0, 0, 0, &[]).unwrap();
        assert_eq!(tile.plane_index, 1);
        assert_eq!(tile.bytes, crate::CompressedBytes::Owned(vec![2]));
    }

    #[test]
    fn channel_separator_updates_ome_channel_samples() {
        let mut meta = ImageMetadata::default();
        meta.size_c = 3;
        meta.image_count = 1;
        meta.is_rgb = true;
        meta.is_interleaved = true;

        let mut ome = OmeMetadata::from_image_metadata(&meta);
        ome.images[0].channels[0].name = Some("red".into());
        let inner = Box::new(MockReader::new(meta, vec![vec![1, 2, 3]]).with_ome(ome));
        let mut separator = ChannelSeparator::new(inner);

        separator.rebuild_meta();
        let ome = separator.ome_metadata().expect("OME metadata");

        assert_eq!(separator.metadata().image_count, 3);
        assert_eq!(separator.metadata().dimension_order, DimensionOrder::XYCZT);
        assert_eq!(ome.images[0].channels.len(), 3);
        assert!(ome.images[0]
            .channels
            .iter()
            .all(|ch| ch.samples_per_pixel == 1));
        assert_eq!(ome.images[0].channels[0].name.as_deref(), Some("red"));
    }

    #[test]
    fn channel_separator_splits_rgb_samples_not_effective_channels() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 1;
        meta.size_c = 6;
        meta.size_t = 1;
        meta.image_count = 2;
        meta.is_rgb = true;
        meta.is_interleaved = true;

        let planes = vec![vec![10, 20, 30], vec![40, 50, 60]];
        let inner = Box::new(MockReader::new(meta, planes));
        let mut separator = ChannelSeparator::new(inner);

        separator.rebuild_meta();

        assert!(matches!(
            separator.open_compressed_bytes(0, 0, 0),
            Err(BioFormatsError::UnsupportedFormat(_))
        ));
        assert_eq!(separator.metadata().size_c, 6);
        assert_eq!(separator.metadata().image_count, 6);
        assert_eq!(separator.open_bytes(0).unwrap(), vec![10]);
        assert_eq!(separator.open_bytes(1).unwrap(), vec![20]);
        assert_eq!(separator.open_bytes(2).unwrap(), vec![30]);
        assert_eq!(separator.open_bytes(3).unwrap(), vec![40]);
        assert_eq!(separator.open_bytes(4).unwrap(), vec![50]);
        assert_eq!(separator.open_bytes(5).unwrap(), vec![60]);
    }

    #[test]
    fn channel_separator_maps_original_index_through_zct_coordinates() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 2;
        meta.size_c = 6;
        meta.size_t = 1;
        meta.image_count = 4;
        meta.dimension_order = DimensionOrder::XYZCT;
        meta.is_rgb = true;
        meta.is_interleaved = true;

        let planes = vec![
            vec![10, 11, 12],
            vec![20, 21, 22],
            vec![30, 31, 32],
            vec![40, 41, 42],
        ];
        let inner = Box::new(MockReader::new(meta, planes));
        let mut separator = ChannelSeparator::new(inner);

        separator.rebuild_meta();

        assert_eq!(separator.metadata().image_count, 12);
        assert_eq!(separator.metadata().dimension_order, DimensionOrder::XYCZT);
        assert_eq!(separator.open_bytes(0).unwrap(), vec![10]);
        assert_eq!(separator.open_bytes(1).unwrap(), vec![11]);
        assert_eq!(separator.open_bytes(2).unwrap(), vec![12]);
        assert_eq!(separator.open_bytes(6).unwrap(), vec![20]);
        assert_eq!(separator.open_bytes(7).unwrap(), vec![21]);
        assert_eq!(separator.open_bytes(8).unwrap(), vec![22]);
    }

    #[test]
    fn channel_separator_rebuilds_metadata_after_resolution_change() {
        let mut level0 = ImageMetadata::default();
        level0.size_z = 1;
        level0.size_c = 3;
        level0.size_t = 1;
        level0.image_count = 1;
        level0.is_rgb = true;
        level0.is_interleaved = true;

        let mut level1 = level0.clone();
        level1.size_c = 1;
        level1.is_rgb = false;

        let inner = Box::new(MultiResolutionMockReader::new(
            vec![level0, level1],
            vec![vec![vec![1, 2, 3]], vec![vec![9]]],
        ));
        let mut separator = ChannelSeparator::new(inner);
        separator.rebuild_meta();

        assert_eq!(separator.metadata().image_count, 3);
        assert!(!separator.metadata().is_rgb);

        separator.set_resolution(1).expect("switch resolution");

        assert_eq!(separator.metadata().size_c, 1);
        assert_eq!(separator.metadata().image_count, 1);
        assert!(!separator.metadata().is_rgb);
        assert_eq!(separator.open_bytes(0).unwrap(), vec![9]);
    }

    #[test]
    fn channel_merger_updates_dimension_order_and_ome_samples_like_java() {
        let mut meta = ImageMetadata::default();
        meta.size_z = 2;
        meta.size_c = 3;
        meta.size_t = 1;
        meta.image_count = 6;
        meta.dimension_order = DimensionOrder::XYZCT;
        meta.is_rgb = false;
        meta.is_interleaved = false;

        let ome = OmeMetadata::from_image_metadata(&meta);
        let inner = Box::new(MockReader::new(meta, vec![vec![1]; 6]).with_ome(ome));
        let mut merger = ChannelMerger::new(inner);

        merger.rebuild_meta().expect("merge metadata");
        let ome = merger.ome_metadata().expect("OME metadata");

        assert_eq!(merger.metadata().image_count, 2);
        assert_eq!(merger.metadata().dimension_order, DimensionOrder::XYCZT);
        assert!(merger.metadata().is_rgb);
        assert_eq!(ome.images[0].channels.len(), 1);
        assert_eq!(ome.images[0].channels[0].samples_per_pixel, 3);
    }

    #[test]
    fn channel_merger_rebuilds_metadata_after_resolution_change() {
        let mut level0 = ImageMetadata::default();
        level0.size_z = 1;
        level0.size_c = 3;
        level0.size_t = 1;
        level0.image_count = 3;
        level0.is_rgb = false;

        let mut level1 = ImageMetadata::default();
        level1.size_z = 1;
        level1.size_c = 1;
        level1.size_t = 1;
        level1.image_count = 1;
        level1.is_rgb = false;

        let inner = Box::new(MultiResolutionMockReader::new(
            vec![level0, level1],
            vec![vec![vec![1], vec![2], vec![3]], vec![vec![9]]],
        ));
        let mut merger = ChannelMerger::new(inner);
        merger.rebuild_meta().expect("level 0 metadata");

        assert!(merger.metadata().is_rgb);
        assert_eq!(merger.metadata().image_count, 1);

        merger.set_resolution(1).expect("switch resolution");

        assert!(!merger.metadata().is_rgb);
        assert_eq!(merger.metadata().size_c, 1);
        assert_eq!(merger.metadata().image_count, 1);
        assert_eq!(merger.open_bytes(0).unwrap(), vec![9]);
    }

    #[test]
    fn dimension_swapper_rebuilds_metadata_after_resolution_change() {
        let mut level0 = ImageMetadata::default();
        level0.size_z = 1;
        level0.size_c = 1;
        level0.size_t = 1;
        level0.image_count = 1;
        level0.dimension_order = DimensionOrder::XYCZT;

        let mut level1 = level0.clone();
        level1.size_z = 2;
        level1.image_count = 2;

        let inner = Box::new(MultiResolutionMockReader::new(
            vec![level0, level1],
            vec![vec![vec![1]], vec![vec![2], vec![3]]],
        ));
        let mut swapper = DimensionSwapper::new(inner, DimensionOrder::XYZTC);
        swapper.rebuild_meta();

        assert_eq!(swapper.metadata().size_z, 1);

        swapper.set_resolution(1).expect("switch resolution");

        assert_eq!(swapper.metadata().size_z, 2);
        assert_eq!(swapper.metadata().dimension_order, DimensionOrder::XYZTC);
        assert_eq!(swapper.open_bytes(1).unwrap(), vec![3]);
    }

    #[test]
    fn minmax_calculator_clears_stats_after_resolution_change() {
        let mut level0 = ImageMetadata::default();
        level0.size_x = 2;
        level0.size_y = 1;
        level0.image_count = 1;

        let level1 = level0.clone();
        let inner = Box::new(MultiResolutionMockReader::new(
            vec![level0, level1],
            vec![vec![vec![1, 2]], vec![vec![10, 11]]],
        ));
        let mut calc = MinMaxCalculator::new(inner);

        calc.open_bytes(0).expect("read level 0");
        assert_eq!(calc.channel_min_max(), &[(1.0, 2.0)]);

        calc.set_resolution(1).expect("switch resolution");
        assert!(calc.channel_min_max().is_empty());

        calc.open_bytes(0).expect("read level 1");
        assert_eq!(calc.channel_min_max(), &[(10.0, 11.0)]);

        // Java keeps chanMin/chanMax per core index: returning to level 0
        // restores its statistics instead of discarding them.
        calc.set_resolution(0).expect("switch back");
        assert_eq!(calc.channel_min_max(), &[(1.0, 2.0)]);
    }

    #[test]
    fn channel_filler_updates_ome_channel_count() {
        let mut meta = ImageMetadata::default();
        meta.size_c = 1;
        meta.image_count = 1;
        meta.is_interleaved = true;

        let ome = OmeMetadata::from_image_metadata(&meta);
        let inner = Box::new(MockReader::new(meta, vec![vec![7]]).with_ome(ome));
        let mut filler = ChannelFiller::new(inner).with_channels(3);

        filler.rebuild_meta().expect("filler metadata");
        let ome = filler.ome_metadata().expect("OME metadata");

        assert_eq!(filler.metadata().size_c, 3);
        assert_eq!(ome.images[0].channels.len(), 1);
        assert_eq!(ome.images[0].channels[0].samples_per_pixel, 3);
    }

    #[test]
    fn channel_filler_rebuilds_metadata_after_resolution_change() {
        let mut level0 = ImageMetadata::default();
        level0.size_x = 1;
        level0.size_y = 1;
        level0.size_c = 1;
        level0.image_count = 1;
        level0.is_interleaved = true;

        let mut level1 = level0.clone();
        level1.size_x = 2;

        let inner = Box::new(MultiResolutionMockReader::new(
            vec![level0, level1],
            vec![vec![vec![7]], vec![vec![8, 9]]],
        ));
        let mut filler = ChannelFiller::new(inner).with_channels(3);
        filler.rebuild_meta().expect("level 0 metadata");

        assert_eq!(filler.metadata().size_x, 1);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![7, 0, 0]);

        filler.set_resolution(1).expect("switch resolution");

        assert_eq!(filler.metadata().size_x, 2);
        assert_eq!(filler.metadata().size_c, 3);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![8, 0, 0, 9, 0, 0]);
    }

    #[test]
    fn channel_filler_expands_indexed_lut_like_java() {
        let mut meta = ImageMetadata::default();
        meta.size_x = 2;
        meta.size_y = 1;
        meta.size_c = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        meta.bits_per_pixel = 8;
        meta.is_indexed = true;
        meta.is_interleaved = false;
        // A reader that clears Java's falseColor flag (e.g. GIFReader).
        meta.false_color = false;

        let lut = LookupTable {
            red: vec![10, 20],
            green: vec![30, 40],
            blue: vec![50, 60],
        };
        meta.lookup_table = Some(lut.clone());
        let inner = Box::new(MockReader::new(meta, vec![vec![0, 1]]).with_luts(vec![lut]));
        let mut filler = ChannelFiller::new(inner);

        filler.rebuild_meta().expect("filler metadata");

        assert_eq!(filler.metadata().size_c, 3);
        assert!(filler.metadata().is_rgb);
        assert!(!filler.metadata().is_indexed);
        assert!(filler.metadata().lookup_table.is_none());
        assert!(matches!(
            filler.open_compressed_bytes(0, 0, 0),
            Err(BioFormatsError::UnsupportedFormat(_))
        ));
        assert_eq!(filler.open_bytes(0).unwrap(), vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn channel_filler_narrows_16bit_colormap_for_uint8_like_java() {
        // Oracle: Java ChannelFiller(setFilled=true) on a PIL palette TIFF
        // whose ColorMap holds 16-bit entries (value * 256).
        let mut meta = ImageMetadata::default();
        meta.size_x = 4;
        meta.size_y = 2;
        meta.size_c = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        meta.bits_per_pixel = 8;
        meta.is_indexed = true;
        let lut = LookupTable {
            red: (0..256u16).map(|i| i * 256).collect(),
            green: (0..256u16).map(|i| ((i * 2) % 256) * 256).collect(),
            blue: (0..256u16).map(|i| (255 - i) * 256).collect(),
        };
        meta.lookup_table = Some(lut.clone());
        let pixels = vec![0, 1, 2, 3, 100, 128, 200, 255];
        let inner = Box::new(MockReader::new(meta, vec![pixels]).with_luts(vec![lut]));
        let mut filler = ChannelFiller::new(inner);
        filler.set_filled(true);
        filler.rebuild_meta().expect("filler metadata");
        assert_eq!(
            filler.open_bytes(0).unwrap(),
            vec![
                0, 1, 2, 3, 100, 128, 200, 255, 0, 2, 4, 6, 200, 0, 144, 254, 255, 254, 253, 252,
                155, 127, 55, 0
            ]
        );
    }

    #[test]
    fn channel_filler_reports_filled_index_bit_depth_like_java() {
        let mut meta = ImageMetadata::default();
        meta.size_x = 1;
        meta.size_y = 1;
        meta.size_c = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        meta.bits_per_pixel = 1;
        meta.is_indexed = true;
        meta.false_color = false;

        let lut = LookupTable {
            red: vec![10, 20],
            green: vec![30, 40],
            blue: vec![50, 60],
        };
        meta.lookup_table = Some(lut.clone());
        let inner = Box::new(MockReader::new(meta, vec![vec![1]]).with_luts(vec![lut]));
        let mut filler = ChannelFiller::new(inner);

        filler.rebuild_meta().expect("filler metadata");

        assert_eq!(filler.metadata().bits_per_pixel, 8);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![20, 40, 60]);
    }

    #[test]
    fn channel_filler_leaves_false_color_indexed_data_unexpanded_like_java() {
        let mut meta = ImageMetadata::default();
        meta.size_x = 2;
        meta.size_y = 1;
        meta.size_c = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        meta.bits_per_pixel = 8;
        meta.is_indexed = true;
        assert!(meta.false_color, "CoreMetadata.falseColor defaults to true");

        let lut = LookupTable {
            red: vec![10, 20],
            green: vec![30, 40],
            blue: vec![50, 60],
        };
        meta.lookup_table = Some(lut.clone());
        let inner = Box::new(MockReader::new(meta, vec![vec![0, 1]]).with_luts(vec![lut]));
        let mut filler = ChannelFiller::new(inner);

        filler.rebuild_meta().expect("filler metadata");

        assert_eq!(filler.metadata().size_c, 1);
        assert!(filler.metadata().is_indexed);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![0, 1]);
    }

    #[test]
    fn channel_filler_leaves_default_false_color_indexed_data_unexpanded_like_java() {
        // Java CoreMetadata.falseColor defaults to true, so a plain palette
        // TIFF (TiffReader never clears it) is not expanded by ChannelFiller.
        let mut meta = ImageMetadata::default();
        meta.size_x = 2;
        meta.size_y = 1;
        meta.size_c = 1;
        meta.image_count = 1;
        meta.pixel_type = PixelType::Uint8;
        meta.bits_per_pixel = 8;
        meta.is_indexed = true;
        let lut = LookupTable {
            red: vec![10, 20],
            green: vec![30, 40],
            blue: vec![50, 60],
        };
        meta.lookup_table = Some(lut.clone());
        let inner =
            Box::new(MockReader::new(meta.clone(), vec![vec![0, 1]]).with_luts(vec![lut.clone()]));
        let mut filler = ChannelFiller::new(inner);
        filler.rebuild_meta().expect("filler metadata");
        assert_eq!(filler.metadata().size_c, 1);
        assert!(filler.metadata().is_indexed);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![0, 1]);

        // Java ChannelFiller.setFilled(true) overrides the falseColor default.
        let inner = Box::new(MockReader::new(meta, vec![vec![0, 1]]).with_luts(vec![lut]));
        let mut filler = ChannelFiller::new(inner);
        filler.set_filled(true);
        filler.rebuild_meta().expect("filler metadata");
        assert_eq!(filler.metadata().size_c, 3);
        assert_eq!(filler.open_bytes(0).unwrap(), vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn channel_filler_palette_tiff_and_gif_follow_java_false_color() {
        use crate::formats::raster::gif_reader;
        use crate::tiff::TiffReader;
        let dir = tempfile::tempdir().unwrap();
        // 2x1 palette (PhotometricInterpretation=3) TIFF.
        let tif = dir.path().join("pal.tif");
        let mut d = Vec::new();
        d.extend_from_slice(b"II");
        d.extend_from_slice(&42u16.to_le_bytes());
        d.extend_from_slice(&8u32.to_le_bytes());
        let entries: u16 = 9;
        let ifd_end = 8 + 2 + entries as u32 * 12 + 4;
        let cmap_off = ifd_end;
        let px_off = cmap_off + 3 * 256 * 2;
        d.extend_from_slice(&entries.to_le_bytes());
        let mut entry = |tag: u16, kind: u16, count: u32, value: u32| {
            d.extend_from_slice(&tag.to_le_bytes());
            d.extend_from_slice(&kind.to_le_bytes());
            d.extend_from_slice(&count.to_le_bytes());
            d.extend_from_slice(&value.to_le_bytes());
        };
        entry(256, 3, 1, 2); // ImageWidth
        entry(257, 3, 1, 1); // ImageLength
        entry(258, 3, 1, 8); // BitsPerSample
        entry(259, 3, 1, 1); // Compression
        entry(262, 3, 1, 3); // Photometric = palette
        entry(273, 4, 1, px_off); // StripOffsets
        entry(277, 3, 1, 1); // SamplesPerPixel
        entry(279, 4, 1, 2); // StripByteCounts
        entry(320, 3, 3 * 256, cmap_off); // ColorMap
        d.extend_from_slice(&0u32.to_le_bytes());
        for c in 0..3u16 {
            for i in 0..256u16 {
                d.extend_from_slice(&((i * (c + 1)) % 256 * 256).to_le_bytes());
            }
        }
        d.extend_from_slice(&[1, 2]);
        std::fs::write(&tif, &d).unwrap();

        let mut filler = ChannelFiller::new(Box::new(TiffReader::new()));
        filler.set_id(&tif).unwrap();
        assert!(filler.metadata().is_indexed);
        assert_eq!(filler.metadata().size_c, 1);

        // GIFReader sets falseColor = false, so its palette is expanded.
        let gif = dir.path().join("pal.gif");
        let img = image::RgbImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        });
        img.save(&gif).unwrap();
        let mut filler = ChannelFiller::new(Box::new(gif_reader()));
        filler.set_id(&gif).unwrap();
        assert!(!filler.metadata().is_indexed);
        assert_eq!(filler.metadata().size_c, 3);
    }
}

// ── ChannelFiller ───────────────────────────────────────────────────────────

/// Fills missing channel data when a format reports more channels than it
/// actually provides pixel data for.
///
/// If an image claims `size_c = 3` but each plane only contains data for fewer
/// channels, ChannelFiller pads the output with zeros for the missing channels.
pub struct ChannelFiller {
    inner: Box<dyn FormatReader>,
    fill_to: Option<u32>,
    adjusted_meta: Option<ImageMetadata>,
    lut_channels: Option<u32>,
    /// Java `ChannelFiller.filled`: by default (None) indices are filled iff
    /// the data is not false color.
    filled: Option<bool>,
}

impl ChannelFiller {
    pub fn new(inner: Box<dyn FormatReader>) -> Self {
        ChannelFiller {
            inner,
            fill_to: None,
            adjusted_meta: None,
            lut_channels: None,
            filled: None,
        }
    }

    /// Java `ChannelFiller.setFilled`: toggles whether the indices should be
    /// factored out. Takes effect at the next `set_id`/`set_series`.
    pub fn set_filled(&mut self, filled: bool) {
        self.filled = Some(filled);
    }

    /// Force output to have exactly `n` interleaved channels, zero-padding extras.
    pub fn with_channels(mut self, n: u32) -> Self {
        self.fill_to = Some(n);
        self
    }

    fn rebuild_meta(&mut self) -> Result<()> {
        self.lut_channels = None;
        // Java ChannelFiller.isFilled: indexed, LUT present, and
        // `filled == null ? !reader.isFalseColor() : filled`.
        if self.inner.metadata().is_indexed
            && self
                .filled
                .unwrap_or_else(|| !self.inner.metadata().false_color)
        {
            if let Some(lut) = self.inner.lookup_table(0)? {
                let target_c = lut_component_count(&lut);
                if target_c > 0 {
                    let meta = self.inner.metadata();
                    let mut adjusted = meta.clone();
                    adjusted.size_c = meta.size_c.saturating_mul(target_c);
                    adjusted.is_rgb = target_c > 1;
                    adjusted.is_indexed = false;
                    adjusted.bits_per_pixel = (meta.pixel_type.bytes_per_sample()) as u16 * 8;
                    adjusted.lookup_table = None;
                    self.adjusted_meta = Some(adjusted);
                    self.lut_channels = Some(target_c);
                    return Ok(());
                }
            }
        }
        if let Some(target_c) = self.fill_to {
            let meta = self.inner.metadata();
            if target_c != meta.size_c {
                let mut adjusted = meta.clone();
                adjusted.size_c = target_c;
                adjusted.is_rgb = target_c >= 3;
                self.adjusted_meta = Some(adjusted);
                return Ok(());
            }
        }
        self.adjusted_meta = None;
        Ok(())
    }

    fn fill_data(&self, data: Vec<u8>, target_c: u32) -> Vec<u8> {
        let meta = self.inner.metadata();
        let actual_c = meta.size_c as usize;
        let target = target_c as usize;
        if actual_c >= target {
            return data;
        }
        let bps = meta.pixel_type.bytes_per_sample();
        if bps == 0 || !meta.is_interleaved {
            return data;
        }
        let src_pixel = actual_c * bps;
        let dst_pixel = target * bps;
        let n_pixels = data.len() / src_pixel;
        let mut out = vec![0u8; n_pixels * dst_pixel];
        for i in 0..n_pixels {
            out[i * dst_pixel..i * dst_pixel + src_pixel]
                .copy_from_slice(&data[i * src_pixel..i * src_pixel + src_pixel]);
        }
        out
    }

    fn expand_indexed_data(
        data: Vec<u8>,
        lut: &LookupTable,
        pixel_type: PixelType,
        little_endian: bool,
        interleaved: bool,
    ) -> Vec<u8> {
        let bps = pixel_type.bytes_per_sample().max(1);
        let channels = lut_component_count(lut) as usize;
        if channels == 0 {
            return data;
        }
        let pixels = data.len() / bps;
        let mut out = vec![0u8; pixels * channels * bps];
        for i in 0..pixels {
            let offset = i * bps;
            let index = match pixel_type {
                PixelType::Uint16 | PixelType::Int16 if offset + 1 < data.len() => {
                    let bytes = [data[offset], data[offset + 1]];
                    if little_endian {
                        u16::from_le_bytes(bytes) as usize
                    } else {
                        u16::from_be_bytes(bytes) as usize
                    }
                }
                _ => data[offset] as usize,
            };
            for c in 0..channels {
                let value = lut_value(lut, c, index);
                if interleaved {
                    let dst = (i * channels + c) * bps;
                    write_lut_sample(&mut out[dst..dst + bps], value, bps, little_endian);
                } else {
                    let dst = (c * pixels + i) * bps;
                    write_lut_sample(&mut out[dst..dst + bps], value, bps, little_endian);
                }
            }
        }
        out
    }
}

fn lut_component_count(lut: &LookupTable) -> u32 {
    [&lut.red, &lut.green, &lut.blue]
        .iter()
        .filter(|component| !component.is_empty())
        .count() as u32
}

fn lut_value(lut: &LookupTable, channel: usize, index: usize) -> u16 {
    let table = match channel {
        0 => &lut.red,
        1 => &lut.green,
        _ => &lut.blue,
    };
    table.get(index).copied().unwrap_or(0)
}

fn write_lut_sample(dst: &mut [u8], value: u16, bps: usize, little_endian: bool) {
    if bps == 1 {
        // Java ChannelFiller reads UINT8 data through get8BitLookupTable(),
        // which narrows 16-bit ColorMap entries (> 255) to their high byte.
        dst[0] = if value > 255 {
            (value >> 8) as u8
        } else {
            value as u8
        };
    } else {
        let bytes = if little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        dst[0] = bytes[0];
        dst[1] = bytes[1];
    }
}

impl ChannelFiller {
    fn compressed_source_plane(&self, plane: u32) -> Result<u32> {
        // A stored block cannot represent a transformed channel layout.
        if self.lut_channels.is_some() || self.fill_to.is_some() {
            return Err(BioFormatsError::UnsupportedFormat(
                "ChannelFiller changes the source tile channels".into(),
            ));
        }
        Ok(plane)
    }
}

impl FormatReader for ChannelFiller {
    delegate_reader_methods!();
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }
    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.inner.set_id(path)?;
        self.rebuild_meta()
    }
    fn close(&mut self) -> Result<()> {
        self.adjusted_meta = None;
        self.lut_channels = None;
        self.inner.close()
    }
    fn series_count(&self) -> usize {
        self.inner.series_count()
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        self.inner.set_series(s)?;
        self.rebuild_meta()
    }
    fn series(&self) -> usize {
        self.inner.series()
    }
    fn metadata(&self) -> &ImageMetadata {
        self.adjusted_meta
            .as_ref()
            .unwrap_or_else(|| self.inner.metadata())
    }
    fn open_bytes(&mut self, p: u32) -> Result<Vec<u8>> {
        let data = self.inner.open_bytes(p)?;
        if self.lut_channels.is_some() {
            if let Some(lut) = self.inner.lookup_table(p)? {
                let meta = self.inner.metadata();
                return Ok(Self::expand_indexed_data(
                    data,
                    &lut,
                    meta.pixel_type,
                    meta.is_little_endian,
                    meta.is_interleaved,
                ));
            }
        }
        Ok(if let Some(c) = self.fill_to {
            self.fill_data(data, c)
        } else {
            data
        })
    }
    fn open_bytes_region(&mut self, p: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let data = self.inner.open_bytes_region(p, x, y, w, h)?;
        if self.lut_channels.is_some() {
            if let Some(lut) = self.inner.lookup_table(p)? {
                let meta = self.inner.metadata();
                return Ok(Self::expand_indexed_data(
                    data,
                    &lut,
                    meta.pixel_type,
                    meta.is_little_endian,
                    meta.is_interleaved,
                ));
            }
        }
        Ok(if let Some(c) = self.fill_to {
            self.fill_data(data, c)
        } else {
            data
        })
    }
    fn open_thumb_bytes(&mut self, p: u32) -> Result<Vec<u8>> {
        self.inner.open_thumb_bytes(p)
    }
    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)?;
        self.rebuild_meta()
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        wrapper_ome_metadata(self.inner.as_ref(), self.adjusted_meta.as_ref())
    }
}
