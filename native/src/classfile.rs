//! Class file reader: the declarations only (names, descriptors, generic signatures,
//! parameter names), no bytecode. Also reads ct.sym's `.sig` files, which use the same format.

pub struct RawMember {
    pub access: u16,
    pub name: String,
    pub desc: String,
    pub signature: Option<String>,
    pub param_names: Vec<String>,
    /// Checked exceptions a method declares (internal names).
    pub throws: Vec<String>,
}

pub struct RawClass {
    pub access: u16,
    pub name: String,
    pub super_name: Option<String>,
    pub interfaces: Vec<String>,
    pub signature: Option<String>,
    pub fields: Vec<RawMember>,
    pub methods: Vec<RawMember>,
    /// (inner binary name, outer binary name, access) of member classes.
    pub inner: Vec<(String, Option<String>, u16)>,
}

pub const ACC_PUBLIC: u16 = 0x0001;
pub const ACC_PRIVATE: u16 = 0x0002;
pub const ACC_PROTECTED: u16 = 0x0004;
pub const ACC_STATIC: u16 = 0x0008;
pub const ACC_FINAL: u16 = 0x0010;
pub const ACC_SYNTHETIC: u16 = 0x1000;
pub const ACC_BRIDGE: u16 = 0x0040;
pub const ACC_VARARGS: u16 = 0x0080;
pub const ACC_INTERFACE: u16 = 0x0200;
pub const ACC_ABSTRACT: u16 = 0x0400;
pub const ACC_ANNOTATION: u16 = 0x2000;
pub const ACC_ENUM: u16 = 0x4000;

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn u1(&mut self) -> Option<u8> {
        let v = *self.b.get(self.i)?;
        self.i += 1;
        Some(v)
    }
    fn u2(&mut self) -> Option<u16> {
        let s = self.b.get(self.i..self.i + 2)?;
        self.i += 2;
        Some(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u4(&mut self) -> Option<u32> {
        let s = self.b.get(self.i..self.i + 4)?;
        self.i += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.i..self.i + n)?;
        self.i += n;
        Some(s)
    }
}

/// Not class-file flags: set on fields and methods marked `@Deprecated` (bits that
/// fields and methods never use).
pub const ACC_X_DEPRECATED: u16 = 0x8000;
pub const ACC_X_REMOVAL: u16 = 0x2000;

enum Cp {
    None,
    Utf8(String),
    Class(u16),
    Int(i32),
}

fn cp_utf(cp: &[Cp], i: u16) -> Option<&str> {
    match cp.get(i as usize)? {
        Cp::Utf8(s) => Some(s),
        _ => None,
    }
}

fn skip_element_value(a: &mut Reader) -> Option<()> {
    match a.u1()? {
        b'e' => {
            a.u2()?;
            a.u2()?;
        }
        b'@' => skip_annotation(a)?,
        b'[' => {
            for _ in 0..a.u2()? {
                skip_element_value(a)?;
            }
        }
        _ => {
            a.u2()?;
        }
    }
    Some(())
}

fn skip_annotation(a: &mut Reader) -> Option<()> {
    a.u2()?;
    for _ in 0..a.u2()? {
        a.u2()?;
        skip_element_value(a)?;
    }
    Some(())
}

/// The deprecation flags a RuntimeVisibleAnnotations attribute gives.
fn deprecation(a: &mut Reader, cp: &[Cp]) -> Option<u16> {
    let mut flags = 0;
    for _ in 0..a.u2()? {
        let ty = cp_utf(cp, a.u2()?).unwrap_or("");
        let is_dep = ty == "Ljava/lang/Deprecated;";
        if is_dep {
            flags |= ACC_X_DEPRECATED;
        }
        for _ in 0..a.u2()? {
            let name = cp_utf(cp, a.u2()?).unwrap_or("");
            if is_dep && name == "forRemoval" {
                let tag = a.u1()?;
                let idx = a.u2()?;
                if tag == b'Z' && matches!(cp.get(idx as usize), Some(Cp::Int(v)) if *v != 0) {
                    flags |= ACC_X_REMOVAL;
                }
            } else {
                skip_element_value(a)?;
            }
        }
    }
    Some(flags)
}

pub fn parse(bytes: &[u8]) -> Option<RawClass> {
    let mut r = Reader { b: bytes, i: 0 };
    if r.u4()? != 0xCAFE_BABE {
        return None;
    }
    r.u2()?;
    r.u2()?;
    let n = r.u2()? as usize;
    let mut cp: Vec<Cp> = Vec::with_capacity(n);
    cp.push(Cp::None);
    let mut k = 1;
    while k < n {
        let tag = r.u1()?;
        match tag {
            1 => {
                let len = r.u2()? as usize;
                let s = r.bytes(len)?;
                cp.push(Cp::Utf8(String::from_utf8_lossy(s).into_owned()));
            }
            7 => cp.push(Cp::Class(r.u2()?)),
            3 => cp.push(Cp::Int(r.u4()? as i32)),
            4 => {
                r.u4()?;
                cp.push(Cp::None);
            }
            5 | 6 => {
                r.u4()?;
                r.u4()?;
                cp.push(Cp::None);
                cp.push(Cp::None);
                k += 1;
            }
            8 | 16 | 19 | 20 => {
                r.u2()?;
                cp.push(Cp::None);
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                r.u4()?;
                cp.push(Cp::None);
            }
            15 => {
                r.bytes(3)?;
                cp.push(Cp::None);
            }
            _ => return None,
        }
        k += 1;
    }
    let utf = |i: u16| -> Option<String> {
        match cp.get(i as usize)? {
            Cp::Utf8(s) => Some(s.clone()),
            _ => None,
        }
    };
    let class = |i: u16| -> Option<String> {
        match cp.get(i as usize)? {
            Cp::Class(u) => utf(*u),
            _ => None,
        }
    };
    let access = r.u2()?;
    let name = class(r.u2()?)?;
    let sup = r.u2()?;
    let super_name = if sup == 0 { None } else { class(sup) };
    let ni = r.u2()?;
    let mut interfaces = Vec::new();
    for _ in 0..ni {
        if let Some(c) = class(r.u2()?) {
            interfaces.push(c);
        }
    }
    let members = |r: &mut Reader, methods: bool| -> Option<Vec<RawMember>> {
        let count = r.u2()?;
        let mut out = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let mut access = r.u2()?;
            let name = utf(r.u2()?)?;
            let desc = utf(r.u2()?)?;
            let mut signature = None;
            let mut param_names = Vec::new();
            let mut throws = Vec::new();
            let mut lvt: Vec<(u16, String)> = Vec::new();
            let na = r.u2()?;
            for _ in 0..na {
                let an = utf(r.u2()?).unwrap_or_default();
                let len = r.u4()? as usize;
                let body = r.bytes(len)?;
                let mut a = Reader { b: body, i: 0 };
                match an.as_str() {
                    "Signature" => signature = a.u2().and_then(&utf),
                    "Deprecated" => access |= ACC_X_DEPRECATED,
                    "RuntimeVisibleAnnotations" => access |= deprecation(&mut a, &cp).unwrap_or(0),
                    "Exceptions" if methods => {
                        let c = a.u2().unwrap_or(0);
                        for _ in 0..c {
                            if let Some(t) = a.u2().and_then(&class) {
                                throws.push(t);
                            }
                        }
                    }
                    "MethodParameters" if methods => {
                        let c = a.u1().unwrap_or(0);
                        for _ in 0..c {
                            let ni = a.u2().unwrap_or(0);
                            a.u2();
                            param_names.push(if ni == 0 { String::new() } else { utf(ni).unwrap_or_default() });
                        }
                    }
                    "Code" if methods => {
                        a.u2();
                        a.u2();
                        let code_len = a.u4().unwrap_or(0) as usize;
                        a.bytes(code_len);
                        let ex = a.u2().unwrap_or(0) as usize;
                        a.bytes(ex * 8);
                        let ca = a.u2().unwrap_or(0);
                        for _ in 0..ca {
                            let can = a.u2().and_then(&utf).unwrap_or_default();
                            let clen = a.u4().unwrap_or(0) as usize;
                            let Some(cb) = a.bytes(clen) else { break };
                            if can == "LocalVariableTable" {
                                let mut l = Reader { b: cb, i: 0 };
                                let n = l.u2().unwrap_or(0);
                                for _ in 0..n {
                                    let (Some(start), Some(_), Some(ni), Some(_), Some(slot)) = (l.u2(), l.u2(), l.u2(), l.u2(), l.u2()) else { break };
                                    if start == 0 {
                                        if let Some(nm) = utf(ni) {
                                            lvt.push((slot, nm));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if methods && param_names.is_empty() && !lvt.is_empty() {
                // parameters are the first slots (after `this`); long and double take two
                let mut slot = if access & ACC_STATIC != 0 { 0 } else { 1 };
                for p in descriptor_params(&desc) {
                    match lvt.iter().find(|(s, _)| *s == slot) {
                        Some((_, nm)) => param_names.push(nm.clone()),
                        None => {
                            param_names.clear();
                            break;
                        }
                    }
                    slot += if p == "J" || p == "D" { 2 } else { 1 };
                }
            }
            out.push(RawMember { access, name, desc, signature, param_names, throws });
        }
        Some(out)
    };
    let fields = members(&mut r, false)?;
    let methods = members(&mut r, true)?;
    let mut signature = None;
    let mut inner = Vec::new();
    let na = r.u2().unwrap_or(0);
    for _ in 0..na {
        let Some(an) = r.u2() else { break };
        let an = utf(an).unwrap_or_default();
        let Some(len) = r.u4() else { break };
        let Some(body) = r.bytes(len as usize) else { break };
        let mut a = Reader { b: body, i: 0 };
        match an.as_str() {
            "Signature" => signature = a.u2().and_then(&utf),
            "InnerClasses" => {
                let c = a.u2().unwrap_or(0);
                for _ in 0..c {
                    let (Some(ic), Some(oc), Some(_), Some(fl)) = (a.u2(), a.u2(), a.u2(), a.u2()) else { break };
                    if let Some(icn) = class(ic) {
                        let ocn = if oc == 0 { None } else { class(oc) };
                        inner.push((icn, ocn, fl));
                    }
                }
            }
            _ => {}
        }
    }
    Some(RawClass { access, name, super_name, interfaces, signature, fields, methods, inner })
}

/// The parameter descriptors of a method descriptor, e.g. `(ILjava/lang/String;[J)V` -> I, Ljava/lang/String;, [J.
pub fn descriptor_params(desc: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = desc.as_bytes();
    let mut i = 1;
    while i < b.len() && b[i] != b')' {
        let start = i;
        while b[i] == b'[' {
            i += 1;
        }
        if b[i] == b'L' {
            while i < b.len() && b[i] != b';' {
                i += 1;
            }
        }
        i += 1;
        out.push(&desc[start..i.min(desc.len())]);
    }
    out
}
