//! Builds small, valid PE images and version resources byte by byte, so the parser
//! is tested against known layouts without checking binaries into the repository.
//!
//! Layout: headers in the first 0x400 bytes (e_lfanew 0x80), then the sections that
//! are present, in the order `.text`, `.idata`, `.edata`, `.rsrc`, each 0x200-aligned
//! in the file and 0x1000-aligned in memory, starting at RVA 0x1000.

use crate::pe::PeFormat;

const FILE_ALIGN: usize = 0x200;
const HEADERS: usize = 0x400;
const NT: usize = 0x80;

/// An export for [`PeBuilder::exports`].
pub enum Export {
    /// Name and code RVA.
    Code(&'static str, u32),
    /// Name and `DLL.Function` it forwards to.
    Forward(&'static str, &'static str),
}

type Library<'a> = (&'a str, &'a [Option<&'a str>]);

pub struct PeBuilder<'a> {
    format: PeFormat,
    machine: u16,
    dll: bool,
    sections: bool,
    text: Vec<u8>,
    imports: &'a [Library<'a>],
    delay_imports: &'a [Library<'a>],
    exports: Option<(&'a str, &'a [Export])>,
    version: Option<Vec<u8>>,
}

fn put_u16(buf: &mut [u8], at: usize, value: u16) {
    buf[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], at: usize, value: u64) {
    buf[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn align(n: usize, to: usize) -> usize {
    n.div_ceil(to) * to
}

/// Appends a NUL-terminated string, padded to an even length; returns its offset.
fn push_str(buf: &mut Vec<u8>, text: &str) -> usize {
    let at = buf.len();
    buf.extend_from_slice(text.as_bytes());
    buf.push(0);
    if !buf.len().is_multiple_of(2) {
        buf.push(0);
    }
    at
}

impl<'a> PeBuilder<'a> {
    pub fn new(format: PeFormat, machine: u16) -> Self {
        Self {
            format,
            machine,
            dll: false,
            sections: true,
            text: vec![0xc3],
            imports: &[],
            delay_imports: &[],
            exports: None,
            version: None,
        }
    }

    pub fn dll(mut self) -> Self {
        self.dll = true;
        self
    }

    pub fn no_sections(mut self) -> Self {
        self.sections = false;
        self
    }

    pub fn text(mut self, code: &[u8]) -> Self {
        self.text = code.to_vec();
        self
    }

    /// Each library with its functions: `Some(name)` by name (hint = position),
    /// `None` by ordinal (position + 1).
    pub fn imports(mut self, libraries: &'a [Library<'a>]) -> Self {
        self.imports = libraries;
        self
    }

    pub fn delay_imports(mut self, libraries: &'a [Library<'a>]) -> Self {
        self.delay_imports = libraries;
        self
    }

    /// Exports, which must be in name order; ordinals start at 1.
    pub fn exports(mut self, dll_name: &'a str, exports: &'a [Export]) -> Self {
        self.exports = Some((dll_name, exports));
        self
    }

    /// A `VS_VERSIONINFO` resource, as [`version_resource`] makes.
    pub fn version(mut self, resource: Vec<u8>) -> Self {
        self.version = Some(resource);
        self
    }

    fn thunk_size(&self) -> usize {
        match self.format {
            PeFormat::Pe32 => 4,
            PeFormat::Pe32Plus => 8,
        }
    }

    fn put_thunk(&self, buf: &mut [u8], at: usize, value: u64) {
        match self.format {
            PeFormat::Pe32 => put_u32(buf, at, value as u32),
            PeFormat::Pe32Plus => put_u64(buf, at, value),
        }
    }

    fn ordinal_flag(&self) -> u64 {
        match self.format {
            PeFormat::Pe32 => 0x8000_0000,
            PeFormat::Pe32Plus => 1 << 63,
        }
    }

    /// Writes one lookup table and its copy (the address table) for `functions`,
    /// with hint/name entries appended to `buf`.
    fn thunk_tables(
        &self,
        buf: &mut Vec<u8>,
        base: u32,
        lookup: usize,
        address: usize,
        functions: &[Option<&str>],
    ) {
        for (i, function) in functions.iter().enumerate() {
            let value = match function {
                Some(name) => {
                    let at = buf.len();
                    buf.extend_from_slice(&(i as u16).to_le_bytes());
                    push_str(buf, name);
                    u64::from(base) + at as u64
                }
                None => self.ordinal_flag() | (i as u64 + 1),
            };
            let size = self.thunk_size();
            self.put_thunk(buf, lookup + i * size, value);
            self.put_thunk(buf, address + i * size, value);
        }
    }

    /// `.idata` at `base`: import descriptors first (so tests can find them at the
    /// section's start), then the delay-load descriptors, then tables and names.
    /// Returns the bytes and the two directories' ranges.
    fn idata(&self, base: u32) -> (Vec<u8>, (u32, u32), (u32, u32)) {
        let t = self.thunk_size();
        let mut pos = (self.imports.len() + 1) * 20;
        let mut tables = Vec::new();
        for (_, functions) in self.imports {
            let lookup = pos;
            pos += (functions.len() + 1) * t;
            tables.push((lookup, pos));
            pos += (functions.len() + 1) * t;
        }
        let delay_at = pos;
        let delay_size = if self.delay_imports.is_empty() {
            0
        } else {
            (self.delay_imports.len() + 1) * 32
        };
        pos += delay_size;
        let mut delay_tables = Vec::new();
        for (_, functions) in self.delay_imports {
            let names = pos;
            pos += (functions.len() + 1) * t;
            let addresses = pos;
            pos += (functions.len() + 1) * t;
            let handle = pos;
            pos += 8;
            delay_tables.push((names, addresses, handle));
        }
        let mut buf = vec![0u8; pos];
        let rva = |at: usize| base + at as u32;

        for (i, ((name, functions), (lookup, address))) in
            self.imports.iter().zip(&tables).enumerate()
        {
            let name_at = push_str(&mut buf, name);
            let d = i * 20;
            put_u32(&mut buf, d, rva(*lookup));
            put_u32(&mut buf, d + 12, rva(name_at));
            put_u32(&mut buf, d + 16, rva(*address));
            self.thunk_tables(&mut buf, base, *lookup, *address, functions);
        }
        for (i, ((name, functions), (names, addresses, handle))) in
            self.delay_imports.iter().zip(&delay_tables).enumerate()
        {
            let name_at = push_str(&mut buf, name);
            let d = delay_at + i * 32;
            put_u32(&mut buf, d, 1); // RVA-based
            put_u32(&mut buf, d + 4, rva(name_at));
            put_u32(&mut buf, d + 8, rva(*handle));
            put_u32(&mut buf, d + 12, rva(*addresses));
            put_u32(&mut buf, d + 16, rva(*names));
            self.thunk_tables(&mut buf, base, *names, *addresses, functions);
        }
        let imports = if self.imports.is_empty() {
            (0, 0)
        } else {
            (base, ((self.imports.len() + 1) * 20) as u32)
        };
        let delay = if self.delay_imports.is_empty() {
            (0, 0)
        } else {
            (rva(delay_at), delay_size as u32)
        };
        (buf, imports, delay)
    }

    /// `.edata` at `base`; the whole section is the export directory, so forwarder
    /// strings fall inside it as the format requires.
    fn edata(base: u32, dll_name: &str, exports: &[Export]) -> Vec<u8> {
        let n = exports.len();
        let functions = 40;
        let names = functions + n * 4;
        let ordinals = names + n * 4;
        let mut buf = vec![0u8; ordinals + n * 2];
        let rva = |at: usize| base + at as u32;
        let name_at = push_str(&mut buf, dll_name);
        put_u32(&mut buf, 12, rva(name_at));
        put_u32(&mut buf, 16, 1); // ordinal base
        put_u32(&mut buf, 20, n as u32);
        put_u32(&mut buf, 24, n as u32);
        put_u32(&mut buf, 28, rva(functions));
        put_u32(&mut buf, 32, rva(names));
        put_u32(&mut buf, 36, rva(ordinals));
        for (i, export) in exports.iter().enumerate() {
            let (name, target) = match export {
                Export::Code(name, address) => (name, *address),
                Export::Forward(name, to) => (name, rva(push_str(&mut buf, to))),
            };
            let name_at = push_str(&mut buf, name);
            put_u32(&mut buf, functions + i * 4, target);
            put_u32(&mut buf, names + i * 4, rva(name_at));
            put_u16(&mut buf, ordinals + i * 2, i as u16);
        }
        buf
    }

    /// `.rsrc` at `base`: type 16 > name 1 > language 0x409 > the resource.
    fn rsrc(base: u32, version: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x58];
        let table = |buf: &mut Vec<u8>, at: usize, id: u32, target: u32| {
            put_u16(buf, at + 14, 1); // one id entry
            put_u32(buf, at + 16, id);
            put_u32(buf, at + 20, target);
        };
        table(&mut buf, 0, 16, 0x8000_0000 | 0x18);
        table(&mut buf, 0x18, 1, 0x8000_0000 | 0x30);
        table(&mut buf, 0x30, 0x409, 0x48);
        put_u32(&mut buf, 0x48, base + 0x58);
        put_u32(&mut buf, 0x4c, version.len() as u32);
        buf.extend_from_slice(version);
        buf
    }

    pub fn build(&self) -> Vec<u8> {
        let wide = self.format == PeFormat::Pe32Plus;
        let optional_size = if wide { 240 } else { 224 };

        // Sections and the data directories that point into them.
        let mut sections: Vec<(&str, Vec<u8>, u32)> = Vec::new();
        let mut directories = [(0u32, 0u32); 16];
        if self.sections {
            let next_rva = |list: &Vec<(&str, Vec<u8>, u32)>| 0x1000 * (list.len() as u32 + 1);
            sections.push((".text", self.text.clone(), 0x6000_0020));
            if !self.imports.is_empty() || !self.delay_imports.is_empty() {
                let base = next_rva(&sections);
                let (data, imports, delay) = self.idata(base);
                directories[1] = imports;
                directories[13] = delay;
                sections.push((".idata", data, 0xc000_0040));
            }
            if let Some((name, exports)) = self.exports {
                let base = next_rva(&sections);
                let data = Self::edata(base, name, exports);
                directories[0] = (base, data.len() as u32);
                sections.push((".edata", data, 0x4000_0040));
            }
            if let Some(version) = &self.version {
                let base = next_rva(&sections);
                let data = Self::rsrc(base, version);
                directories[2] = (base, data.len() as u32);
                sections.push((".rsrc", data, 0x4000_0040));
            }
        }

        let mut out = vec![0u8; HEADERS];
        out[..2].copy_from_slice(b"MZ");
        put_u32(&mut out, 0x3c, NT as u32);
        out[NT..NT + 4].copy_from_slice(b"PE\0\0");
        let fh = NT + 4;
        put_u16(&mut out, fh, self.machine);
        put_u16(&mut out, fh + 2, sections.len() as u16);
        put_u16(&mut out, fh + 16, optional_size as u16);
        let mut characteristics = 0x0002u16; // executable image
        if !wide {
            characteristics |= 0x0100; // 32-bit machine
        }
        if self.dll {
            characteristics |= 0x2000;
        }
        put_u16(&mut out, fh + 18, characteristics);

        let oh = fh + 20;
        let size_of_image = 0x1000 * (sections.len() as u32 + 1);
        put_u16(&mut out, oh, if wide { 0x20b } else { 0x10b });
        put_u32(&mut out, oh + 16, 0x1000); // entry point
        if wide {
            put_u64(&mut out, oh + 24, 0x1_8000_0000);
        } else {
            put_u32(&mut out, oh + 28, 0x1000_0000);
        }
        put_u32(&mut out, oh + 32, 0x1000); // section alignment
        put_u32(&mut out, oh + 36, FILE_ALIGN as u32);
        put_u16(&mut out, oh + 40, 6); // OS version
        put_u16(&mut out, oh + 48, 6); // subsystem version
        put_u32(&mut out, oh + 56, size_of_image);
        put_u32(&mut out, oh + 60, HEADERS as u32);
        put_u16(&mut out, oh + 68, 3); // console subsystem
        put_u16(&mut out, oh + 70, if wide { 0x0160 } else { 0x0140 });
        let directory_count = if wide { oh + 108 } else { oh + 92 };
        put_u32(&mut out, directory_count, 16);
        for (i, (address, size)) in directories.iter().enumerate() {
            put_u32(&mut out, directory_count + 4 + i * 8, *address);
            put_u32(&mut out, directory_count + 8 + i * 8, *size);
        }

        let table = oh + optional_size;
        let mut raw = HEADERS;
        for (i, (name, data, flags)) in sections.iter().enumerate() {
            let h = table + i * 40;
            out[h..h + name.len()].copy_from_slice(name.as_bytes());
            let raw_size = align(data.len().max(1), FILE_ALIGN);
            put_u32(&mut out, h + 8, data.len() as u32);
            put_u32(&mut out, h + 12, 0x1000 * (i as u32 + 1));
            put_u32(&mut out, h + 16, raw_size as u32);
            put_u32(&mut out, h + 20, raw as u32);
            put_u32(&mut out, h + 36, *flags);
            raw += raw_size;
        }
        for (_, data, _) in &sections {
            let start = out.len();
            out.extend_from_slice(data);
            out.resize(start + align(data.len().max(1), FILE_ALIGN), 0);
        }
        out
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// One `VS_VERSIONINFO`-style block: header, key, value, children.
fn block(key: &str, text: bool, value: &[u8], value_length: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut buf = vec![0u8; 6];
    put_u16(&mut buf, 2, value_length);
    put_u16(&mut buf, 4, u16::from(text));
    buf.extend_from_slice(&utf16(key));
    pad4(&mut buf);
    buf.extend_from_slice(value);
    for child in children {
        pad4(&mut buf);
        buf.extend_from_slice(child);
    }
    let length = buf.len() as u16;
    put_u16(&mut buf, 0, length);
    buf
}

/// A `VS_VERSIONINFO` resource with the given versions and one `040904B0` string
/// table; the file type is DLL.
pub fn version_resource(
    file: (u16, u16, u16, u16),
    product: (u16, u16, u16, u16),
    strings: &[(&str, &str)],
) -> Vec<u8> {
    let halves = |v: (u16, u16, u16, u16)| {
        (
            (u32::from(v.0) << 16) | u32::from(v.1),
            (u32::from(v.2) << 16) | u32::from(v.3),
        )
    };
    let (file_ms, file_ls) = halves(file);
    let (product_ms, product_ls) = halves(product);
    let fixed: Vec<u8> = [
        0xFEEF_04BD,
        0x0001_0000,
        file_ms,
        file_ls,
        product_ms,
        product_ls,
        0x3f,
        0,
        0x0004_0004,
        2,
        0,
        0,
        0,
    ]
    .iter()
    .flat_map(|d: &u32| d.to_le_bytes())
    .collect();
    let entries: Vec<Vec<u8>> = strings
        .iter()
        .map(|(key, value)| {
            let chars = value.encode_utf16().count() as u16 + 1;
            block(key, true, &utf16(value), chars, &[])
        })
        .collect();
    let table = block("040904B0", true, &[], 0, &entries);
    let string_info = block("StringFileInfo", true, &[], 0, &[table]);
    block(
        "VS_VERSION_INFO",
        false,
        &fixed,
        fixed.len() as u16,
        &[string_info],
    )
}
