//! Adapter for ome-common `loci.common.RandomAccessInputStream`.
//!
//! Java Bio-Formats readers do almost all of their I/O through
//! `RandomAccessInputStream`, backed by an `IRandomAccess` handle: a
//! `NIOFileHandle` for `new RandomAccessInputStream(String file)` (and for
//! `Location.getHandle(file)`), or a `ByteArrayHandle` for
//! `new RandomAccessInputStream(byte[])`. This module is the single Rust
//! replacement for that library class (the CLAUDE.md "replaced Java library
//! call" adapter exception): method names map one-to-one onto the Java API
//! and the two handles' end-of-file behaviour is preserved:
//!
//! * file handle (`NIOFileHandle`): a typed read (`readByte`, `readShort`,
//!   `readInt`, ...) past the end fails with `EOFException` *after* advancing
//!   the file pointer by the value's width; `read(byte[])` / `readFully`
//!   read what is available and never fail at end of file (`readFully`
//!   silently leaves the tail of the buffer untouched); `skipBytes(n)`
//!   advances by `min(n, length())` (not by the bytes remaining); seeking past
//!   the end is allowed;
//! * byte handle (`ByteArrayHandle`): typed reads and `readFully` past the end
//!   fail without moving the pointer; `skipBytes(n)` is clamped to the bytes
//!   remaining; seeking past the end grows the array with zero bytes.
//!
//! Strings are decoded as UTF-8 (`Constants.ENCODING`) with replacement
//! characters for malformed input, like Java's `new String(bytes, "UTF-8")`,
//! or in the charset given to `setEncoding` (ISO-8859-1, US-ASCII, UTF-16LE/BE).
//! `findString` matches on bytes rather than on decoded characters, so it is
//! exact for ASCII terminators and single-byte encodings (UTF-8 included); Java's
//! `InputStreamReader` read-ahead (which can leave the file pointer up to one
//! decoder buffer past the bytes examined when no terminator is found) is not
//! modelled: an unsuccessful search leaves the pointer at the end of the bytes
//! read.
//!
//! The file handle reads through a 64 KiB window buffer, so files are never
//! held in memory; reads of at least one window bypass the buffer.
//!
//! `new` chooses the handle like `Location.getHandle(id, false, true)`: a
//! name ending in `.gz` whose first two bytes are the gzip magic opens a
//! `GZipHandle`, and a name ending in `.bz2` that starts with `BZ` a
//! `BZip2Handle` (`ZipHandle` is not modelled). Both are `StreamHandle`s: the
//! stream is decompressed on the fly, `length()` is the decompressed length
//! (found by one full decompression pass at open, as Java does), seeking
//! forward skips decompressed bytes and seeking backward restarts the
//! decompressor from the start of the file (`resetStream`). Their
//! end-of-file behaviour is treated as the file handle's.

use crate::common::error::{BioFormatsError, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Read-buffer size of the file handle.
const BUFFER_SIZE: usize = 1 << 16;

/// `RandomAccessInputStream.DEFAULT_BLOCK_SIZE` (256 KiB), the `findString`
/// block size.
pub(crate) const DEFAULT_BLOCK_SIZE: i32 = 256 * 1024;

/// `RandomAccessInputStream.MAX_SEARCH_SIZE` (512 MiB).
const MAX_SEARCH_SIZE: i64 = 512 * 1024 * 1024;

/// Which `StreamHandle` subclass a [`StreamHandle`] decompresses as.
#[derive(Clone, Copy)]
enum StreamKind {
    /// `GZipHandle` (`java.util.zip.GZIPInputStream`, which reads every
    /// concatenated gzip member).
    GZip,
    /// `BZip2Handle` (`CBZip2InputStream`).
    BZip2,
}

/// `loci.common.StreamHandle` over a compressed file (`GZipHandle`,
/// `BZip2Handle`): forward-only decompression with `resetStream` on a
/// backward seek.
struct StreamHandle {
    file: std::path::PathBuf,
    kind: StreamKind,
    stream: Box<dyn Read + Send + Sync>,
    // Separate the requested position from the decoder cursor. A length
    // probe can seek to EOF and back without consuming the stream twice.
    fp: u64,
    decoded: u64,
    // A failed skip may have consumed an unknown number of decoded bytes.
    restart_required: bool,
    // Absolute seeks discard BufReader's read-ahead. Retain the last
    // small read so successive row offsets can reuse it without decoding
    // from byte zero for each row.
    replay: Vec<u8>,
    length: std::sync::OnceLock<u64>,
}

impl StreamKind {
    fn open(self, file: &Path) -> std::io::Result<Box<dyn Read + Send + Sync>> {
        let f = std::io::BufReader::with_capacity(1 << 20, File::open(file)?);
        Ok(match self {
            Self::GZip => Box::new(flate2::bufread::MultiGzDecoder::new(f)),
            Self::BZip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(f)),
        })
    }
}

impl StreamHandle {
    fn len(&self) -> std::io::Result<u64> {
        if let Some(len) = self.length.get() {
            return Ok(*len);
        }
        let len = std::io::copy(&mut self.kind.open(&self.file)?, &mut std::io::sink())?;
        let _ = self.length.set(len);
        Ok(len)
    }
}

/// Shared input for readers using Rust's Read + Seek interfaces. Probing a
/// header never requires a length scan. Only seek-from-end and len need it.
pub(crate) struct InputFile(Input);

enum Input {
    Plain(File),
    Compressed(Box<StreamHandle>),
}

impl std::fmt::Debug for InputFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Input::Plain(file) => file.fmt(f),
            Input::Compressed(stream) => f.debug_tuple("Compressed").field(&stream.file).finish(),
        }
    }
}

impl From<File> for InputFile {
    fn from(file: File) -> Self {
        Self(Input::Plain(file))
    }
}

impl InputFile {
    pub(crate) fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref();
        Ok(Self(match compressed_stream_kind(path)? {
            Some(kind) => Input::Compressed(Box::new(StreamHandle {
                file: path.to_owned(),
                kind,
                stream: kind.open(path)?,
                fp: 0,
                decoded: 0,
                restart_required: false,
                replay: Vec::new(),
                length: Default::default(),
            })),
            None => Input::Plain(File::open(path)?),
        }))
    }

    pub(crate) fn is_compressed(&self) -> bool {
        matches!(&self.0, Input::Compressed(_))
    }

    pub(crate) fn len(&self) -> std::io::Result<u64> {
        match &self.0 {
            Input::Plain(file) => Ok(file.metadata()?.len()),
            Input::Compressed(stream) => stream.len(),
        }
    }

    pub(crate) fn try_clone(&self) -> std::io::Result<Self> {
        match &self.0 {
            Input::Plain(file) => Ok(Self(Input::Plain(file.try_clone()?))),
            Input::Compressed(stream) => {
                let mut copy = Self::open(&stream.file)?;
                if let Input::Compressed(clone) = &mut copy.0 {
                    clone.length = stream.length.clone();
                }
                copy.seek(SeekFrom::Start(stream.fp))?;
                Ok(copy)
            }
        }
    }
}

impl Read for InputFile {
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> std::io::Result<usize> {
        match &mut self.0 {
            Input::Plain(file) => file.read_to_end(buf),
            Input::Compressed(stream) => stream.read_to_end(buf),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Input::Plain(file) => file.read(buf),
            Input::Compressed(stream) => stream.read(buf),
        }
    }
}

impl Seek for InputFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match &mut self.0 {
            Input::Plain(file) => file.seek(pos),
            Input::Compressed(stream) => stream.seek(pos),
        }
    }
}

impl Read for StreamHandle {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let result = self.read_at_cursor(b);
        if result.is_err() {
            // Some decoders report EOF on the read following a checksum
            // error. Never cache that as a successful length probe.
            self.restart_required = true;
        }
        result
    }
}

impl StreamHandle {
    fn read_at_cursor(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        if b.is_empty() || self.length.get().is_some_and(|&len| self.fp >= len) {
            return Ok(0);
        }
        if self.restart_required || self.fp < self.decoded {
            let back = self.decoded.saturating_sub(self.fp);
            if !self.restart_required && back <= self.replay.len() as u64 {
                let start = self.replay.len() - back as usize;
                let n = b.len().min(back as usize);
                b[..n].copy_from_slice(&self.replay[start..start + n]);
                self.fp += n as u64;
                return Ok(n);
            }
            self.stream = self.kind.open(&self.file)?;
            self.restart_required = false;
            self.replay.clear();
            self.decoded = 0;
        }
        if self.fp > self.decoded {
            self.replay.clear();
            let skip = self.fp - self.decoded;
            self.decoded +=
                std::io::copy(&mut self.stream.by_ref().take(skip), &mut std::io::sink())?;
            if self.decoded < self.fp {
                let _ = self.length.set(self.decoded);
                return Ok(0);
            }
        }
        let n = self.stream.read(b)?;
        if n == 0 {
            let _ = self.length.set(self.decoded);
        }
        if n > 0 {
            self.replay.clear();
            if n <= BUFFER_SIZE {
                self.replay.extend_from_slice(&b[..n]);
            }
        }
        self.fp += n as u64;
        self.decoded = self.fp;
        Ok(n)
    }
}

impl Seek for StreamHandle {
    /// Defer skipping or restarting until the next nonempty read.
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let pos = match pos {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.fp.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len()?.checked_add_signed(delta),
        }
        .ok_or(std::io::ErrorKind::InvalidInput)?;
        self.fp = pos;
        Ok(self.fp)
    }
}

/// `GZipHandle.isGZipFile` / `BZip2Handle.isBZip2File`: the lower-cased name
/// ends in `.gz` (`.bz2`) and the first two bytes are `0x1f 0x8b` (`BZ`).
fn compressed_stream_kind(file: &Path) -> std::io::Result<Option<StreamKind>> {
    let name = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let kind = if name.eq_ignore_ascii_case("gz") {
        StreamKind::GZip
    } else if name.eq_ignore_ascii_case("bz2") {
        StreamKind::BZip2
    } else {
        return Ok(None);
    };
    let mut b = [0u8; 2];
    let mut f = File::open(file)?;
    if let Err(err) = f.read_exact(&mut b) {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(match kind {
        StreamKind::GZip if b == [0x1f, 0x8b] => Some(kind),
        StreamKind::BZip2 if &b == b"BZ" => Some(kind),
        _ => None,
    })
}

pub(crate) fn is_compressed_input(path: &Path) -> std::io::Result<bool> {
    Ok(compressed_stream_kind(path)?.is_some())
}

/// Return the length in the same address space as the reader's seek offsets.
pub(crate) fn input_len(path: impl AsRef<Path>) -> std::io::Result<u64> {
    let path = path.as_ref();
    match compressed_stream_kind(path)? {
        Some(kind) => std::io::copy(&mut kind.open(path)?, &mut std::io::sink()),
        None => Ok(path.metadata()?.len()),
    }
}

/// Use only for suffix checks and companion names. Open the original path.
pub(crate) fn logical_path(path: &Path) -> std::io::Result<std::borrow::Cow<'_, Path>> {
    Ok(if is_compressed_input(path)? {
        std::borrow::Cow::Owned(path.with_extension(""))
    } else {
        std::borrow::Cow::Borrowed(path)
    })
}

/// `IRandomAccess` implementations backing the stream.
enum Handle {
    /// `NIOFileHandle` (or a `GZipHandle`/`BZip2Handle` [`StreamHandle`]),
    /// read through a window buffer.
    File {
        file: InputFile,
        buf: Vec<u8>,
        buf_start: u64,
    },
    /// `ByteArrayHandle`.
    Bytes(Vec<u8>),
}

/// Adapter for `loci.common.RandomAccessInputStream` (see the module docs for
/// the end-of-file semantics of each handle).
pub(crate) struct RandomAccessInputStream {
    handle: Handle,
    length: u64,
    fp: u64,
    little_endian: bool,
    /// `setEncoding` charset name (`Constants.ENCODING`, UTF-8, by default).
    encoding: String,
}

fn eof() -> BioFormatsError {
    BioFormatsError::Io(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "Attempting to read beyond end of file.",
    ))
}

#[allow(dead_code)]
impl RandomAccessInputStream {
    /// `new RandomAccessInputStream(String file)` (`Location.getHandle`:
    /// `GZipHandle`, `BZip2Handle` or `NIOFileHandle`): big-endian by default.
    pub(crate) fn new(path: &Path) -> Result<Self> {
        let file = InputFile::open(path)?;
        let length = file.len()?;
        Ok(RandomAccessInputStream {
            handle: Handle::File {
                file,
                buf: Vec::new(),
                buf_start: 0,
            },
            length,
            fp: 0,
            little_endian: false,
            encoding: "UTF-8".to_string(),
        })
    }

    /// `new RandomAccessInputStream(byte[] array)` (`ByteArrayHandle`):
    /// big-endian by default.
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Self {
        let length = bytes.len() as u64;
        RandomAccessInputStream {
            handle: Handle::Bytes(bytes),
            length,
            fp: 0,
            little_endian: false,
            encoding: "UTF-8".to_string(),
        }
    }

    fn is_file(&self) -> bool {
        matches!(self.handle, Handle::File { .. })
    }

    /// `order(boolean little)`.
    pub(crate) fn order(&mut self, little: bool) {
        self.little_endian = little;
    }

    /// `setEncoding(String encoding)`: the charset `readString` decodes with.
    pub(crate) fn set_encoding(&mut self, encoding: &str) {
        self.encoding = encoding.to_string();
    }

    /// `getEncoding()`.
    pub(crate) fn get_encoding(&self) -> &str {
        &self.encoding
    }

    /// `new String(bytes, encoding)` for the charsets readers set: UTF-8,
    /// ISO-8859-1, US-ASCII and UTF-16 (LE/BE; a trailing odd byte and
    /// unpaired surrogates decode to U+FFFD, as in Java). Any other name fails
    /// like Java's `UnsupportedEncodingException`.
    fn decode(&self, b: &[u8]) -> Result<String> {
        let name = self.encoding.to_ascii_uppercase().replace('_', "-");
        let utf16 = |little: bool| {
            let units: Vec<u16> = b
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| {
                    if little {
                        u16::from_le_bytes([c[0], c[1]])
                    } else {
                        u16::from_be_bytes([c[0], c[1]])
                    }
                })
                .collect();
            let mut s = String::from_utf16_lossy(&units);
            if b.len() % 2 == 1 {
                s.push('\u{fffd}');
            }
            s
        };
        Ok(match name.as_str() {
            "UTF-8" | "UTF8" => String::from_utf8_lossy(b).into_owned(),
            "ISO-8859-1" | "ISO8859-1" | "LATIN1" => b.iter().map(|&c| c as char).collect(),
            "US-ASCII" | "ASCII" => b
                .iter()
                .map(|&c| if c < 0x80 { c as char } else { '\u{fffd}' })
                .collect(),
            "UTF-16LE" => utf16(true),
            "UTF-16BE" => utf16(false),
            _ => {
                return Err(BioFormatsError::Format(format!(
                    "Unsupported encoding: {}",
                    self.encoding
                )))
            }
        })
    }

    /// `isLittleEndian()`.
    pub(crate) fn is_little_endian(&self) -> bool {
        self.little_endian
    }

    /// `length()`.
    pub(crate) fn length(&self) -> i64 {
        self.length as i64
    }

    /// `getFilePointer()`.
    pub(crate) fn get_file_pointer(&self) -> i64 {
        self.fp as i64
    }

    /// `seek(long pos)`. A negative position fails (Java's
    /// `IllegalArgumentException` from the NIO buffer). Seeking past the end
    /// is allowed; on a byte handle it grows the array (`setLength`).
    pub(crate) fn seek(&mut self, pos: i64) -> Result<()> {
        if pos < 0 {
            return Err(BioFormatsError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Attempting to seek to negative position {pos}"),
            )));
        }
        if let Handle::Bytes(bytes) = &mut self.handle {
            if pos as u64 > self.length {
                bytes.resize(pos as usize, 0);
                self.length = pos as u64;
            }
        }
        self.fp = pos as u64;
        Ok(())
    }

    /// `skipBytes(long n)`: `NIOFileHandle` advances by `min(n, length())`
    /// for `n >= 1`; `ByteArrayHandle` by `min(n, length() - getFilePointer())`
    /// when positive. Returns the number of bytes skipped.
    pub(crate) fn skip_bytes(&mut self, n: i64) -> i64 {
        if self.is_file() {
            if n < 1 {
                return 0;
            }
            let old = self.fp;
            self.fp = old.saturating_add((n as u64).min(self.length));
            (self.fp - old) as i64
        } else {
            let n = n.min(self.length as i64 - self.fp as i64);
            if n <= 0 {
                return 0;
            }
            self.fp += n as u64;
            n
        }
    }

    /// `available()`: `min(length() - getFilePointer(), Integer.MAX_VALUE)`
    /// (negative when the pointer is past the end).
    pub(crate) fn available(&self) -> i32 {
        (self.length as i64 - self.fp as i64).min(i32::MAX as i64) as i32
    }

    /// Copy `b.len()` bytes at the file pointer (known to be within the
    /// file) and advance; `IRandomAccess.read` once the length is clamped.
    fn handle_read(&mut self, b: &mut [u8]) -> Result<()> {
        match &mut self.handle {
            Handle::Bytes(bytes) => {
                let start = self.fp as usize;
                b.copy_from_slice(&bytes[start..start + b.len()]);
                self.fp += b.len() as u64;
            }
            Handle::File {
                file,
                buf,
                buf_start,
            } => {
                let mut done = 0usize;
                while done < b.len() {
                    let buf_end = *buf_start + buf.len() as u64;
                    if self.fp < *buf_start || self.fp >= buf_end {
                        let remaining = self.length - self.fp;
                        let wanted = b.len() - done;
                        if wanted >= BUFFER_SIZE {
                            // Large reads (pixel planes) bypass the window.
                            file.seek(SeekFrom::Start(self.fp))
                                .map_err(BioFormatsError::Io)?;
                            file.read_exact(&mut b[done..])
                                .map_err(BioFormatsError::Io)?;
                            self.fp += wanted as u64;
                            return Ok(());
                        }
                        let fill = remaining.min(BUFFER_SIZE as u64) as usize;
                        file.seek(SeekFrom::Start(self.fp))
                            .map_err(BioFormatsError::Io)?;
                        buf.resize(fill, 0);
                        if let Err(err) = file.read_exact(buf) {
                            buf.clear();
                            return Err(BioFormatsError::Io(err));
                        }
                        *buf_start = self.fp;
                    }
                    let off = (self.fp - *buf_start) as usize;
                    let n = (b.len() - done).min(buf.len() - off);
                    b[done..done + n].copy_from_slice(&buf[off..off + n]);
                    done += n;
                    self.fp += n as u64;
                }
            }
        }
        Ok(())
    }

    /// `read(byte[] b)` (also `read(b, off, len)` on a sub-slice): reads up
    /// to `b.len()` bytes and returns how many were read, or `-1` when
    /// nothing was read and the pointer is at (or one byte before) the end.
    pub(crate) fn read_bytes(&mut self, b: &mut [u8]) -> Result<i32> {
        let n = (b.len() as i64).min(self.length as i64 - self.fp as i64);
        let n = if n < 0 {
            // NIOFileHandle returns -1; ByteArrayHandle cannot be past its end.
            -1
        } else {
            self.handle_read(&mut b[..n as usize])?;
            n as i32
        };
        if n == 0 && self.fp as i64 >= self.length as i64 - 1 {
            return Ok(-1);
        }
        Ok(n)
    }

    /// `readFully(byte[] b)`. `NIOFileHandle` reads what is available
    /// without failing; `ByteArrayHandle` fails with `EOFException` when
    /// fewer than `b.len()` bytes remain.
    pub(crate) fn read_fully(&mut self, b: &mut [u8]) -> Result<()> {
        if self.is_file() {
            let n = (b.len() as i64).min(self.length as i64 - self.fp as i64);
            if n > 0 {
                self.handle_read(&mut b[..n as usize])?;
            }
            Ok(())
        } else {
            if self.fp + b.len() as u64 > self.length {
                return Err(eof());
            }
            self.handle_read(b)
        }
    }

    /// Typed-read primitive: `NIOFileHandle` advances the pointer by `N`
    /// before failing at end of file, `ByteArrayHandle` fails in place.
    fn read_n<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0u8; N];
        if self.fp + N as u64 > self.length {
            if self.is_file() {
                self.fp += N as u64;
            }
            return Err(eof());
        }
        self.handle_read(&mut b)?;
        Ok(b)
    }

    /// `readByte()`.
    pub(crate) fn read_byte(&mut self) -> Result<i8> {
        Ok(self.read_n::<1>()?[0] as i8)
    }

    /// `readUnsignedByte()`.
    pub(crate) fn read_unsigned_byte(&mut self) -> Result<i32> {
        Ok(self.read_byte()? as i32 & 0xff)
    }

    /// `readBoolean()`: `readByte() == 1`.
    pub(crate) fn read_boolean(&mut self) -> Result<bool> {
        Ok(self.read_byte()? == 1)
    }

    /// `read()`: Java returns `readByte()` (signed), except that a final
    /// `0xFF` byte at the end of the file reads as 0.
    pub(crate) fn read(&mut self) -> Result<i32> {
        let b = self.read_byte()? as i32;
        if b == -1 && self.fp >= self.length {
            return Ok(0);
        }
        Ok(b)
    }

    /// `readShort()`.
    pub(crate) fn read_short(&mut self) -> Result<i16> {
        let b = self.read_n::<2>()?;
        Ok(if self.little_endian {
            i16::from_le_bytes(b)
        } else {
            i16::from_be_bytes(b)
        })
    }

    /// `readUnsignedShort()`.
    pub(crate) fn read_unsigned_short(&mut self) -> Result<i32> {
        Ok(self.read_short()? as i32 & 0xffff)
    }

    /// `readChar()`.
    pub(crate) fn read_char(&mut self) -> Result<u16> {
        Ok(self.read_short()? as u16)
    }

    /// `readInt()`.
    pub(crate) fn read_int(&mut self) -> Result<i32> {
        let b = self.read_n::<4>()?;
        Ok(if self.little_endian {
            i32::from_le_bytes(b)
        } else {
            i32::from_be_bytes(b)
        })
    }

    /// `readUnsignedInt()`.
    pub(crate) fn read_unsigned_int(&mut self) -> Result<i64> {
        Ok(self.read_int()? as i64 & 0xffff_ffff)
    }

    /// `readLong()`.
    pub(crate) fn read_long(&mut self) -> Result<i64> {
        let b = self.read_n::<8>()?;
        Ok(if self.little_endian {
            i64::from_le_bytes(b)
        } else {
            i64::from_be_bytes(b)
        })
    }

    /// `readFloat()`.
    pub(crate) fn read_float(&mut self) -> Result<f32> {
        let b = self.read_n::<4>()?;
        Ok(if self.little_endian {
            f32::from_le_bytes(b)
        } else {
            f32::from_be_bytes(b)
        })
    }

    /// `readDouble()`.
    pub(crate) fn read_double(&mut self) -> Result<f64> {
        let b = self.read_n::<8>()?;
        Ok(if self.little_endian {
            f64::from_le_bytes(b)
        } else {
            f64::from_be_bytes(b)
        })
    }

    /// `readString(int n)`: `n` is clamped to `available()`; a negative
    /// length fails like Java's `NegativeArraySizeException`. (Java's `n` is
    /// an `int`; it is taken as `i64` here so callers need not narrow.)
    pub(crate) fn read_string(&mut self, n: i64) -> Result<String> {
        let avail = self.available() as i64;
        let n = if n > avail { avail } else { n };
        if n < 0 {
            return Err(BioFormatsError::Format(format!(
                "Cannot read a string of negative length {n}"
            )));
        }
        let mut b = vec![0u8; n as usize];
        self.read_fully(&mut b)?;
        self.decode(&b)
    }

    /// `readCString()`: `findString("\0")`, i.e. the bytes up to and
    /// including the NUL terminator (or to the end of the file); `None` when
    /// that is empty.
    pub(crate) fn read_c_string(&mut self) -> Result<Option<String>> {
        let s = self.find_string(&["\0"])?;
        Ok(if s.is_empty() { None } else { Some(s) })
    }

    /// `readLine()`: `findString("\n")`; `None` when empty.
    pub(crate) fn read_line(&mut self) -> Result<Option<String>> {
        let s = self.find_string(&["\n"])?;
        Ok(if s.is_empty() { None } else { Some(s) })
    }

    /// `findString(String... terminators)`:
    /// `findString(true, DEFAULT_BLOCK_SIZE, terminators)`.
    pub(crate) fn find_string(&mut self, terminators: &[&str]) -> Result<String> {
        Ok(self
            .find_string_full(true, DEFAULT_BLOCK_SIZE, terminators)?
            .unwrap_or_default())
    }

    /// `findString(boolean saveString, int blockSize, String... terminators)`:
    /// read blocks until one of the terminators is found, leaving the file
    /// pointer just after it. With `save_string` the text read up to and
    /// including the terminator is returned (all text read when none is
    /// found) and the search is capped at `MAX_SEARCH_SIZE` bytes ("Maximum
    /// search length reached." when the cap is hit); otherwise `None` is
    /// returned and only the overlap needed for matching is kept.
    pub(crate) fn find_string_full(
        &mut self,
        save_string: bool,
        block_size: i32,
        terminators: &[&str],
    ) -> Result<Option<String>> {
        let mut out: Vec<u8> = Vec::new();
        let start_pos = self.fp as i64;
        let mut bytes_dropped: i64 = 0;
        let mut max_len = self.length as i64 - start_pos;
        let too_long = save_string && max_len > MAX_SEARCH_SIZE;
        if too_long {
            max_len = MAX_SEARCH_SIZE;
        }
        let mut match_found = false;
        let max_term_len = terminators.iter().map(|t| t.len()).max().unwrap_or(0);
        let mut block = vec![0u8; block_size.max(0) as usize];
        let mut loc: i64 = 0;
        while loc < max_len && (self.fp as i64) < self.length as i64 - 1 {
            // if we're not saving the string, drop any old, unnecessary output
            if !save_string {
                let out_len = out.len();
                if out_len >= max_term_len {
                    let drop_len = out_len - max_term_len + 1;
                    out.drain(..drop_len);
                    bytes_dropped += drop_len as i64;
                }
            }

            // read block from stream
            let r = self.read_bytes(&mut block)?;
            if r <= 0 {
                return Err(BioFormatsError::Io(std::io::Error::other(format!(
                    "Cannot read from stream: {r}"
                ))));
            }

            // append block to output
            out.extend_from_slice(&block[..r as usize]);

            // check output, returning smallest possible string
            let mut min = usize::MAX;
            let mut tag_len = 0usize;
            for t in terminators {
                let t = t.as_bytes();
                let len = t.len();
                let start = loc - bytes_dropped - len as i64;
                let start = if start < 0 { 0 } else { start as usize };
                let value = if t.is_empty() {
                    Some(start.min(out.len()))
                } else if start >= out.len() {
                    None
                } else {
                    out[start..]
                        .windows(len)
                        .position(|w| w == t)
                        .map(|p| p + start)
                };
                if let Some(value) = value {
                    if value < min {
                        match_found = true;
                        min = value;
                        tag_len = len;
                    }
                }
            }

            if match_found {
                self.seek(start_pos + bytes_dropped + min as i64 + tag_len as i64)?;
                if save_string {
                    out.truncate(min + tag_len);
                    return Ok(Some(self.decode(&out)?));
                }
                return Ok(None);
            }

            loc += r as i64;
        }

        // no match
        if too_long {
            return Err(BioFormatsError::Io(std::io::Error::other(
                "Maximum search length reached.",
            )));
        }
        Ok(if save_string {
            Some(self.decode(&out)?)
        } else {
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_handle_typed_reads_and_eof() {
        let mut s = RandomAccessInputStream::from_bytes(vec![0, 1, 2, 3, 0xff]);
        assert_eq!(s.read_short().unwrap(), 1);
        s.order(true);
        assert_eq!(s.read_short().unwrap(), 0x0302);
        assert_eq!(s.read().unwrap(), 0); // final 0xFF reads as 0
        assert!(s.read_byte().is_err());
        assert_eq!(s.get_file_pointer(), 5);
        s.seek(3).unwrap();
        assert!(s.read_int().is_err());
        assert_eq!(s.get_file_pointer(), 3); // ByteArrayHandle: no advance
        let mut b = [0u8; 4];
        assert!(s.read_fully(&mut b).is_err());
        assert_eq!(s.read_bytes(&mut b).unwrap(), 2);
        assert_eq!(s.read_bytes(&mut b).unwrap(), -1);
        s.seek(1).unwrap();
        assert_eq!(s.skip_bytes(10), 4);
    }

    #[test]
    fn find_string_and_c_string() {
        let mut s = RandomAccessInputStream::from_bytes(b"abc\0def<?xml rest\0".to_vec());
        assert_eq!(s.read_c_string().unwrap().as_deref(), Some("abc\0"));
        assert_eq!(s.find_string(&["<?xml"]).unwrap(), "def<?xml");
        assert_eq!(s.get_file_pointer(), 12);
        assert_eq!(s.find_string_full(false, 4, &["\0"]).unwrap(), None);
        assert_eq!(s.get_file_pointer(), 18);
        assert_eq!(s.read_c_string().unwrap(), None);
        s.seek(13).unwrap();
        assert_eq!(s.read_string(100).unwrap(), "rest\0");
    }

    #[test]
    fn set_encoding_decodes_read_string() {
        let mut s = RandomAccessInputStream::from_bytes(vec![0xb5, b'm', b'A', 0, b'B', 0, 0x41]);
        assert_eq!(s.get_encoding(), "UTF-8");
        assert_eq!(s.read_string(2).unwrap(), "\u{fffd}m");
        s.seek(0).unwrap();
        s.set_encoding("ISO-8859-1");
        assert_eq!(s.read_string(2).unwrap(), "\u{b5}m");
        s.set_encoding("UTF-16LE");
        assert_eq!(s.read_string(4).unwrap(), "AB");
        assert_eq!(s.read_string(1).unwrap(), "\u{fffd}");
        s.seek(2).unwrap();
        s.set_encoding("bogus");
        assert!(s.read_string(1).is_err());
    }

    #[test]
    fn file_handle_semantics() {
        let dir = std::env::temp_dir().join(format!("bf-rais-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rais.bin");
        let mut data = vec![0u8; 3 * BUFFER_SIZE + 7];
        for (i, v) in data.iter_mut().enumerate() {
            *v = i as u8;
        }
        std::fs::write(&path, &data).unwrap();
        let mut s = RandomAccessInputStream::new(&path).unwrap();
        assert_eq!(s.length(), data.len() as i64);
        s.seek(BUFFER_SIZE as i64 - 2).unwrap();
        s.order(true);
        let v = s.read_int().unwrap();
        assert_eq!(v.to_le_bytes(), [0xfe, 0xff, 0x00, 0x01]);
        let mut big = vec![0u8; BUFFER_SIZE + 10];
        s.seek(5).unwrap();
        s.read_fully(&mut big).unwrap();
        assert_eq!(&big[..], &data[5..5 + BUFFER_SIZE + 10]);
        // typed read past the end advances (NIOFileHandle) and fails
        s.seek(data.len() as i64 - 2).unwrap();
        assert!(s.read_int().is_err());
        assert_eq!(s.get_file_pointer(), data.len() as i64 + 2);
        // readFully reads what is available without failing
        s.seek(data.len() as i64 - 2).unwrap();
        let mut b = [9u8; 4];
        s.read_fully(&mut b).unwrap();
        assert_eq!(b, [data[data.len() - 2], data[data.len() - 1], 9, 9]);
        // skipBytes is clamped to length(), not to the bytes remaining
        s.seek(10).unwrap();
        assert_eq!(s.skip_bytes(i64::MAX), data.len() as i64);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failed_compressed_skip_does_not_cache_false_eof() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.gz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(b"prefix").unwrap();
        let mut data = encoder.finish().unwrap();
        let crc = data.len() - 8;
        data[crc] ^= 1;
        std::fs::write(&path, data).unwrap();
        let mut file = InputFile::open(&path).unwrap();
        file.seek(SeekFrom::Start(7)).unwrap();
        assert!(file.read(&mut [0]).is_err());
        assert!(file.read(&mut [0]).is_err());
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut prefix = [0; 6];
        file.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"prefix");
        assert!(file.read(&mut [0]).is_err());
        assert!(file.len().is_err());
    }

    #[test]
    fn failed_window_fill_is_not_replayed_as_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.bin");
        std::fs::write(&path, b"abc").unwrap();
        let mut stream = RandomAccessInputStream::new(&path).unwrap();
        std::fs::write(&path, b"a").unwrap();
        assert!(stream.read_byte().is_err());
        stream.seek(0).unwrap();
        assert!(stream.read_byte().is_err());
        std::fs::write(&path, b"xyz").unwrap();
        stream.seek(0).unwrap();
        assert_eq!(stream.read_byte().unwrap(), b'x' as i8);
    }

    #[test]
    fn gzip_and_bzip2_files_open_as_stream_handles() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("bf-rais-gz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut data = vec![0u8; 3 * BUFFER_SIZE + 11];
        for (i, v) in data.iter_mut().enumerate() {
            *v = (i * 7) as u8;
        }
        let gz = dir.join("x.bin.GZ");
        // The large read below crosses gzip member boundaries.
        let mut members = Vec::new();
        for chunk in data.chunks(BUFFER_SIZE) {
            let mut e = flate2::write::GzEncoder::new(&mut members, flate2::Compression::fast());
            e.write_all(chunk).unwrap();
            e.finish().unwrap();
        }
        std::fs::write(&gz, members).unwrap();
        let bz = dir.join("x.bin.bz2");
        let mut members = Vec::new();
        for chunk in data.chunks(BUFFER_SIZE) {
            let mut e = bzip2::write::BzEncoder::new(&mut members, bzip2::Compression::fast());
            e.write_all(chunk).unwrap();
            e.finish().unwrap();
        }
        std::fs::write(&bz, members).unwrap();
        // A `.gz` name without gzip magic is a plain file (isGZipFile false).
        let fake = dir.join("plain.gz");
        std::fs::write(&fake, b"abcd").unwrap();
        for path in [&gz, &bz] {
            let mut file = InputFile::open(path).unwrap();
            let mut sample = [0; 5];
            file.read_exact(&mut sample).unwrap();
            let Input::Compressed(handle) = &file.0 else {
                panic!("expected stream");
            };
            assert!(handle.length.get().is_none());
            file.seek(SeekFrom::End(-5)).unwrap();
            file.read_exact(&mut sample).unwrap();
            assert_eq!(sample, data[data.len() - 5..]);
            file.seek(SeekFrom::Current(9)).unwrap();
            assert_eq!(file.read(&mut sample).unwrap(), 0);
            file.seek(SeekFrom::Current(-(data.len() as i64) - 9))
                .unwrap();
            assert!(file.seek(SeekFrom::Current(-1)).is_err());
            file.read_exact(&mut sample).unwrap();
            assert_eq!(sample, data[..5]);

            let mut rows = std::io::BufReader::with_capacity(4096, file.try_clone().unwrap());
            for offset in [5, 37, 76, 1000] {
                rows.seek(SeekFrom::Start(offset)).unwrap();
                rows.read_exact(&mut sample).unwrap();
                assert_eq!(sample, data[offset as usize..][..5]);
                let Input::Compressed(handle) = &rows.get_ref().0 else {
                    panic!("expected stream");
                };
                assert_eq!(handle.decoded, 4101);
                assert_eq!(handle.length.get(), Some(&(data.len() as u64)));
            }
            rows.seek(SeekFrom::Start(4100)).unwrap();
            rows.read_exact(&mut sample).unwrap();
            assert_eq!(sample, data[4100..4105]);

            let mut s = RandomAccessInputStream::new(path).unwrap();
            assert_eq!(s.length(), data.len() as i64);
            s.seek(2 * BUFFER_SIZE as i64 + 3).unwrap();
            let mut b = [0u8; 8];
            s.read_fully(&mut b).unwrap();
            assert_eq!(&b, &data[2 * BUFFER_SIZE + 3..2 * BUFFER_SIZE + 11]);
            // backward seek restarts the decompressor (resetStream)
            s.seek(1).unwrap();
            let mut big = vec![0u8; BUFFER_SIZE + 5];
            s.read_fully(&mut big).unwrap();
            assert_eq!(&big[..], &data[1..BUFFER_SIZE + 6]);
            let mut out = Vec::new();
            assert_eq!(
                std::io::copy(&mut InputFile::open(path).unwrap(), &mut out).unwrap(),
                data.len() as u64
            );
            assert_eq!(out, data);
        }
        let mut s = RandomAccessInputStream::new(&fake).unwrap();
        assert_eq!(s.length(), 4);
        assert_eq!(s.read_int().unwrap(), i32::from_be_bytes(*b"abcd"));
        assert_eq!(logical_path(&fake).unwrap(), fake);
        std::fs::remove_dir_all(&dir).ok();
    }
}
