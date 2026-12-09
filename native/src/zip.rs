//! Just enough of the zip format to list a jar's entries and read one of them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Where an entry's data is, without its name: enough to read it later.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub offset: u32,
    pub csize: u32,
    #[allow(dead_code)]
    pub size: u32,
    pub method: u16,
}

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Calls `f` with each entry's name and location, reading only the central directory.
pub fn for_each(path: &Path, mut f: impl FnMut(&str, Entry)) -> io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let tail_len = len.min(65_557) as usize;
    file.seek(SeekFrom::Start(len - tail_len as u64))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;
    let eocd = (0..tail_len.saturating_sub(21))
        .rev()
        .find(|&i| u32le(&tail, i) == 0x0605_4b50)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no end of central directory"))?;
    let cd_size = u32le(&tail, eocd + 12) as usize;
    let cd_offset = u32le(&tail, eocd + 16) as u64;
    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)?;
    let mut i = 0;
    while i + 46 <= cd.len() && u32le(&cd, i) == 0x0201_4b50 {
        let method = u16le(&cd, i + 10);
        let csize = u32le(&cd, i + 20);
        let size = u32le(&cd, i + 24);
        let nlen = u16le(&cd, i + 28) as usize;
        let elen = u16le(&cd, i + 30) as usize;
        let clen = u16le(&cd, i + 32) as usize;
        let offset = u32le(&cd, i + 42);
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

/// Reads and inflates one entry.
pub fn read(path: &Path, e: Entry) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(e.offset as u64))?;
    let mut h = [0u8; 30];
    file.read_exact(&mut h)?;
    if u32le(&h, 0) != 0x0403_4b50 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad local header"));
    }
    let skip = u16le(&h, 26) as i64 + u16le(&h, 28) as i64;
    file.seek(SeekFrom::Current(skip))?;
    let mut raw = vec![0u8; e.csize as usize];
    file.read_exact(&mut raw)?;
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
