//! Plane cache framework — caches decoded pixel data in memory.
//!
//! Equivalent to Java Bio-Formats' `loci.formats.cache` package.
//! Provides configurable cache capacities for decoded planes, reducing
//! redundant decompression of frequently-accessed planes.

use std::collections::HashMap;
use std::path::Path;

use crate::common::error::Result;
use crate::common::metadata::{ImageMetadata, MetadataOptions};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::reader::FormatReader;

/// Caching strategy that determines which planes to keep in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStrategy {
    /// Keep the N most recently accessed planes (LRU eviction).
    Lru(usize),
    /// Use an LRU cache sized for a rectangular neighbourhood radius.
    ///
    /// This is a capacity preset only; it does not prefetch neighbouring
    /// planes.
    Rectangle(usize),
    /// Use an LRU cache sized for a crosshair-style working set.
    ///
    /// This is a capacity preset only; it does not prefetch planes along the
    /// Z/C/T axes.
    Crosshair,
    /// No caching — always read from the inner reader.
    None,
}

impl Default for CacheStrategy {
    fn default() -> Self {
        CacheStrategy::Lru(64)
    }
}

/// A cached plane reader that wraps a `FormatReader` and caches decoded planes
/// in memory according to a configurable strategy.
pub struct CachedReader {
    inner: Box<dyn FormatReader>,
    #[allow(dead_code)]
    strategy: CacheStrategy,
    /// Cached planes keyed by (series, resolution, plane_index).
    cache: HashMap<(usize, usize, u32), Vec<u8>>,
    /// Access order for LRU eviction: oldest first.
    access_order: Vec<(usize, usize, u32)>,
    max_planes: usize,
}

impl CachedReader {
    pub fn new(inner: Box<dyn FormatReader>, strategy: CacheStrategy) -> Self {
        let max_planes = match strategy {
            CacheStrategy::Lru(n) => n,
            CacheStrategy::Rectangle(r) => r
                .checked_mul(2)
                .and_then(|diameter| diameter.checked_add(1))
                .and_then(|diameter| diameter.checked_mul(diameter))
                .and_then(|area| area.checked_mul(r.saturating_mul(2).saturating_add(1)))
                .unwrap_or(usize::MAX),
            CacheStrategy::Crosshair => 256,
            CacheStrategy::None => 0,
        };
        CachedReader {
            inner,
            strategy,
            cache: HashMap::new(),
            access_order: Vec::new(),
            max_planes,
        }
    }

    /// Number of planes currently cached.
    pub fn cached_count(&self) -> usize {
        self.cache.len()
    }

    /// Clear the cache.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.access_order.clear();
    }

    fn cache_key(&self, plane_index: u32) -> (usize, usize, u32) {
        (self.inner.series(), self.inner.resolution(), plane_index)
    }

    /// Evict least-recently-used planes until inserting one more key without
    /// removing it again leaves the cache at no more than `max_planes` entries.
    ///
    /// `inserting_new` is true when the key about to be stored is not already
    /// present (and so will grow the cache by one). When the key already exists
    /// the insert replaces it in place and must not trigger an eviction.
    fn evict_if_needed(&mut self, inserting_new: bool) {
        // Target occupancy after the pending insert must be <= max_planes.
        // If inserting a new key, leave room for one more entry.
        let reserve = if inserting_new { 1 } else { 0 };
        while self.cache.len() + reserve > self.max_planes && !self.access_order.is_empty() {
            let oldest = self.access_order.remove(0);
            self.cache.remove(&oldest);
        }
    }

    fn store(&mut self, key: (usize, usize, u32), data: Vec<u8>) {
        if self.max_planes == 0 {
            return;
        }
        let inserting_new = !self.cache.contains_key(&key);
        self.evict_if_needed(inserting_new);
        // Move to end of access order (most recent)
        self.access_order.retain(|k| k != &key);
        self.access_order.push(key);
        self.cache.insert(key, data);
    }
}

impl FormatReader for CachedReader {
    fn suffix_necessary(&self) -> bool {
        self.inner.suffix_necessary()
    }
    fn axis_orientations(&self) -> [Option<crate::Orientation>; 5] {
        self.inner.axis_orientations()
    }
    fn is_thumbnail_series(&self) -> bool {
        self.inner.is_thumbnail_series()
    }
    fn has_flattened_resolutions(&self) -> bool {
        self.inner.has_flattened_resolutions()
    }
    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        self.inner.set_flattened_resolutions(flattened)?;
        self.clear_cache();
        Ok(())
    }
    fn lookup_table(&mut self, plane: u32) -> Result<Option<crate::LookupTable>> {
        self.inner.lookup_table(plane)
    }
    fn compressed_level_info(
        &self,
        plane: u32,
        level: u32,
    ) -> Result<crate::CompressedExtractionSupport> {
        self.inner.compressed_level_info(plane, level)
    }
    fn read_compressed_tile(
        &mut self,
        plane: u32,
        level: u32,
        col: u64,
        row: u64,
        modes: &[crate::CompressedTileMode],
    ) -> Result<crate::CompressedTile> {
        self.inner
            .read_compressed_tile(plane, level, col, row, modes)
    }
    fn tile_bounding_box(&self, plane: u32, col: u32, row: u32) -> Result<crate::TileBounds> {
        self.inner.tile_bounding_box(plane, col, row)
    }
    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        self.inner.tile_grid(plane)
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        self.inner.open_compressed_bytes(plane, col, row)
    }
    fn open_compressed_bytes_into(
        &mut self,
        plane: u32,
        col: u32,
        row: u32,
        buf: &mut [u8],
    ) -> Result<Option<usize>> {
        self.inner.open_compressed_bytes_into(plane, col, row, buf)
    }

    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.clear_cache();
        self.inner.set_id(path)
    }

    fn close(&mut self) -> Result<()> {
        self.clear_cache();
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.inner.series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        self.inner.set_series(series)
    }

    fn series(&self) -> usize {
        self.inner.series()
    }
    fn metadata(&self) -> &ImageMetadata {
        self.inner.metadata()
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if self.max_planes == 0 {
            return self.inner.open_bytes(plane_index);
        }
        let key = self.cache_key(plane_index);
        if let Some(data) = self.cache.get(&key) {
            // Move to end of access order
            self.access_order.retain(|k| k != &key);
            self.access_order.push(key);
            return Ok(data.clone());
        }
        let data = self.inner.open_bytes(plane_index)?;
        self.store(key, data.clone());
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
        // A region miss must never trigger a full-plane decode. On a hit,
        // crop the stored bytes directly, including planar multi-sample data.
        let key = self.cache_key(plane_index);
        if let Some(full) = self.cache.get(&key) {
            let m = self.inner.metadata();
            crate::common::region::validate_region("CachedReader", m.size_x, m.size_y, x, y, w, h)?;
            let bps = m.pixel_type.bytes_per_sample();
            let pixels = u64::from(m.size_x) * u64::from(m.size_y);
            let samples = (full.len() / bps) as u64;
            let spp = samples / pixels;
            if spp > 0
                && samples % pixels == 0
                && full.len() % bps == 0
                && (spp == 1 || (m.is_rgb && spp <= u64::from(m.size_c)))
            {
                let planes = if m.is_interleaved { 1 } else { spp as usize };
                let pixel = bps * spp as usize / planes;
                let stride = m.size_x as usize * pixel;
                let row = w as usize * pixel;
                let mut out = Vec::with_capacity(row * h as usize * planes);
                for channel in full.chunks_exact(full.len() / planes) {
                    for dy in y..y + h {
                        let start = dy as usize * stride + x as usize * pixel;
                        out.extend_from_slice(&channel[start..start + row]);
                    }
                }
                self.access_order.retain(|k| k != &key);
                self.access_order.push(key);
                return Ok(out);
            }
        }
        self.inner.open_bytes_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner.open_thumb_bytes(plane_index)
    }

    fn resolution_count(&self) -> usize {
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner.set_resolution(level)
    }
    fn resolution(&self) -> usize {
        self.inner.resolution()
    }
    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.inner.set_metadata_options(options);
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        self.inner.ome_metadata()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::error::BioFormatsError;
    use crate::common::metadata::ImageMetadata;
    use std::path::Path;

    struct EmptyReader;

    impl FormatReader for EmptyReader {
        fn is_this_type_by_name(&self, _path: &Path) -> bool {
            false
        }
        fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
            false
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
        fn set_series(&mut self, _s: usize) -> Result<()> {
            Ok(())
        }
        fn series(&self) -> usize {
            0
        }
        fn metadata(&self) -> &ImageMetadata {
            crate::common::reader::uninitialized_metadata()
        }
        fn open_bytes(&mut self, _plane_index: u32) -> Result<Vec<u8>> {
            Err(BioFormatsError::NotInitialized)
        }
        fn open_bytes_region(
            &mut self,
            _plane_index: u32,
            _x: u32,
            _y: u32,
            _w: u32,
            _h: u32,
        ) -> Result<Vec<u8>> {
            Err(BioFormatsError::NotInitialized)
        }
        fn open_thumb_bytes(&mut self, _plane_index: u32) -> Result<Vec<u8>> {
            Err(BioFormatsError::NotInitialized)
        }
    }

    #[test]
    fn cached_reader_retains_per_channel_palettes_and_pyramid_layout() {
        let mut reader = CachedReader::new(
            Box::new(crate::formats::bsd::fake::FakeReader::new()),
            CacheStrategy::None,
        );
        reader.set_flattened_resolutions(false).unwrap();
        reader
            .set_id(Path::new(
                "cached&sizeC=2&indexed=true&lutLength=2&resolutions=2.fake",
            ))
            .unwrap();
        assert!(!reader.has_flattened_resolutions());
        assert_eq!(reader.resolution_count(), 2);
        assert_ne!(
            reader.lookup_table(0).unwrap().unwrap().red,
            reader.lookup_table(1).unwrap().unwrap().red
        );
        reader.open_bytes(0).unwrap();
        assert_eq!(reader.cached_count(), 0);
    }

    #[test]
    fn cached_crop_uses_actual_samples_and_updates_recency() {
        for interleaved in [false, true] {
            let mut reader = CachedReader::new(
                Box::new(crate::formats::bsd::fake::FakeReader::new()),
                CacheStrategy::Lru(2),
            );
            reader
                .set_id(Path::new(&format!(
                    "crop&sizeX=3&sizeY=2&sizeC=9&rgb=3&interleaved={interleaved}.fake"
                )))
                .unwrap();
            let first = reader.cache_key(0);
            let second = reader.cache_key(1);
            // Deliberately different from FakeReader output to detect a cache miss.
            reader.store(first, (0..18).collect());
            reader.store(second, vec![42; 18]);
            let crop = reader.open_bytes_region(0, 1, 0, 1, 2).unwrap();
            assert_eq!(
                crop,
                if interleaved {
                    vec![3, 4, 5, 12, 13, 14]
                } else {
                    vec![1, 4, 7, 10, 13, 16]
                }
            );
            reader.open_bytes(2).unwrap();
            assert!(reader.cache.contains_key(&first));
            assert!(!reader.cache.contains_key(&second));
            assert!(reader.open_bytes_region(0, 3, 0, 1, 1).is_err());
        }
    }

    #[test]
    fn rectangle_cache_capacity_saturates_instead_of_overflowing() {
        let reader = CachedReader::new(
            Box::new(EmptyReader),
            CacheStrategy::Rectangle(usize::MAX / 2),
        );

        assert_eq!(reader.max_planes, usize::MAX);
    }
}
