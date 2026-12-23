//! Memoizer — caches parsed reader metadata to disk for fast re-opening.
//!
//! Equivalent to Java Bio-Formats' `Memoizer` class. On the first open of a
//! file, the inner reader parses the file normally and core series metadata is
//! serialized to a `.bfmemo` cache file. On subsequent opens, if the cache is
//! valid (same file size and mtime), that cached core metadata is reused for
//! [`FormatReader::metadata`]. Rich OME metadata is cached when available, so
//! [`FormatReader::ome_metadata`] can also be served from a valid memo file. The
//! wrapped reader is opened lazily only if pixel access, thumbnails, or
//! resolution changes are requested.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{ImageMetadata, MetadataOptions};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::reader::FormatReader;

// Bump the final byte when the cache schema or reader interpretation
// changes. An unversioned memo may contain dimensions from older readers.
const MEMO_HEADER: &[u8; 8] = b"BFMEMO\0\x05";

fn encode_memo(cache: &impl Serialize) -> bincode::Result<Vec<u8>> {
    let mut bytes = MEMO_HEADER.to_vec();
    bincode::serialize_into(&mut bytes, cache)?;
    Ok(bytes)
}

/// Cached state that can be serialized/deserialized.
#[derive(Serialize, Deserialize)]
struct MemoCache<S = Vec<ImageMetadata>, O = Option<OmeMetadata>> {
    /// File size at time of caching.
    file_size: u64,
    /// File modification time (seconds since epoch).
    mtime_secs: u64,
    /// Nanosecond sub-second component of the file modification time.
    #[serde(default)]
    mtime_nanos: u32,
    /// Number of series.
    series_count: usize,
    /// Metadata per series.
    series_metadata: S,
    orientations: Vec<[Option<crate::Orientation>; 5]>,
    /// Rich OME metadata captured from the initialized reader, if available.
    #[serde(default)]
    ome_metadata: O,
}

/// Reader wrapper that caches core series metadata to disk.
///
/// Shared disk memos describe autodetected files with the default metadata
/// options and flattened resolutions. Explicit readers and custom settings
/// retain in-memory metadata across file closes and bypass the shared memo.
///
/// # Usage
/// ```no_run
/// use bioformats::Memoizer;
/// use bioformats::FormatReader;
/// use std::path::Path;
///
/// // Wrap the auto-detecting reader with memoization
/// let mut reader = Memoizer::open(Path::new("large_file.nd2")).unwrap();
/// let meta = reader.metadata();
/// ```
pub struct Memoizer {
    inner: Box<dyn FormatReader>,
    file_path: Option<PathBuf>,
    inner_opened: bool,
    auto_detect: bool,
    // Grid queries take &self and may precede the first pixel read on a memo
    // hit. Hand this initialized reader to the next mutable operation.
    lazy_tiles: Option<OnceLock<Box<dyn FormatReader>>>,
    /// Cached metadata for all series (loaded from cache or from inner reader).
    cached_meta: Vec<ImageMetadata>,
    orientations: Vec<[Option<crate::Orientation>; 5]>,
    cached_ome_metadata: Option<OmeMetadata>,
    empty_meta: ImageMetadata,
    metadata_options: MetadataOptions,
    current_series: usize,
    saved_level: Option<(usize, Box<ImageMetadata>)>,
}

impl Memoizer {
    /// Create a memoizer wrapping a specific reader.
    pub fn new(inner: Box<dyn FormatReader>) -> Self {
        Memoizer {
            inner,
            file_path: None,
            inner_opened: false,
            auto_detect: false,
            lazy_tiles: None,
            cached_meta: Vec::new(),
            orientations: Vec::new(),
            cached_ome_metadata: None,
            empty_meta: ImageMetadata::default(),
            metadata_options: MetadataOptions::default(),
            current_series: 0,
            saved_level: None,
        }
    }

    /// Convenience: open a file with auto-detection and memoization.
    pub fn open(path: &Path) -> Result<Self> {
        let cache = Self::try_load_cache(path);
        let r = if cache.is_some() {
            crate::registry::detect_reader_without_set_id(path)?
        } else {
            crate::registry::open_reader(path)?
        };
        let mut memo = Memoizer::new(r);
        memo.auto_detect = true;
        memo.file_path = Some(path.to_path_buf());
        if let Some(cache) = cache {
            memo.lazy_tiles = Some(OnceLock::new());
            memo.cached_meta = cache.series_metadata;
            memo.orientations = cache.orientations;
            memo.cached_ome_metadata = cache.ome_metadata;
            memo.current_series = 0;
        } else {
            memo.inner_opened = true;
            memo.initialize_opened_reader(path)?;
        }
        Ok(memo)
    }

    fn cache_path(file_path: &Path) -> PathBuf {
        let mut p = file_path.to_path_buf();
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        p.set_file_name(format!(".{}.bfmemo", name));
        p
    }

    fn file_stamp(path: &Path) -> Option<(u64, u64, u32)> {
        let md = std::fs::metadata(path).ok()?;
        let size = md.len();
        let mtime = md
            .modified()
            .ok()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?;
        Some((size, mtime.as_secs(), mtime.subsec_nanos()))
    }

    fn cache_shape_is_valid(cache: &MemoCache) -> bool {
        cache.series_count == cache.orientations.len()
            && cache.series_count == cache.series_metadata.len()
            && !cache.series_metadata.is_empty()
    }

    fn cache_matches_stamp(cache: &MemoCache, stamp: (u64, u64, u32)) -> bool {
        let (size, mtime_secs, mtime_nanos) = stamp;
        cache.file_size == size
            && cache.mtime_secs == mtime_secs
            && cache.mtime_nanos == mtime_nanos
    }

    fn cache_from_reader(&mut self) -> Result<()> {
        let sc = self.inner.series_count();
        let mut series_metadata = Vec::with_capacity(sc);
        let mut orientations = Vec::with_capacity(sc);
        for s in 0..sc {
            self.inner.set_series(s)?;
            series_metadata.push(self.inner.metadata().clone());
            orientations.push(self.inner.axis_orientations());
        }
        if sc > 0 {
            self.inner.set_series(0)?;
        }
        self.cached_meta = series_metadata;
        self.orientations = orientations;
        self.cached_ome_metadata = self.inner.ome_metadata();
        self.current_series = 0;
        Ok(())
    }

    /// Release pixel streams without invalidating the cached metadata.
    pub fn close_file(&mut self) -> Result<()> {
        self.lazy_tiles = None;
        if self.inner_opened {
            let level = self.inner.resolution();
            let saved = (level != 0).then(|| (level, Box::new(self.inner.metadata().clone())));
            self.inner.close()?;
            self.saved_level = saved;
            self.inner_opened = false;
        }
        Ok(())
    }

    pub fn reopen_file(&mut self) -> Result<()> {
        self.close_file()?;
        self.ensure_inner_opened()
    }

    fn open_detected(&self, path: &Path) -> Result<Box<dyn FormatReader>> {
        let options = crate::registry::ImageReaderOptions::new()
            .flattened_resolutions(self.has_flattened_resolutions());
        crate::registry::open_reader_with_options_and_metadata(
            path,
            options,
            Some(&self.metadata_options),
        )
    }

    fn ensure_inner_opened(&mut self) -> Result<()> {
        if self.inner_opened {
            return Ok(());
        }
        let path = self
            .file_path
            .clone()
            .ok_or(BioFormatsError::NotInitialized)?;
        if let Some(reader) = self.lazy_tiles.take().and_then(OnceLock::into_inner) {
            self.inner = reader;
        } else if let Err(first_err) = self.inner.set_id(&path) {
            if !self.auto_detect {
                return Err(first_err);
            }
            self.inner = self.open_detected(&path).map_err(|_| first_err)?;
        }
        if self.inner.series_count() != self.cached_meta.len() {
            self.cache_from_reader()?;
            self.save_cache();
        } else if self.current_series < self.cached_meta.len() {
            self.inner.set_series(self.current_series)?;
            let level = self.resolution();
            if level != self.inner.resolution() {
                self.inner.set_resolution(level)?;
            }
        }
        self.saved_level = None;
        self.inner_opened = true;
        Ok(())
    }

    fn try_load_cache(file_path: &Path) -> Option<MemoCache> {
        let cache_path = Self::cache_path(file_path);
        let data = std::fs::read(&cache_path).ok()?;
        // Old and damaged files are replaced only after a successful parse.
        let payload = data.strip_prefix(MEMO_HEADER)?;
        let cache: MemoCache = bincode::deserialize(payload).ok()?;
        if !Self::cache_shape_is_valid(&cache) {
            return None;
        }
        // Validate against current file
        if Self::cache_matches_stamp(&cache, Self::file_stamp(file_path)?) {
            Some(cache)
        } else {
            None
        }
    }

    // A caller-supplied reader may remap planes, channels or metadata in ways
    // the shared, autodetected memo cannot represent.
    fn uses_shared_cache(&self) -> bool {
        let defaults = MetadataOptions::default();
        self.auto_detect
            && self.inner.has_flattened_resolutions()
            && self.metadata_options.level == defaults.level
            && self.metadata_options.original_metadata == defaults.original_metadata
    }

    fn save_cache(&self) {
        // The shared memo file describes the default, flattened series layout.
        if !self.uses_shared_cache() {
            return;
        }
        let Some(file_path) = &self.file_path else {
            return;
        };
        let Some((size, mtime_secs, mtime_nanos)) = Self::file_stamp(file_path) else {
            return;
        };
        let cache = MemoCache {
            file_size: size,
            mtime_secs,
            mtime_nanos,
            series_count: self.cached_meta.len(),
            series_metadata: &self.cached_meta,
            orientations: self.orientations.clone(),
            ome_metadata: &self.cached_ome_metadata,
        };
        if let Ok(data) = encode_memo(&cache) {
            let _ = std::fs::write(Self::cache_path(file_path), data);
        }
    }

    fn initialize_opened_reader(&mut self, path: &Path) -> Result<()> {
        self.saved_level = None;
        self.file_path = Some(path.to_path_buf());

        self.cache_from_reader()?;
        self.save_cache();
        Ok(())
    }

    fn tile_reader(&self) -> Result<&dyn FormatReader> {
        if self.inner_opened {
            return Ok(self.inner.as_ref());
        }
        let lazy = self
            .lazy_tiles
            .as_ref()
            .ok_or(BioFormatsError::NotInitialized)?;
        if let Some(reader) = lazy.get() {
            return Ok(reader.as_ref());
        }
        let path = self
            .file_path
            .as_deref()
            .ok_or(BioFormatsError::NotInitialized)?;
        let mut reader = self.open_detected(path)?;
        reader.set_series(self.current_series)?;
        Ok(lazy.get_or_init(|| reader).as_ref())
    }
}

impl FormatReader for Memoizer {
    fn axis_orientations(&self) -> [Option<crate::Orientation>; 5] {
        if self.inner_opened {
            return self.inner.axis_orientations();
        }
        self.orientations
            .get(self.current_series)
            .copied()
            .unwrap_or([None; 5])
    }
    fn suffix_necessary(&self) -> bool {
        self.inner.suffix_necessary()
    }
    fn lookup_table(&mut self, plane: u32) -> Result<Option<crate::LookupTable>> {
        self.ensure_inner_opened()?;
        self.inner.lookup_table(plane)
    }
    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        self.tile_reader()?.tile_grid(plane)
    }
    fn compressed_level_info(
        &self,
        plane: u32,
        level: u32,
    ) -> Result<crate::CompressedExtractionSupport> {
        self.tile_reader()?.compressed_level_info(plane, level)
    }
    fn read_compressed_tile(
        &mut self,
        plane: u32,
        level: u32,
        col: u64,
        row: u64,
        modes: &[crate::CompressedTileMode],
    ) -> Result<crate::CompressedTile> {
        self.ensure_inner_opened()?;
        self.inner
            .read_compressed_tile(plane, level, col, row, modes)
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        self.ensure_inner_opened()?;
        self.inner.open_compressed_bytes(plane, col, row)
    }
    fn open_compressed_bytes_into(
        &mut self,
        plane: u32,
        col: u32,
        row: u32,
        buf: &mut [u8],
    ) -> Result<Option<usize>> {
        self.ensure_inner_opened()?;
        self.inner.open_compressed_bytes_into(plane, col, row, buf)
    }

    fn is_this_type_by_name(&self, path: &Path) -> bool {
        self.inner.is_this_type_by_name(path)
    }
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        self.inner.is_this_type_by_bytes(header)
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        if self.file_path.is_some() {
            self.close()?;
        }

        // Try loading from cache
        if let Some(cache) = self
            .uses_shared_cache()
            .then(|| Self::try_load_cache(path))
            .flatten()
        {
            self.inner = crate::registry::detect_reader_without_set_id(path)?;
            self.inner
                .set_metadata_options(self.metadata_options.clone());
            self.file_path = Some(path.to_path_buf());
            self.lazy_tiles = Some(OnceLock::new());
            self.inner_opened = false;
            self.cached_meta = cache.series_metadata;
            self.orientations = cache.orientations;
            self.cached_ome_metadata = cache.ome_metadata;
            self.current_series = 0;
            return Ok(());
        }

        // No valid cache — parse normally
        if self.auto_detect {
            self.inner = self.open_detected(path)?;
        } else {
            self.inner.set_id(path)?;
        }
        self.inner_opened = true;
        self.initialize_opened_reader(path)
    }

    fn close(&mut self) -> Result<()> {
        self.lazy_tiles = None;
        self.cached_meta.clear();
        self.orientations.clear();
        self.cached_ome_metadata = None;
        self.saved_level = None;
        self.current_series = 0;
        self.file_path = None;
        self.inner_opened = false;
        self.inner.close()
    }

    fn series_count(&self) -> usize {
        self.cached_meta.len()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        if series >= self.cached_meta.len() {
            return Err(BioFormatsError::SeriesOutOfRange(series));
        }
        if let Some(reader) = self.lazy_tiles.as_mut().and_then(OnceLock::get_mut) {
            reader.set_series(series)?;
        } else if self.inner_opened {
            self.inner.set_series(series)?;
        }
        self.saved_level = None;
        self.current_series = series;
        Ok(())
    }

    fn series(&self) -> usize {
        self.current_series
    }

    fn metadata(&self) -> &ImageMetadata {
        if self.inner_opened {
            return self.inner.metadata();
        }
        if let Some((_, meta)) = &self.saved_level {
            return meta;
        }
        self.cached_meta
            .get(self.current_series)
            .unwrap_or(&self.empty_meta)
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.ensure_inner_opened()?;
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
        self.ensure_inner_opened()?;
        self.inner.open_bytes_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.ensure_inner_opened()?;
        self.inner.open_thumb_bytes(plane_index)
    }

    fn has_flattened_resolutions(&self) -> bool {
        self.inner.has_flattened_resolutions()
    }

    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if self.file_path.is_some() {
            return Err(BioFormatsError::Format(
                "Set the resolution layout before set_id".into(),
            ));
        }
        self.inner.set_flattened_resolutions(flattened)
    }

    fn resolution_count(&self) -> usize {
        if !self.inner_opened {
            return self.metadata().resolution_count.max(1) as usize;
        }
        self.inner.resolution_count()
    }
    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.ensure_inner_opened()?;
        self.inner.set_resolution(level)
    }
    fn resolution(&self) -> usize {
        if !self.inner_opened {
            return self.saved_level.as_ref().map_or(0, |(level, _)| *level);
        }
        self.inner.resolution()
    }
    fn set_metadata_options(&mut self, options: MetadataOptions) {
        if let Some(reader) = self.lazy_tiles.as_mut().and_then(OnceLock::get_mut) {
            reader.set_metadata_options(options.clone());
        }
        self.metadata_options = options.clone();
        self.inner.set_metadata_options(options);
    }
    fn ome_metadata(&self) -> Option<OmeMetadata> {
        if !self.inner_opened {
            return self
                .cached_ome_metadata
                .clone()
                .or_else(|| Some(OmeMetadata::from_image_metadata(self.metadata())));
        }
        self.inner
            .ome_metadata()
            .or_else(|| self.cached_ome_metadata.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{encode_memo, MemoCache, Memoizer, MEMO_HEADER};
    use crate::common::error::{BioFormatsError, Result};
    use crate::common::metadata::{DimensionOrder, ImageMetadata};
    use crate::common::pixel_type::PixelType;
    use crate::common::reader::FormatReader;
    use crate::writer_registry::ImageWriter;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("bioformats_memoizer_{nanos}_{name}"))
    }

    #[cfg(feature = "gpl")]
    fn write_minimal_sbig(path: &Path) {
        let mut bytes = vec![0u8; 2048];
        bytes[..21].copy_from_slice(b"ST-7 Compressed Image");
        let header = b"\nWidth = 1\nHeight = 1\nEnd\n";
        bytes[21..21 + header.len()].copy_from_slice(header);
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&23u16.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    struct FailingSeriesReader {
        meta: ImageMetadata,
    }

    impl FormatReader for FailingSeriesReader {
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
            2
        }
        fn set_series(&mut self, series: usize) -> Result<()> {
            if series == 1 {
                Err(BioFormatsError::SeriesOutOfRange(series))
            } else {
                Ok(())
            }
        }
        fn series(&self) -> usize {
            0
        }
        fn metadata(&self) -> &ImageMetadata {
            &self.meta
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
    fn cache_refresh_failure_keeps_existing_metadata() {
        let mut existing_meta = ImageMetadata::default();
        existing_meta.size_x = 77;
        let mut replacement_meta = ImageMetadata::default();
        replacement_meta.size_x = 88;

        let mut memo = Memoizer::new(Box::new(FailingSeriesReader {
            meta: replacement_meta,
        }));
        memo.cached_meta = vec![existing_meta];

        let err = memo.cache_from_reader().unwrap_err();
        assert!(
            err.to_string().contains("Series index 1 out of range"),
            "unexpected error: {err}"
        );
        assert_eq!(memo.cached_meta.len(), 1);
        assert_eq!(memo.cached_meta[0].size_x, 77);
    }

    #[test]
    fn open_uses_image_reader_extension_fallback_after_magic_set_id_error() {
        let path = temp_path("magic_png_but_fake.fake");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nnot enough png data").unwrap();

        let reader = Memoizer::open(&path).expect("fake extension fallback failed");

        assert_eq!(reader.metadata().size_x, 512);
        assert_eq!(reader.metadata().size_y, 512);
        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn shared_memo_preserves_explicit_channel_separator_and_nondefault_options() {
        let path = temp_path("wrapped&sizeC=3&rgb=3.fake");
        std::fs::write(&path, b"fake").unwrap();
        let mut plain = Memoizer::open(&path).unwrap();
        assert!(plain.metadata().is_rgb);
        let separator = crate::wrappers::ChannelSeparator::new(Box::new(
            crate::formats::bsd::fake::FakeReader::new(),
        ));
        let mut wrapped = Memoizer::new(Box::new(separator));
        wrapped.set_id(&path).unwrap();
        assert!(!wrapped.metadata().is_rgb);
        assert_eq!(wrapped.metadata().image_count, 3);
        assert!(wrapped.tile_grid(0).is_err());
        wrapped.close_file().unwrap();
        assert_eq!(wrapped.open_bytes(2).unwrap().len(), 512 * 512);
        plain.close().unwrap();
        plain.set_metadata_options(crate::MetadataOptions {
            level: crate::MetadataLevel::Minimal,
            ..Default::default()
        });
        plain.set_id(&path).unwrap();
        assert!(plain.inner_opened);
        assert!(Memoizer::open(&path).unwrap().metadata().is_rgb);
        std::fs::remove_file(Memoizer::cache_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn memo_hit_delegates_per_channel_palettes() {
        let path = temp_path("indexed&sizeC=2&indexed=true&lutLength=2.fake");
        std::fs::write(&path, b"fake").unwrap();
        let _ = Memoizer::open(&path).unwrap();
        let mut reader = Memoizer::open(&path).unwrap();
        assert!(!reader.inner_opened);
        assert_ne!(
            reader.lookup_table(0).unwrap().unwrap().red,
            reader.lookup_table(1).unwrap().unwrap().red
        );
        std::fs::remove_file(Memoizer::cache_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn memo_hit_can_query_tiles_before_reading_pixels() {
        let path = temp_path("grid&tileRows=4&series=2.fake");
        std::fs::write(&path, b"fake").unwrap();
        let first = Memoizer::open(&path).unwrap();
        let mut hit = Memoizer::open(&path).unwrap();
        assert_eq!(hit.tile_grid(0).unwrap(), first.tile_grid(0).unwrap());
        hit.set_series(1).unwrap();
        let tile = hit.open_compressed_bytes(0, 0, 0).unwrap().unwrap();
        assert_eq!(tile, hit.open_bytes_region(0, 0, 0, 512, 128).unwrap());
        hit.close_file().unwrap();
        assert!(hit.tile_grid(0).is_err());
        hit.reopen_file().unwrap();
        assert_eq!(hit.tile_grid(0).unwrap().rows, 4);
        std::fs::remove_file(Memoizer::cache_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn memoized_pyramid_preserves_level_geometry_and_isolates_layouts() {
        let path = temp_path("pyramid&sizeX=64&sizeY=32&resolutions=3.fake");
        std::fs::write(&path, b"fake").unwrap();
        let flat = Memoizer::open(&path).unwrap();
        assert_eq!(flat.series_count(), 3);
        let mut reader = Memoizer::new(Box::new(crate::formats::bsd::fake::FakeReader::new()));
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 3);
        reader.set_resolution(2).unwrap();
        let pixels = reader.open_bytes(0).unwrap();
        assert_eq!(pixels.len(), 16 * 8);
        for closed in [false, true, false] {
            if closed {
                reader.close_file().unwrap();
            } else if !reader.inner_opened {
                reader.reopen_file().unwrap();
            }
            assert_eq!(reader.resolution(), 2);
            assert_eq!(
                (reader.metadata().size_x, reader.metadata().size_y),
                (16, 8)
            );
        }
        assert_eq!(reader.open_bytes(0).unwrap(), pixels);
        reader.set_resolution(0).unwrap();
        assert_eq!(reader.metadata().size_x, 64);
        assert_eq!(Memoizer::open(&path).unwrap().series_count(), 3);
        std::fs::remove_file(Memoizer::cache_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_only_close_reopens_with_metadata_and_selection() {
        let path = temp_path("reopen&series=2.fake");
        std::fs::write(&path, b"fake").unwrap();
        let mut reader = crate::ImageReader::open(&path).unwrap();
        reader.set_series(1).unwrap();
        let pixels = reader.open_bytes(0).unwrap();
        reader.close_file().unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.series(), 1);
        assert_eq!(reader.metadata().size_x, 512);
        assert!(reader.open_bytes(0).is_err());
        reader.reopen_file().unwrap();
        assert_eq!(reader.series(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), pixels);
        reader.close().unwrap();
        assert!(reader.reopen_file().is_err());

        for _ in 0..2 {
            let mut memo = Memoizer::open(&path).unwrap();
            memo.set_series(1).unwrap();
            assert_eq!(memo.open_bytes(0).unwrap(), pixels);
            memo.close_file().unwrap();
            assert_eq!(memo.series(), 1);
            assert_eq!(memo.metadata().size_x, 512);
            memo.reopen_file().unwrap();
            assert_eq!(memo.open_bytes(0).unwrap(), pixels);
            memo.close().unwrap();
            assert!(memo.reopen_file().is_err());
        }
        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn memo_preserves_orientations_without_opening_pixels() {
        let path = temp_path("axis.fake.ini");
        std::fs::write(&path,"sizeX=2\nsizeY=2\n[series_0]\nAxisOrientationType_0=anatomical\nAxisOrientationTerm_0=left-to-right\n").unwrap();
        let mut reader = Memoizer::open(&path).unwrap();
        let axes = reader.axis_orientations();
        assert!(axes[0].is_some());
        reader.close_file().unwrap();
        assert_eq!(reader.axis_orientations(), axes);
        let cached = Memoizer::open(&path).unwrap();
        assert_eq!(cached.axis_orientations(), axes);
        assert!(!cached.inner_opened);
        std::fs::remove_file(Memoizer::cache_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn open_uses_valid_cache_metadata() {
        let path = temp_path("cached.fake");
        std::fs::write(&path, b"fake").unwrap();

        let first = Memoizer::open(&path).expect("initial fake open failed");
        assert_eq!(first.metadata().size_x, 512);

        let (file_size, mtime_secs, mtime_nanos) = Memoizer::file_stamp(&path).unwrap();
        let mut cached_meta = first.metadata().clone();
        cached_meta.size_x = 123;
        let cache: MemoCache = MemoCache {
            orientations: vec![[None; 5]],
            file_size,
            mtime_secs,
            mtime_nanos,
            series_count: 1,
            series_metadata: vec![cached_meta],
            ome_metadata: None,
        };
        std::fs::write(Memoizer::cache_path(&path), encode_memo(&cache).unwrap()).unwrap();

        let second = Memoizer::open(&path).expect("cached fake open failed");
        assert_eq!(second.metadata().size_x, 123);

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cache_hit_uses_extension_fallback_without_upfront_set_id() {
        let path = temp_path("cached_magic_png_but_fake.fake");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nnot enough png data").unwrap();

        let first = Memoizer::open(&path).expect("initial fake open failed");
        let (file_size, mtime_secs, mtime_nanos) = Memoizer::file_stamp(&path).unwrap();
        let mut cached_meta = first.metadata().clone();
        cached_meta.size_x = 321;
        let cache: MemoCache = MemoCache {
            orientations: vec![[None; 5]],
            file_size,
            mtime_secs,
            mtime_nanos,
            series_count: 1,
            series_metadata: vec![cached_meta],
            ome_metadata: None,
        };
        std::fs::write(Memoizer::cache_path(&path), encode_memo(&cache).unwrap()).unwrap();

        let mut second = Memoizer::open(&path).expect("cached extension fallback failed");
        assert_eq!(second.metadata().size_x, 321);
        assert_eq!(
            second.open_bytes(0).expect("lazy fake open failed").len(),
            512 * 512
        );

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cache_hit_preserves_magic_reader_when_magic_set_id_succeeds() {
        let path = temp_path("cached_valid_tiff_but_fake.fake");
        let tiff_path = path.with_extension("tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 1,
            dimension_order: DimensionOrder::XYZCT,
            ..Default::default()
        };
        ImageWriter::save(&tiff_path, &meta, &[vec![7]]).unwrap();
        std::fs::rename(&tiff_path, &path).unwrap();

        let first = Memoizer::open(&path).expect("initial TIFF open failed");
        assert_eq!(first.metadata().size_x, 1);
        assert_eq!(first.metadata().size_y, 1);

        let second = Memoizer::open(&path).expect("cached TIFF open failed");
        assert_eq!(second.metadata().size_x, 1);
        assert_eq!(second.metadata().size_y, 1);

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(tiff_path);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(feature = "gpl")]
    #[test]
    fn cache_hit_preserves_extensionless_sbig_detection() {
        let path = temp_path("cached_sbig_no_suffix");
        write_minimal_sbig(&path);

        let first = Memoizer::open(&path).expect("initial SBIG open failed");
        assert_eq!(first.metadata().size_x, 1);

        let mut second = Memoizer::open(&path).expect("cached SBIG open failed");
        assert_eq!(second.metadata().size_y, 1);
        assert_eq!(second.open_bytes(0).unwrap(), vec![23, 0]);

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn cache_hit_preserves_rich_ome_metadata_without_reopen() {
        let path = temp_path("rich.ome");
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYZCT" Type="uint8" PhysicalSizeX="0.25" PhysicalSizeXUnit="µm" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><Channel ID="Channel:0:0" Name="DAPI" SamplesPerPixel="1"/><BinData BigEndian="false">Kg==</BinData></Pixels></Image></OME>"#;
        std::fs::write(&path, xml).unwrap();

        let first = Memoizer::open(&path).expect("initial OME open failed");
        let first_ome = first.ome_metadata().expect("initial rich OME missing");
        assert_eq!(first_ome.images[0].physical_size_x, Some(0.25));
        assert_eq!(
            first_ome.images[0].channels[0].name.as_deref(),
            Some("DAPI")
        );

        let second = Memoizer::open(&path).expect("cached OME open failed");
        let cached_ome = second.ome_metadata().expect("cached rich OME missing");

        assert_eq!(cached_ome.images[0].physical_size_x, Some(0.25));
        assert_eq!(
            cached_ome.images[0].channels[0].name.as_deref(),
            Some("DAPI")
        );

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn open_rejects_cache_with_mismatched_series_count() {
        let path = temp_path("bad_shape.fake");
        std::fs::write(&path, b"fake").unwrap();

        let first = Memoizer::open(&path).expect("initial fake open failed");
        let (file_size, mtime_secs, mtime_nanos) = Memoizer::file_stamp(&path).unwrap();
        let mut cached_meta = first.metadata().clone();
        cached_meta.size_x = 999;
        let cache: MemoCache = MemoCache {
            orientations: vec![[None; 5]],
            file_size,
            mtime_secs,
            mtime_nanos,
            series_count: 2,
            series_metadata: vec![cached_meta],
            ome_metadata: None,
        };
        std::fs::write(Memoizer::cache_path(&path), encode_memo(&cache).unwrap()).unwrap();

        let second = Memoizer::open(&path).expect("bad-shape cache should be ignored");
        assert_eq!(second.metadata().size_x, 512);

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn obsolete_memos_are_reparsed_even_when_the_file_stamp_matches() {
        let path = temp_path("old_memo.fake");
        std::fs::write(&path, b"fake").unwrap();
        let cache_path = Memoizer::cache_path(&path);
        let (file_size, mtime_secs, mtime_nanos) = Memoizer::file_stamp(&path).unwrap();
        let old: MemoCache = MemoCache {
            orientations: vec![[None; 5]],
            file_size,
            mtime_secs,
            mtime_nanos,
            series_count: 1,
            series_metadata: vec![ImageMetadata {
                size_x: 123,
                ..Default::default()
            }],
            ome_metadata: None,
        };
        let mut future = encode_memo(&old).unwrap();
        future[MEMO_HEADER.len() - 1] += 1;
        for data in [bincode::serialize(&old).unwrap(), future] {
            std::fs::write(&cache_path, data).unwrap();
            assert_eq!(Memoizer::open(&path).unwrap().metadata().size_x, 512);
            assert!(std::fs::read(&cache_path).unwrap().starts_with(MEMO_HEADER));
        }
        std::fs::remove_file(cache_path).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn corrupt_cache_is_regenerated() {
        let path = temp_path("corrupt_cache.fake");
        std::fs::write(&path, b"fake").unwrap();
        let cache_path = Memoizer::cache_path(&path);
        std::fs::write(&cache_path, b"not a bincode memo").unwrap();

        let reader = Memoizer::open(&path).expect("corrupt cache should fall back");

        assert_eq!(reader.metadata().size_x, 512);
        let regenerated = std::fs::read(&cache_path).expect("cache should be regenerated");
        assert_ne!(regenerated, b"not a bincode memo");

        let _ = std::fs::remove_file(cache_path);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn metadata_after_close_returns_empty_fallback() {
        let path = temp_path("close.fake");
        std::fs::write(&path, b"fake").unwrap();

        let mut reader = Memoizer::open(&path).expect("fake open failed");
        reader.close().unwrap();

        assert_eq!(reader.series_count(), 0);
        assert_eq!(reader.metadata().size_x, 0);

        let _ = std::fs::remove_file(Memoizer::cache_path(&path));
        let _ = std::fs::remove_file(path);
    }
}
