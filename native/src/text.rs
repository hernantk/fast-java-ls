//! Text positions (LSP uses UTF-16 line/character), document edits, URIs and paths.

use std::path::{Path, PathBuf};

/// Byte offsets of line starts, for converting between byte offsets and LSP positions.
pub struct Lines {
    starts: Vec<usize>,
}

impl Lines {
    pub fn new(text: &str) -> Lines {
        let mut starts = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        Lines { starts }
    }

    /// Byte offset of an LSP position (line, UTF-16 character), clamped to the text.
    pub fn offset(&self, text: &str, line: usize, character: usize) -> usize {
        if line >= self.starts.len() {
            return text.len();
        }
        let start = self.starts[line];
        let end = self.starts.get(line + 1).copied().unwrap_or(text.len());
        let mut units = 0;
        for (i, c) in text[start..end].char_indices() {
            if units >= character || c == '\n' || c == '\r' {
                return start + i;
            }
            units += c.len_utf16();
        }
        end
    }

    /// LSP position (line, UTF-16 character) of a byte offset.
    pub fn position(&self, text: &str, offset: usize) -> (usize, usize) {
        let offset = offset.min(text.len());
        let line = match self.starts.binary_search(&offset) {
            Ok(l) => l,
            Err(l) => l - 1,
        };
        let start = self.starts[line];
        let character = text[start..offset].encode_utf16().count();
        (line, character)
    }

}

/// An LSP range object for byte offsets.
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
            _ => *text = new_text.to_string(),
        }
    }
}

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
            p = p[..1].to_uppercase() + &p[1..];
        }
        Some(PathBuf::from(p))
    } else {
        Some(PathBuf::from(s))
    }
}

pub fn path_to_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !s.starts_with('/') {
        out.push('/');
    }
    for c in s.chars() {
        match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '/' | '-' | '_' | '.' | '~' | ':' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{:02X}", b));
                }
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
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
pub fn key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

pub fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte range of the identifier at (or just before) an offset.
pub fn word_at(text: &str, offset: usize) -> Option<(usize, usize)> {
    let offset = offset.min(text.len());
    let mut s = offset;
    while s > 0 {
        let c = text[..s].chars().next_back().unwrap();
        if !is_ident_char(c) {
            break;
        }
        s -= c.len_utf8();
    }
    let mut e = offset;
    while e < text.len() {
        let c = text[e..].chars().next().unwrap();
        if !is_ident_char(c) {
            break;
        }
        e += c.len_utf8();
    }
    (e > s).then_some((s, e))
}

/// Prefix match, or camel humps ("AUR" matches "AppUserRepository").
pub fn matches(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if name.get(..query.len()).map_or(false, |p| p.eq_ignore_ascii_case(query)) {
        return true;
    }
    let q: Vec<char> = query.chars().collect();
    if !q[0].is_uppercase() {
        return false;
    }
    let mut qi = 0;
    for c in name.chars() {
        if qi < q.len() && c == q[qi] {
            qi += 1;
        } else if c.is_uppercase() && qi < q.len() && q[qi].is_uppercase() {
            return false;
        }
    }
    qi == q.len()
}

/// Whether `word` occurs in `text` as a whole identifier.
pub fn contains_word(text: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(word) {
        let s = from + i;
        let e = s + word.len();
        let before = text[..s].chars().next_back().map_or(false, is_ident_char);
        let after = text[e..].chars().next().map_or(false, is_ident_char);
        if !before && !after {
            return true;
        }
        from = e;
    }
    false
}

/// Small stable hash for cache folder names.
pub fn hash_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}
