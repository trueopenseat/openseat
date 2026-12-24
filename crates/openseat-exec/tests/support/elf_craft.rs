//! A writer of ELF64 files for tests: the headers are laid out by hand, so
//! that a test can make a file no compiler makes.

#![allow(dead_code)]

/// Where the crafted file is in memory: an address is this and the offset.
pub const BASE: u64 = 0x1_0000;

/// What a crafted ELF64 file holds.
#[derive(Clone)]
pub struct Craft<'a> {
    pub class64: bool,
    pub little: bool,
    pub e_type: u16,
    pub machine: u16,
    pub entry: u64,
    pub interp: Option<&'a str>,
    pub needed: &'a [&'a str],
    pub glibc: &'a [&'a str],
    pub defines: &'a [&'a str],
}

/// Where the parts of a crafted file are.
#[derive(Clone, Copy, Debug)]
pub struct Places {
    /// The program headers, in the order `PT_PHDR`, `PT_LOAD`, `PT_INTERP`
    /// and `PT_DYNAMIC` of those there are. A file with a loader has a
    /// `PT_PHDR`, as linkers write it.
    pub own: u64,
    pub load: u64,
    pub interp: u64,
    pub dynamic_header: u64,
    pub strtab: u64,
    pub dynamic: u64,
    pub verneed: u64,
    /// The end of what is mapped; the section headers follow.
    pub end: u64,
}

impl Craft<'static> {
    pub fn x86_64_dyn() -> Self {
        Craft {
            class64: true,
            little: true,
            e_type: 3,
            machine: 62,
            entry: 0x1_1040,
            interp: Some("/lib64/ld-linux-x86-64.so.2"),
            needed: &[],
            glibc: &[],
            defines: &[],
        }
    }

    pub fn x86_64_exec() -> Self {
        Craft {
            e_type: 2,
            entry: 0x40_1000,
            interp: None,
            ..Self::x86_64_dyn()
        }
    }
}

pub fn u16le(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn u32le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn u64le(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Overwrites the bytes at `at`.
pub fn put(file: &mut [u8], at: u64, bytes: &[u8]) {
    let at = at as usize;
    file[at..at + bytes.len()].copy_from_slice(bytes);
}

pub fn elf_hash(name: &str) -> u32 {
    let mut h: u32 = 0;
    for b in name.bytes() {
        h = (h << 4).wrapping_add(u32::from(b));
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// One program header, whose size in memory is its size in the file.
pub fn program_header(kind: u32, offset: u64, address: u64, size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    u32le(&mut out, kind);
    u32le(&mut out, 4);
    for v in [offset, address, address, size, size, 1] {
        u64le(&mut out, v);
    }
    out
}

pub fn craft(c: &Craft) -> Vec<u8> {
    crafted(c).0
}

pub fn crafted(c: &Craft) -> (Vec<u8>, Places) {
    // The string table: a NUL, then every name.
    let mut strtab = vec![0u8];
    let name = |text: &str, strtab: &mut Vec<u8>| -> u32 {
        let at = strtab.len() as u32;
        strtab.extend_from_slice(text.as_bytes());
        strtab.push(0);
        at
    };
    let needed: Vec<u32> = c.needed.iter().map(|n| name(n, &mut strtab)).collect();
    let libc_file = name("libc.so.6", &mut strtab);
    let glibc: Vec<u32> = c.glibc.iter().map(|n| name(n, &mut strtab)).collect();
    let defines: Vec<u32> = c.defines.iter().map(|n| name(n, &mut strtab)).collect();

    let has_dynamic = c.e_type == 3 || c.interp.is_some();
    let phnum = 1 + 2 * u16::from(c.interp.is_some()) + u16::from(has_dynamic);
    let own = 64;
    let load = own + if c.interp.is_some() { 56 } else { 0 };
    let interp_header = load + 56;
    let dynamic_header = interp_header + if c.interp.is_some() { 56 } else { 0 };
    let mut at = 64 + 56 * u64::from(phnum);
    let interp_at = at;
    let interp_len = c.interp.map_or(0, |i| i.len() as u64 + 1);
    at += interp_len;
    let strtab_at = at;
    at += strtab.len() as u64;
    at = at.next_multiple_of(8);
    let dynamic_at = at;
    // The needed names, the two tables' places and the end.
    let entries = needed.len() as u64 + 2 + u64::from(!glibc.is_empty());
    let dynamic_len = 16 * entries;
    at += dynamic_len;

    let mut verneed = Vec::new();
    if !glibc.is_empty() {
        u16le(&mut verneed, 1);
        u16le(&mut verneed, glibc.len() as u16);
        u32le(&mut verneed, libc_file);
        u32le(&mut verneed, 16);
        u32le(&mut verneed, 0);
        for (i, (n, text)) in glibc.iter().zip(c.glibc).enumerate() {
            u32le(&mut verneed, elf_hash(text));
            u16le(&mut verneed, 0);
            u16le(&mut verneed, 2 + i as u16);
            u32le(&mut verneed, *n);
            u32le(&mut verneed, if i + 1 == glibc.len() { 0 } else { 16 });
        }
    }
    let mut verdef = Vec::new();
    if !defines.is_empty() {
        u16le(&mut verdef, 1);
        u16le(&mut verdef, 0);
        u16le(&mut verdef, 1);
        u16le(&mut verdef, defines.len() as u16);
        u32le(&mut verdef, elf_hash(c.defines[0]));
        u32le(&mut verdef, 20);
        u32le(&mut verdef, 0);
        for (i, n) in defines.iter().enumerate() {
            u32le(&mut verdef, *n);
            u32le(&mut verdef, if i + 1 == defines.len() { 0 } else { 8 });
        }
    }
    let verneed_at = at;
    at += verneed.len() as u64;
    let verdef_at = at;
    at += verdef.len() as u64;
    at = at.next_multiple_of(8);
    let shoff = at;

    // Sections: null, dynstr, dynamic, then the two version tables.
    let mut sections: Vec<[u64; 8]> = vec![[0; 8]];
    // type, offset, size, link, info, entsize
    let row = |ty: u32, off: u64, size: u64, link: u32, info: u32, ent: u64| -> [u64; 8] {
        [
            u64::from(ty),
            0,
            0,
            off,
            size,
            u64::from(link),
            u64::from(info),
            ent,
        ]
    };
    sections.push(row(3, strtab_at, strtab.len() as u64, 0, 0, 0));
    sections.push(row(6, dynamic_at, dynamic_len, 1, 0, 16));
    if !verneed.is_empty() {
        sections.push(row(0x6fff_fffe, verneed_at, verneed.len() as u64, 1, 1, 0));
    }
    if !verdef.is_empty() {
        sections.push(row(0x6fff_fffd, verdef_at, verdef.len() as u64, 1, 1, 0));
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"\x7fELF");
    out.push(if c.class64 { 2 } else { 1 });
    out.push(if c.little { 1 } else { 2 });
    out.push(1);
    out.extend_from_slice(&[0; 9]);
    u16le(&mut out, c.e_type);
    u16le(&mut out, c.machine);
    u32le(&mut out, 1);
    u64le(&mut out, c.entry);
    u64le(&mut out, 64);
    u64le(&mut out, shoff);
    u32le(&mut out, 0);
    u16le(&mut out, 64);
    u16le(&mut out, 56);
    u16le(&mut out, phnum);
    u16le(&mut out, 64);
    u16le(&mut out, sections.len() as u16);
    // The section names are all empty: the string table is its own names.
    u16le(&mut out, 1);
    if c.interp.is_some() {
        out.extend(program_header(6, 64, BASE + 64, 56 * u64::from(phnum)));
    }
    // One segment holds everything before the section headers.
    out.extend(program_header(1, 0, BASE, shoff));
    if c.interp.is_some() {
        out.extend(program_header(3, interp_at, BASE + interp_at, interp_len));
    }
    if has_dynamic {
        out.extend(program_header(
            2,
            dynamic_at,
            BASE + dynamic_at,
            dynamic_len,
        ));
    }
    if let Some(interp) = c.interp {
        out.extend_from_slice(interp.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(&strtab);
    out.resize(dynamic_at as usize, 0);
    let mut entry = |tag: u64, value: u64| {
        u64le(&mut out, tag);
        u64le(&mut out, value);
    };
    for n in &needed {
        entry(1, u64::from(*n));
    }
    entry(5, BASE + strtab_at);
    if !verneed.is_empty() {
        entry(0x6fff_fffe, BASE + verneed_at);
    }
    entry(0, 0);
    out.extend_from_slice(&verneed);
    out.extend_from_slice(&verdef);
    out.resize(shoff as usize, 0);
    for s in &sections {
        // name, type, flags, addr, offset, size, link, info, addralign, entsize
        u32le(&mut out, 0);
        u32le(&mut out, s[0] as u32);
        u64le(&mut out, 0);
        u64le(&mut out, 0);
        u64le(&mut out, s[3]);
        u64le(&mut out, s[4]);
        u32le(&mut out, s[5] as u32);
        u32le(&mut out, s[6] as u32);
        u64le(&mut out, 8);
        u64le(&mut out, s[7]);
    }
    let places = Places {
        own,
        load,
        interp: interp_header,
        dynamic_header,
        strtab: strtab_at,
        dynamic: dynamic_at,
        verneed: verneed_at,
        end: shoff,
    };
    (out, places)
}
