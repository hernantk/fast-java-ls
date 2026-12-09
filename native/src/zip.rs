//! Just enough of the zip format to list a jar's entries and read one of them.
//! Keeps a small pool of open File handles so reading hundreds of classes from ct.sym or jars
//! avoids repeated CreateFileW / open syscalls.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Where an entry's data is, without its name: enough to read it later.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub offset: u32,
    pub csize: u32,
    #[allow(dead_code)]
    pub size: u32,
    pub method: u16,
}

#[inline]
fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

#[inline]
fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

// Small open-file handle cache (LRU of up to 48 open jars / ct.sym / src.zip).
const POOL_CAP: usize = 48;

struct PoolEntry {
    path: PathBuf,
    file: Arc<File>,
}

fn pool() -> &'static Mutex<Vec<PoolEntry>> {
    static POOL: OnceLock<Mutex<Vec<PoolEntry>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::with_capacity(POOL_CAP)))
}

fn open_cached(path: &Path) -> io::Result<Arc<File>> {
    if let Ok(mut guard) = pool().lock() {
        if let Some(pos) = guard.iter().position(|e| e.path == path) {
            let f = guard[pos].file.clone();
            if pos + 1 != guard.len() {
                let entry = guard.remove(pos);
                guard.push(entry);
            }
            return Ok(f);
        }
    }
    let file = Arc::new(File::open(path)?);
    if let Ok(mut guard) = pool().lock() {
        if let Some(pos) = guard.iter().position(|e| e.path == path) {
            return Ok(guard[pos].file.clone());
        }
        if guard.len() >= POOL_CAP {
            guard.remove(0);
        }
        guard.push(PoolEntry { path: path.to_path_buf(), file: file.clone() });
    }
    Ok(file)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected eof"));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected eof"));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Calls `f` with each entry's name and location, reading only the central directory.
pub fn for_each(path: &Path, mut f: impl FnMut(&str, Entry)) -> io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < 22 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "zip too short"));
    }
    let tail_len = len.min(65_557) as usize;
    let tail_start = len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let eocd = (0..tail_len.saturating_sub(21))
        .rev()
        .find(|&i| u32le(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no end of central directory"))?;
    let cd_size = u32le(&tail, eocd + 12) as usize;
    let cd_offset = u32le(&tail, eocd + 16) as u64;

    // Fast path: if the central directory is already inside `tail`, avoid a second seek+read.
    let owned_cd;
    let cd: &[u8] = if cd_offset >= tail_start && (cd_offset - tail_start) as usize + cd_size <= tail.len() {
        let s = (cd_offset - tail_start) as usize;
        &tail[s..s + cd_size]
    } else {
        file.seek(SeekFrom::Start(cd_offset))?;
        let mut buf = vec![0u8; cd_size];
        file.read_exact(&mut buf)?;
        owned_cd = buf;
        &owned_cd
    };

    let mut i = 0;
    while i + 46 <= cd.len() && u32le(cd, i) == 0x0201_4b50 {
        let method = u16le(cd, i + 10);
        let csize = u32le(cd, i + 20);
        let size = u32le(cd, i + 24);
        let nlen = u16le(cd, i + 28) as usize;
        let elen = u16le(cd, i + 30) as usize;
        let clen = u16le(cd, i + 32) as usize;
        let offset = u32le(cd, i + 42);
        if i + 46 + nlen > cd.len() {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&cd[i + 46..i + 46 + nlen]) {
            f(name, Entry { offset, csize, size, method });
        }
        i += 46 + nlen + elen + clen;
    }
    Ok(())
}

/// Reads and inflates one entry, reusing cached open file handles.
pub fn read(path: &Path, e: Entry) -> io::Result<Vec<u8>> {
    let file = open_cached(path)?;
    read_from_file(&file, e)
}

pub fn read_from_file(file: &File, e: Entry) -> io::Result<Vec<u8>> {
    let mut h = [0u8; 30];
    read_exact_at(file, &mut h, e.offset as u64)?;
    if u32le(&h, 0) != 0x0403_4b50 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad local header"));
    }
    let skip = u16le(&h, 26) as u64 + u16le(&h, 28) as u64;
    let data_offset = e.offset as u64 + 30 + skip;
    let mut raw = vec![0u8; e.csize as usize];
    read_exact_at(file, &mut raw, data_offset)?;
    match e.method {
        0 => Ok(raw),
        8 => miniz_oxide::inflate::decompress_to_vec(&raw)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("inflate: {err:?}"))),
        m => Err(io::Error::new(io::ErrorKind::InvalidData, format!("zip method {m}"))),
    }
}

/// Reads one entry by name (scans the central directory).
pub fn read_named(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let mut found = None;
    for_each(path, |n, e| {
        if found.is_none() && n == name {
            found = Some(e);
        }
    })?;
    match found {
        Some(e) => read(path, e).map(Some),
        None => Ok(None),
    }
}
