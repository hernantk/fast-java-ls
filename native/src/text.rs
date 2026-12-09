//! Text positions (LSP uses UTF-16 line/character), document edits, URIs and paths.

use crate::fast::{fx_set_cap, FxHashSet};
use std::path::{Path, PathBuf};

/// Byte offsets of line starts, for converting between byte offsets and LSP positions.
pub struct Lines {
    starts: Vec<usize>,
}

impl Lines {
    pub fn new(text: &str) -> Lines {
        let b = text.as_bytes();
        let mut starts = Vec::with_capacity((b.len() / 32).max(16));
        starts.push(0);
        for (i, &byte) in b.iter().enumerate() {
            if byte == b'\n' {
                starts.push(i + 1);
            }
        }
        Lines { starts }
    }

    /// Byte offset of an LSP position (line, UTF-16 character), clamped to the text.
    #[inline]
    pub fn offset(&self, text: &str, line: usize, character: usize) -> usize {
        if line >= self.starts.len() {
            return text.len();
        }
        let start = self.starts[line];
        let end = self.starts.get(line + 1).copied().unwrap_or(text.len());
        let slice = &text[start..end];
        if slice.is_ascii() {
            let mut limit = slice.len();
            if limit > 0 && slice.as_bytes()[limit - 1] == b'\n' {
                limit -= 1;
            }
            if limit > 0 && slice.as_bytes()[limit - 1] == b'\r' {
                limit -= 1;
            }
            return start + character.min(limit);
        }
        let mut units = 0;
        for (i, c) in slice.char_indices() {
            if units >= character || c == '\n' || c == '\r' {
                return start + i;
            }
            units += c.len_utf16();
        }
        end
    }

    /// LSP position (line, UTF-16 character) of a byte offset.
    #[inline]
    pub fn position(&self, text: &str, offset: usize) -> (usize, usize) {
        let offset = offset.min(text.len());
        let line = match self.starts.binary_search(&offset) {
            Ok(l) => l,
            Err(l) => l - 1,
        };
        let start = self.starts[line];
        let slice = &text[start..offset];
        let character = if slice.is_ascii() {
            slice.len()
        } else {
            slice.encode_utf16().count()
        };
        (line, character)
    }
}

/// An LSP range object for byte offsets.
#[inline]
pub fn range_json(lines: &Lines, text: &str, start: usize, end: usize) -> serde_json::Value {
    let (sl, sc) = lines.position(text, start);
    let (el, ec) = lines.position(text, end);
    serde_json::json!({"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}})
}

/// Applies LSP content changes (full or incremental) to a text.
pub fn apply_changes(text: &mut String, changes: &[serde_json::Value]) {
    for ch in changes {
        let new_text = ch["text"].as_str().unwrap_or("");
        match ch.get("range") {
            Some(r) if !r.is_null() => {
                let lines = Lines::new(text);
                let s = lines.offset(text, as_usize(&r["start"]["line"]), as_usize(&r["start"]["character"]));
                let e = lines.offset(text, as_usize(&r["end"]["line"]), as_usize(&r["end"]["character"]));
                let (s, e) = (s.min(e), s.max(e));
                text.replace_range(s..e, new_text);
            }
            _ => {
                text.clear();
                text.push_str(new_text);
            }
        }
    }
}

#[inline]
pub fn as_usize(v: &serde_json::Value) -> usize {
    v.as_u64().unwrap_or(0) as usize
}

/// `file:///d%3A/x/Y.java` -> `D:\x\Y.java`.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest);
    let mut s = decoded.as_str();
    if cfg!(windows) {
        s = s.strip_prefix('/').unwrap_or(s);
        let mut p = s.replace('/', "\\");
        if p.len() >= 2 && p.as_bytes()[1] == b':' {
            let first = p.as_bytes()[0].to_ascii_uppercase();
            // SAFETY: ASCII uppercase replacement keeps valid UTF-8.
            unsafe {
                p.as_bytes_mut()[0] = first;
            }
        }
        Some(PathBuf::from(p))
    } else {
        Some(PathBuf::from(s))
    }
}

pub fn path_to_uri(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 8);
    out.push_str("file://");
    let first = s.as_bytes().first().copied();
    if first != Some(b'/') && first != Some(b'\\') {
        out.push('/');
    }
    for c in s.chars() {
        match c {
            '\\' => out.push('/'),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '/' | '-' | '_' | '.' | '~' | ':' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    const HEX: &[u8; 16] = b"0123456789ABCDEF";
                    out.push('%');
                    out.push(HEX[(b >> 4) as usize] as char);
                    out.push(HEX[(b & 0xF) as usize] as char);
                }
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'%') {
        return s.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Case-insensitive key of a path on Windows, for maps of files.
#[inline]
pub fn key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len());
    if cfg!(windows) {
        if s.is_ascii() {
            for &b in s.as_bytes() {
                out.push(if b == b'\\' { '/' } else { b.to_ascii_lowercase() as char });
            }
            return out;
        }
        for c in s.chars() {
            if c == '\\' {
                out.push('/');
            } else {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    } else {
        for c in s.chars() {
            out.push(if c == '\\' { '/' } else { c });
        }
    }
    out
}

#[inline]
pub fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

#[inline]
pub fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte range of the identifier at (or just before) an offset.
pub fn word_at(text: &str, offset: usize) -> Option<(usize, usize)> {
    let offset = offset.min(text.len());
    let b = text.as_bytes();
    let mut s = offset;
    while s > 0 {
        let prev = b[s - 1];
        if prev < 128 {
            if !is_ident_byte(prev) {
                break;
            }
            s -= 1;
        } else {
            let c = text[..s].chars().next_back().unwrap();
            if !is_ident_char(c) {
                break;
            }
            s -= c.len_utf8();
        }
    }
    let mut e = offset;
    while e < b.len() {
        let cur = b[e];
        if cur < 128 {
            if !is_ident_byte(cur) {
                break;
            }
            e += 1;
        } else {
            let c = text[e..].chars().next().unwrap();
            if !is_ident_char(c) {
                break;
            }
            e += c.len_utf8();
        }
    }
    (e > s).then_some((s, e))
}

/// Prefix match, or camel humps ("AUR" matches "AppUserRepository").
/// Zero-allocation fast path for ASCII strings (99.99% of Java identifiers).
#[inline]
pub fn matches(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let nb = name.as_bytes();
    let qb = query.as_bytes();
    if qb.len() <= nb.len() && nb[..qb.len()].eq_ignore_ascii_case(qb) {
        return true;
    }
    if name.is_ascii() && query.is_ascii() {
        if !qb[0].is_ascii_uppercase() {
            return false;
        }
        let mut qi = 0;
        for &c in nb {
            if qi < qb.len() && c == qb[qi] {
                qi += 1;
                if qi == qb.len() {
                    return true;
                }
            } else if c.is_ascii_uppercase() && qi < qb.len() && qb[qi].is_ascii_uppercase() {
                return false;
            }
        }
        return qi == qb.len();
    }
    let mut q_iter = query.chars().peekable();
    let Some(&q0) = q_iter.peek() else { return true };
    if !q0.is_uppercase() {
        return false;
    }
    for c in name.chars() {
        match q_iter.peek() {
            Some(&qc) if c == qc => {
                q_iter.next();
            }
            Some(&qc) if c.is_uppercase() && qc.is_uppercase() => return false,
            _ => {}
        }
    }
    q_iter.peek().is_none()
}

/// Whether `word` occurs in `text` as a whole identifier.
#[inline]
pub fn contains_word(text: &str, word: &str) -> bool {
    if word.is_empty() || word.len() > text.len() {
        return false;
    }
    let b = text.as_bytes();
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let s = from + i;
        let e = s + word.len();
        let before = if s == 0 {
            false
        } else if b[s - 1] < 128 {
            is_ident_byte(b[s - 1])
        } else {
            text[..s].chars().next_back().map_or(false, is_ident_char)
        };
        let after = if e >= b.len() {
            false
        } else if b[e] < 128 {
            is_ident_byte(b[e])
        } else {
            text[e..].chars().next().map_or(false, is_ident_char)
        };
        if !before && !after {
            return true;
        }
        from = e;
    }
    false
}

/// Calls `f(start, end)` for every whole-identifier occurrence of `word` in `text`.
#[inline]
pub fn for_each_word(text: &str, word: &str, mut f: impl FnMut(usize, usize)) {
    if word.is_empty() || word.len() > text.len() {
        return;
    }
    let b = text.as_bytes();
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let s = from + i;
        let e = s + word.len();
        let before = if s == 0 {
            false
        } else if b[s - 1] < 128 {
            is_ident_byte(b[s - 1])
        } else {
            text[..s].chars().next_back().map_or(false, is_ident_char)
        };
        let after = if e >= b.len() {
            false
        } else if b[e] < 128 {
            is_ident_byte(b[e])
        } else {
            text[e..].chars().next().map_or(false, is_ident_char)
        };
        if !before && !after {
            f(s, e);
        }
        from = e;
    }
}

/// Collects all identifier words in `text` in a single linear pass (for O(1) unused-import checks).
pub fn collect_words(text: &str) -> FxHashSet<&str> {
    let b = text.as_bytes();
    let mut words = fx_set_cap((b.len() / 16).min(4096));
    let mut i = 0;
    while i < b.len() {
        let byte = b[i];
        if byte < 128 {
            if is_ident_byte(byte) {
                let s = i;
                i += 1;
                while i < b.len() {
                    if b[i] < 128 {
                        if !is_ident_byte(b[i]) {
                            break;
                        }
                        i += 1;
                    } else {
                        let c = text[i..].chars().next().unwrap();
                        if !is_ident_char(c) {
                            break;
                        }
                        i += c.len_utf8();
                    }
                }
                words.insert(&text[s..i]);
            } else {
                i += 1;
            }
        } else {
            let c = text[i..].chars().next().unwrap();
            if is_ident_char(c) {
                let s = i;
                i += c.len_utf8();
                while i < b.len() {
                    if b[i] < 128 {
                        if !is_ident_byte(b[i]) {
                            break;
                        }
                        i += 1;
                    } else {
                        let c2 = text[i..].chars().next().unwrap();
                        if !is_ident_char(c2) {
                            break;
                        }
                        i += c2.len_utf8();
                    }
                }
                words.insert(&text[s..i]);
            } else {
                i += c.len_utf8();
            }
        }
    }
    words
}

/// Small stable 64-bit FNV-1a hash.
#[inline]
pub fn hash_u64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// FNV-1a hash ignoring `\r`, so CRLF files on disk match LF buffers sent by LSP clients.
#[inline]
pub fn hash_u64_norm(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        if b != b'\r' {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// Small stable hash for cache folder names.
pub fn hash_hex(s: &str) -> String {
    format!("{:016x}", hash_u64(s))
}
