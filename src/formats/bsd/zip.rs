//! ZIP container reader.
//!
//! Selected by the `.zip` suffix only, like the Java `ZipReader`. Following it,
//! this wraps an inner auto-detecting `ImageReader` over the archive entries:
//! all entries are extracted to a temporary directory preserving their safe
//! relative paths, the "primary" entry is selected (the first one whose name
//! starts with the archive's base name, else the first entry), and that entry
//! is delegated to the auto-detecting image reader.

use std::collections::HashMap;
use std::io::{ErrorKind, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::common::compressed::{CompressedExtractionSupport, CompressedTile, CompressedTileMode};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{ImageMetadata, LookupTable, MetadataOptions};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::reader::FormatReader;
use crate::registry::ImageReader;

struct ZipEntryInfo {
    index: usize,
    header_start: u64,
}

struct ExtractedDir(PathBuf);

impl ExtractedDir {
    fn create() -> Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "bioformats_zip_{}_{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(BioFormatsError::Io(e)),
            }
        }
    }
}

impl Drop for ExtractedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct ZipReader {
    // Drop the reader before removing its source files, including on Windows.
    inner: Option<ImageReader>,
    extracted_dir: Option<ExtractedDir>,
    flattened: bool,
    metadata_options: Option<MetadataOptions>,
}

impl ZipReader {
    pub fn new() -> Self {
        ZipReader {
            extracted_dir: None,
            inner: None,
            flattened: true,
            metadata_options: None,
        }
    }

    fn inner(&self) -> Result<&ImageReader> {
        self.inner.as_ref().ok_or(BioFormatsError::NotInitialized)
    }

    fn inner_mut(&mut self) -> Result<&mut ImageReader> {
        self.inner.as_mut().ok_or(BioFormatsError::NotInitialized)
    }

    fn safe_entry_path(name: &str) -> Option<PathBuf> {
        let mut rel = PathBuf::new();
        for component in Path::new(name).components() {
            match component {
                std::path::Component::Normal(part) => rel.push(part),
                std::path::Component::CurDir
                | std::path::Component::RootDir
                | std::path::Component::ParentDir => {}
                _ => {}
            }
        }
        (!rel.as_os_str().is_empty()).then_some(rel)
    }

    fn primary_name_matches_base(name: &str, base: &str) -> bool {
        !base.is_empty() && name.starts_with(base)
    }

    fn extract_entry<R: std::io::Read>(
        entry_index: usize,
        entry: &mut zip::read::ZipFile<'_, R>,
        dir: &Path,
        inner_base: &str,
        extracted_by_name: &mut HashMap<String, PathBuf>,
        occupied_paths: &mut HashMap<PathBuf, String>,
        first_entry: &mut Option<String>,
        primary_entry: &mut Option<String>,
    ) -> Result<()> {
        let name = entry
            .name()
            .map_err(|e| BioFormatsError::Format(e.to_string()))?
            .to_string();
        if first_entry.is_none() {
            *first_entry = Some(name.clone());
        }
        if primary_entry.is_none() && Self::primary_name_matches_base(&name, inner_base) {
            *primary_entry = Some(name.clone());
        }
        if entry.is_dir() {
            return Ok(());
        }
        let rel_path = match Self::safe_entry_path(&name) {
            Some(path) => path,
            None => return Ok(()),
        };
        let mut out_path = dir.join(&rel_path);
        let mut candidate = entry_index;
        while occupied_paths
            .get(&out_path)
            .is_some_and(|existing_name| existing_name != &name)
        {
            out_path = dir
                .join(format!("__bioformats_zip_entry_{candidate}"))
                .join(&rel_path);
            candidate += 1;
        }
        occupied_paths
            .entry(out_path.clone())
            .or_insert_with(|| name.clone());
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(BioFormatsError::Io)?;
        }

        let mut output = std::fs::File::create(&out_path)?;
        std::io::copy(entry, &mut output)?;
        extracted_by_name.insert(name, out_path);
        Ok(())
    }
}

impl Default for ZipReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for ZipReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("zip"))
    }

    fn is_this_type_by_bytes(&self, _header: &[u8]) -> bool {
        // Java ZipReader does not override isThisType(RandomAccessInputStream),
        // so only the ".zip" suffix selects it. Claiming every PK header would
        // extract (and possibly hijack) ZIP-based containers of other formats
        // such as SlideBook .sldyz before their own readers get a chance.
        false
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        // Per the Java ZipReader, the preferred ("primary") entry is the first
        // entry whose name starts with the archive's base name (file name minus
        // the ".zip" suffix).
        let inner_base = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| {
                let suffix_start = n.len().saturating_sub(4);
                if n.get(suffix_start..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".zip"))
                {
                    &n[..suffix_start]
                } else {
                    n
                }
            })
            .unwrap_or("")
            .to_string();

        let extracted_dir = ExtractedDir::create()?;
        let dir = &extracted_dir.0;
        let mut extracted_by_name: HashMap<String, PathBuf> = HashMap::new();
        let mut occupied_paths: HashMap<PathBuf, String> = HashMap::new();
        let mut first_entry: Option<String> = None;
        let mut primary_entry: Option<String> = None;

        let file = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
        match zip::ZipArchive::new(file) {
            Ok(mut archive) => {
                let mut entries = Vec::with_capacity(archive.len());
                for i in 0..archive.len() {
                    let entry = archive
                        .by_index_raw(i)
                        .map_err(|e| BioFormatsError::Format(format!("ZIP entry error: {e}")))?;
                    entries.push(ZipEntryInfo {
                        index: i,
                        header_start: entry.header_start(),
                    });
                }
                entries.sort_by_key(|entry| entry.header_start);

                for (entry_index, info) in entries.into_iter().enumerate() {
                    let mut entry = archive
                        .by_index(info.index)
                        .map_err(|e| BioFormatsError::Format(format!("ZIP entry error: {e}")))?;
                    Self::extract_entry(
                        entry_index,
                        &mut entry,
                        dir,
                        &inner_base,
                        &mut extracted_by_name,
                        &mut occupied_paths,
                        &mut first_entry,
                        &mut primary_entry,
                    )?;
                }
            }
            Err(_) => {
                let mut archive = std::fs::File::open(path).map_err(BioFormatsError::Io)?;
                let archive_len = archive.metadata().map_err(BioFormatsError::Io)?.len();
                let mut entry_index = 0usize;

                loop {
                    let entry_start = archive.stream_position().map_err(BioFormatsError::Io)?;
                    let mut entry = match zip::read::read_zipfile_from_stream(&mut archive) {
                        Ok(Some(entry)) => entry,
                        Ok(None) => break,
                        Err(zip::result::ZipError::Io(err))
                            if err.kind() == ErrorKind::UnexpectedEof
                                && first_entry.is_some()
                                && entry_start == archive_len =>
                        {
                            break;
                        }
                        Err(e) => {
                            return Err(BioFormatsError::Format(format!("ZIP entry error: {e}")));
                        }
                    };
                    Self::extract_entry(
                        entry_index,
                        &mut entry,
                        dir,
                        &inner_base,
                        &mut extracted_by_name,
                        &mut occupied_paths,
                        &mut first_entry,
                        &mut primary_entry,
                    )?;
                    entry_index += 1;
                }
            }
        }

        let primary_name = match primary_entry.or(first_entry) {
            Some(primary) => primary,
            None => {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Zip file does not contain any valid files".to_string(),
                ));
            }
        };
        let primary = match extracted_by_name.get(&primary_name).cloned() {
            Some(primary) => primary,
            None => {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Zip primary entry is not a recognized image".to_string(),
                ));
            }
        };

        // A primary entry failure must not fall through to later entries.
        let mut reader = ImageReader::new();
        reader.set_flattened_resolutions(self.flattened)?;
        if let Some(options) = &self.metadata_options {
            reader.set_metadata_options(options.clone());
        }
        reader.set_id(&primary).map_err(|e| {
            BioFormatsError::UnsupportedFormat(format!(
                "Zip primary entry is not a recognized image: {e}"
            ))
        })?;
        self.inner = Some(reader);
        self.extracted_dir = Some(extracted_dir);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let result = self.inner.take().map_or(Ok(()), |mut inner| inner.close());
        self.extracted_dir = None;
        result
    }

    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if self.inner.is_some() {
            return Err(BioFormatsError::Format(
                "Set the resolution layout before set_id".into(),
            ));
        }
        self.flattened = flattened;
        Ok(())
    }

    fn has_flattened_resolutions(&self) -> bool {
        self.flattened
    }

    fn axis_orientations(&self) -> [Option<crate::Orientation>; 5] {
        self.inner
            .as_ref()
            .map(ImageReader::axis_orientations)
            .unwrap_or([None; 5])
    }

    fn series_count(&self) -> usize {
        self.inner().map(|r| r.series_count()).unwrap_or(0)
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        self.inner_mut()?.set_series(series)
    }

    fn series(&self) -> usize {
        self.inner().map(|r| r.series()).unwrap_or(0)
    }

    fn metadata(&self) -> &ImageMetadata {
        self.inner
            .as_ref()
            .map(|inner| inner.metadata())
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner_mut()?.open_bytes(plane_index)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.inner_mut()?.open_bytes_region(plane_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        self.inner_mut()?.open_thumb_bytes(plane_index)
    }

    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        self.inner()?.tile_grid(plane)
    }
    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        self.inner_mut()?.open_compressed_bytes(plane, col, row)
    }
    fn open_compressed_bytes_into(
        &mut self,
        plane: u32,
        col: u32,
        row: u32,
        buf: &mut [u8],
    ) -> Result<Option<usize>> {
        self.inner_mut()?
            .open_compressed_bytes_into(plane, col, row, buf)
    }

    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        self.inner()?.compressed_level_info(plane_index, level)
    }

    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        self.inner_mut()?
            .read_compressed_tile(plane_index, level, col, row, preferred_modes)
    }

    fn resolution_count(&self) -> usize {
        self.inner().map(|r| r.resolution_count()).unwrap_or(1)
    }

    fn set_resolution(&mut self, level: usize) -> Result<()> {
        self.inner_mut()?.set_resolution(level)
    }

    fn resolution(&self) -> usize {
        self.inner().map(|r| r.resolution()).unwrap_or(0)
    }

    fn lookup_table(&mut self, plane_index: u32) -> Result<Option<LookupTable>> {
        self.inner_mut()?.lookup_table(plane_index)
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.metadata_options = Some(options.clone());
        if let Some(inner) = self.inner.as_mut() {
            inner.set_metadata_options(options);
        }
    }

    fn ome_metadata(&self) -> Option<OmeMetadata> {
        self.inner.as_ref().and_then(|inner| inner.ome_metadata())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn zip_reader_is_selected_by_suffix_not_pk_magic() {
        // Java ZipReader has no stream isThisType override: a ZIP-based
        // container with another suffix must not be routed through it.
        let fixture = ExtractedDir::create().unwrap();
        let path = fixture.0.join("container.sldyz");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        archive
            .start_file("inner.fake", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"fake").unwrap();
        archive.finish().unwrap();
        let header = std::fs::read(&path).unwrap();
        let reader = ZipReader::new();
        assert!(!reader.is_this_type_by_bytes(&header));
        assert!(!reader.is_this_type_by_name(&path));
        assert!(reader.is_this_type_by_name(Path::new("archive.ZIP")));
    }

    #[test]
    fn zip_collision_fallback_preserves_the_original_entry() {
        let fixture = ExtractedDir::create().unwrap();
        let path = fixture.0.join("archive.zip");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, data) in [
            ("__bioformats_zip_entry_2/sample.ome", "AQ=="),
            ("../sample.ome", "Ag=="),
            ("sample.ome", "Aw=="),
        ] {
            archive
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            write!(archive, r#"<?xml version="1.0"?><OME><Image><Pixels DimensionOrder="XYZCT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><BinData>{data}</BinData></Pixels></Image></OME>"#).unwrap();
        }
        archive.finish().unwrap();
        let mut reader = ZipReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1]);
    }

    #[test]
    fn zip_reader_retains_layout_and_cleans_extraction_on_drop() {
        let fixture = ExtractedDir::create().unwrap();
        let path = fixture.0.join("pyramid.zip");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        archive
            .start_file(
                "pyramid&resolutions=3.fake",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        archive.write_all(b"fake").unwrap();
        archive.finish().unwrap();
        let mut reader = ZipReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.resolution_count(), 3);
        let dir = reader.extracted_dir.as_ref().unwrap().0.clone();
        assert!(dir.is_dir());
        drop(reader);
        assert!(!dir.exists());
    }
}
