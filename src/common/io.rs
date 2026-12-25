use crate::error::{BioFormatsError, Result};
use std::io::{Read, Seek, SeekFrom};

/// Read exactly `n` bytes at a given file offset.
pub fn read_bytes_at<R: Read + Seek>(r: &mut R, offset: u64, n: usize) -> Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Read a null-terminated ASCII string, up to `max_len` bytes.
pub fn read_cstring(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

pub(crate) use super::random_access_input_stream::{
    input_len, is_compressed_input, logical_path, InputFile,
};

/// Preserve the case pattern of the original extension (e.g. .Ics to
/// .Ids), including on non-UTF-8 paths. Use the same rule for new pairs.
pub(crate) fn companion_path(logical: &std::path::Path, extension: &str) -> std::path::PathBuf {
    let old = logical.extension().unwrap_or_default().as_encoded_bytes();
    let preferred: String = extension
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if old.get(i).is_some_and(u8::is_ascii_uppercase) {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();
    logical.with_extension(preferred)
}

/// Find the companion in the same wrapper first, then try plain and
/// other supported wrappers.
pub(crate) fn find_companion(
    path: &std::path::Path,
    logical: &std::path::Path,
    extension: &str,
) -> Option<std::path::PathBuf> {
    logical.extension()?;
    let mut candidates = vec![companion_path(logical, extension)];
    let mut title = extension.to_owned();
    if let Some(first) = title.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    for ext in [extension.to_owned(), extension.to_ascii_uppercase(), title] {
        let candidate = logical.with_extension(ext);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    let wrapper = if path != logical {
        path.extension()
    } else {
        None
    };
    let alternatives =
        ["gz", "bz2", "GZ", "BZ2", "Gz", "gZ", "Bz2", "bZ2"].map(std::ffi::OsStr::new);
    let suffixes = wrapper
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
        .chain(alternatives.into_iter().map(Some).filter(|&s| s != wrapper));
    for suffix in suffixes {
        for base in &candidates {
            let mut candidate = base.clone();
            if let Some(suffix) = suffix {
                candidate.as_mut_os_string().push(".");
                candidate.as_mut_os_string().push(suffix);
            }
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// For readers that already load a whole payload, decode directly into
/// their destination buffer without staging a second copy.
pub(crate) fn read(path: impl AsRef<std::path::Path>) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    InputFile::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_to_string(path: impl AsRef<std::path::Path>) -> std::io::Result<String> {
    let mut text = String::new();
    InputFile::open(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Peek at the first N bytes of a file without consuming a reader.
pub fn peek_header(path: &std::path::Path, n: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    InputFile::open(path)?
        .take(n as u64)
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// Read a rectangular window of packed pixels. The caller validates the
/// window against the plane and supplies the first byte of its top row.
pub(crate) fn read_raw_rows(
    file: &mut (impl Read + Seek),
    start: u64,
    stride: u64,
    row_bytes: usize,
    out: &mut [u8],
) -> Result<()> {
    debug_assert!(row_bytes > 0 && out.len().is_multiple_of(row_bytes));
    file.seek(SeekFrom::Start(start))?;
    if stride == row_bytes as u64 {
        file.read_exact(out)?;
    } else if stride <= 4096
        && stride > row_bytes as u64
        && row_bytes * 2 >= stride as usize
        && out.len() / row_bytes >= 4
    {
        // A dense crop of short rows otherwise needs a seek and read per
        // row. Batch at most 64 KiB, reading at most twice the output size.
        // The last row may end at EOF without any trailing padding.
        let mut remaining = out.len() / row_bytes;
        stride
            .checked_mul((remaining - 1) as u64)
            .and_then(|n| start.checked_add(n))
            .ok_or_else(|| BioFormatsError::InvalidData("Row offset overflow".into()))?;
        let stride = stride as usize;
        let rows = remaining.min(64 * 1024 / stride);
        let mut buffer = vec![0; rows * stride];
        for batch in out.chunks_mut(rows * row_bytes) {
            let count = batch.len() / row_bytes;
            remaining -= count;
            let gap = if remaining == 0 {
                stride - row_bytes
            } else {
                0
            };
            let data = &mut buffer[..count * stride - gap];
            file.read_exact(data)?;
            for (dst, src) in batch.chunks_exact_mut(row_bytes).zip(data.chunks(stride)) {
                dst.copy_from_slice(&src[..row_bytes]);
            }
        }
    } else {
        for (i, row) in out.chunks_exact_mut(row_bytes).enumerate() {
            if i != 0 {
                let offset = stride
                    .checked_mul(i as u64)
                    .and_then(|n| start.checked_add(n))
                    .ok_or_else(|| BioFormatsError::InvalidData("Row offset overflow".into()))?;
                file.seek(SeekFrom::Start(offset))?;
            }
            file.read_exact(row)?;
        }
    }
    Ok(())
}

/// Read a scalar plane window from a contiguous stack. Callers verify the
/// complete declared stack fits in the file when opening it.
pub(crate) fn read_scalar_region(
    file: &mut (impl Read + Seek),
    format: &str,
    base: u64,
    meta: &crate::common::metadata::ImageMetadata,
    plane: u32,
    (x, y, w, h): (u32, u32, u32, u32),
) -> Result<Vec<u8>> {
    if plane >= meta.image_count {
        return Err(BioFormatsError::PlaneOutOfRange(plane));
    }
    crate::common::region::validate_region(format, meta.size_x, meta.size_y, x, y, w, h)?;
    let bps = meta.pixel_type.bytes_per_sample() as u64;
    let stride = u64::from(meta.size_x) * bps;
    let start = base
        + (u64::from(plane) * u64::from(meta.size_y) + u64::from(y)) * stride
        + u64::from(x) * bps;
    let len = usize::try_from(u64::from(w) * u64::from(h) * bps)
        .map_err(|_| BioFormatsError::Format(format!("{format} region size overflow")))?;
    let mut out = vec![0; len];
    read_raw_rows(file, start, stride, w as usize * bps as usize, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn dense_raw_crops_batch_rows_without_reading_past_last_pixel() {
        struct Input {
            source: Cursor<Vec<u8>>,
            reads: usize,
            bytes: usize,
        }
        impl Read for Input {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let count = self.source.read(buf)?;
                self.reads += 1;
                self.bytes += count;
                Ok(count)
            }
        }
        impl Seek for Input {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.source.seek(pos)
            }
        }
        let height = 20_001;
        let mut input = Input {
            source: Cursor::new([1, 2, 3, 4].repeat(height)),
            reads: 0,
            bytes: 0,
        };
        let mut dense = vec![0; height * 3];
        read_raw_rows(&mut input, 1, 4, 3, &mut dense).unwrap();
        assert_eq!(dense, [2, 3, 4].repeat(height));
        assert_eq!(input.reads, 2);
        assert_eq!(input.bytes, height * 4 - 1);
        input.bytes = 0;
        let mut sparse = [0; 8];
        read_raw_rows(&mut input, 2, 4, 1, &mut sparse).unwrap();
        assert_eq!(sparse, [3; 8]);
        assert_eq!(input.bytes, 8);
        input.source.get_mut().pop();
        assert!(read_raw_rows(&mut input, 1, 4, 3, &mut dense).is_err());
    }
}
