use super::*;
use std::cell::Cell;
use std::rc::Rc;

/// What a crafted ELF64 file holds. The writer lays out the headers by hand.
#[derive(Clone)]
struct Craft<'a> {
    class64: bool,
    little: bool,
    e_type: u16,
    machine: u16,
    entry: u64,
    interp: Option<&'a str>,
    needed: &'a [&'a str],
    glibc: &'a [&'a str],
    defines: &'a [&'a str],
}

impl Craft<'static> {
    fn x86_64_dyn() -> Self {
        Craft {
            class64: true,
            little: true,
            e_type: 3,
            machine: 62,
            entry: 0x1040,
            interp: Some("/lib64/ld-linux-x86-64.so.2"),
            needed: &[],
            glibc: &[],
            defines: &[],
        }
    }

    fn x86_64_exec() -> Self {
        Craft {
            e_type: 2,
            entry: 0x40_1000,
            interp: None,
            ..Self::x86_64_dyn()
        }
    }
}

fn u16le(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u32le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u64le(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn elf_hash(name: &str) -> u32 {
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

fn craft(c: &Craft) -> Vec<u8> {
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

    let phnum: u16 = if c.interp.is_some() { 1 } else { 0 };
    let mut at = 64 + 56 * u64::from(phnum);
    let interp_at = at;
    let interp_len = c.interp.map_or(0, |i| i.len() as u64 + 1);
    at += interp_len;
    let strtab_at = at;
    at += strtab.len() as u64;
    at = at.next_multiple_of(8);
    let dynamic_at = at;
    let dynamic_len = 16 * (needed.len() as u64 + 1);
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
    if let Some(interp) = c.interp {
        u32le(&mut out, 3);
        u32le(&mut out, 4);
        u64le(&mut out, interp_at);
        u64le(&mut out, interp_at);
        u64le(&mut out, interp_at);
        u64le(&mut out, interp.len() as u64 + 1);
        u64le(&mut out, interp.len() as u64 + 1);
        u64le(&mut out, 1);
        out.extend_from_slice(interp.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(&strtab);
    out.resize(dynamic_at as usize, 0);
    for n in &needed {
        u64le(&mut out, 1);
        u64le(&mut out, u64::from(*n));
    }
    u64le(&mut out, 0);
    u64le(&mut out, 0);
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
    out
}

#[test]
fn a_crafted_program_is_read_with_its_linking_libraries_and_glibc() {
    let f = read_bytes(&craft(&Craft {
        interp: Some("/lib64/ld-linux-x86-64.so.2"),
        needed: &["libc.so.6", "libm.so.6"],
        glibc: &["GLIBC_2.17", "GLIBC_2.34", "GLIBC_2.2.5"],
        ..Craft::x86_64_dyn()
    }))
    .unwrap();
    assert_eq!((f.machine, f.arch), (62, Some("x86_64")));
    assert_eq!(
        f.linking,
        Linking::Dynamic {
            interpreter: "/lib64/ld-linux-x86-64.so.2".into()
        }
    );
    assert_eq!(f.needed, ["libc.so.6", "libm.so.6"]);
    assert_eq!(
        f.glibc_needed,
        Some(GlibcVersion {
            major: 2,
            minor: 34
        })
    );
    assert_eq!(
        read_bytes(&craft(&Craft::x86_64_exec())).unwrap().linking,
        Linking::Static
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            interp: None,
            ..Craft::x86_64_dyn()
        }))
        .unwrap()
        .linking,
        Linking::StaticPie
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            machine: 183,
            ..Craft::x86_64_exec()
        }))
        .unwrap()
        .arch,
        Some("aarch64")
    );
}

#[test]
fn what_is_not_a_program_is_named() {
    assert_eq!(read_bytes(b""), Err(ElfRefusal::Empty));
    assert_eq!(
        read_bytes(b"version https://git-lfs.github.com/spec/v1\noid sha256:ab\nsize 9\n"),
        Err(ElfRefusal::LfsPointer)
    );
    assert_eq!(read_bytes(b"#!/bin/sh\necho hi\n"), Err(ElfRefusal::Script));
    assert_eq!(
        read_bytes(&craft(&Craft {
            class64: false,
            ..Craft::x86_64_exec()
        })),
        Err(ElfRefusal::Not64Bit)
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            little: false,
            ..Craft::x86_64_exec()
        })),
        Err(ElfRefusal::BigEndian)
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            e_type: 1,
            ..Craft::x86_64_exec()
        })),
        Err(ElfRefusal::ObjectFile)
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            e_type: 4,
            ..Craft::x86_64_exec()
        })),
        Err(ElfRefusal::Core)
    );
    assert_eq!(
        read_bytes(&craft(&Craft {
            entry: 0,
            ..Craft::x86_64_exec()
        })),
        Err(ElfRefusal::NoEntry)
    );
    assert_eq!(
        read_bytes(&craft(&Craft::x86_64_dyn())[..40]),
        Err(ElfRefusal::Truncated)
    );
    assert_eq!(read_bytes(b"MZ\x90\x00"), Err(ElfRefusal::NotElf));
    for refusal in [
        ElfRefusal::Empty,
        ElfRefusal::LfsPointer,
        ElfRefusal::Script,
    ] {
        assert!(refusal.says().ends_with('.'));
    }
}

struct Xorshift(u64);
impl Xorshift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[test]
fn every_mutation_of_a_crafted_header_is_read_or_refused_and_never_panics() {
    let files = [
        craft(&Craft {
            needed: &["libc.so.6", "libm.so.6"],
            glibc: &["GLIBC_2.17", "GLIBC_2.34", "GLIBC_2.2.5"],
            ..Craft::x86_64_dyn()
        }),
        craft(&Craft::x86_64_exec()),
        craft(&Craft {
            interp: None,
            ..Craft::x86_64_dyn()
        }),
        craft(&Craft {
            machine: 183,
            ..Craft::x86_64_exec()
        }),
        craft(&Craft {
            e_type: 3,
            defines: &["GLIBC_2.2.5", "GLIBC_2.39"],
            ..Craft::x86_64_dyn()
        }),
        craft(&Craft {
            class64: false,
            ..Craft::x86_64_exec()
        }),
        craft(&Craft {
            e_type: 1,
            ..Craft::x86_64_exec()
        }),
        craft(&Craft {
            entry: 0,
            ..Craft::x86_64_exec()
        }),
    ];
    let mut rng = Xorshift(0x5eed);
    for file in &files {
        for len in 0..=file.len() {
            let _ = read_bytes(&file[..len]);
            let _ = glibc_defined(&file[..len]);
        }
        for i in 0..file.len().min(4096) {
            for set in [0x00, 0xff, !file[i]] {
                let mut copy = file.clone();
                copy[i] = set;
                let _ = read_bytes(&copy);
                let _ = glibc_defined(&copy);
            }
        }
        for _ in 0..2_500 {
            let mut copy = file.clone();
            if rng.next().is_multiple_of(4) {
                let at = (rng.next() as usize) % (copy.len() - 8);
                copy[at..at + 8].copy_from_slice(&rng.next().to_le_bytes());
            } else {
                for _ in 0..=(rng.next() % 8) {
                    let at = (rng.next() as usize) % copy.len();
                    copy[at] = rng.next() as u8;
                }
            }
            let _ = read_bytes(&copy);
            let _ = glibc_defined(&copy);
        }
    }
}

/// A reader that counts the bytes it hands out.
struct Counting<R> {
    inner: R,
    bytes: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn a_large_file_is_read_by_its_headers_only() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big");
    let mut file = std::fs::File::create(&path).unwrap();
    let bytes = craft(&Craft {
        needed: &["libc.so.6"],
        glibc: &["GLIBC_2.34"],
        ..Craft::x86_64_dyn()
    });
    assert!(bytes.len() < 4096);
    file.write_all(&bytes).unwrap();
    file.set_len(64 * 1024 * 1024).unwrap();
    drop(file);

    let count = Rc::new(Cell::new(0));
    let reader = Counting {
        inner: std::fs::File::open(&path).unwrap(),
        bytes: count.clone(),
    };
    let facts = read_reader(reader, u64::MAX).unwrap();
    assert_eq!(facts.size, 64 * 1024 * 1024);
    assert_eq!(facts.needed, ["libc.so.6"]);
    assert!(count.get() < 1024 * 1024, "read {} bytes", count.get());

    let max = 1024 * 1024;
    let count = Rc::new(Cell::new(0));
    let reader = Counting {
        inner: std::fs::File::open(&path).unwrap(),
        bytes: count.clone(),
    };
    assert_eq!(
        read_reader(reader, max).unwrap_err(),
        ElfRefusal::TooLarge {
            size: 64 * 1024 * 1024,
            max
        }
    );
    assert_eq!(count.get(), 0);
    assert_eq!(
        read_file(&path, max),
        Err(ElfRefusal::TooLarge {
            size: 64 * 1024 * 1024,
            max
        })
    );
    assert!(read_file(&path, u64::MAX).is_ok());

    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(read_file(&link, u64::MAX), Err(ElfRefusal::NotRegular));
    assert_eq!(read_file(dir.path(), u64::MAX), Err(ElfRefusal::NotRegular));
}

#[test]
fn glibc_versions_parse_and_print() {
    assert_eq!(
        parse("GLIBC_2.39"),
        Some(GlibcVersion {
            major: 2,
            minor: 39
        })
    );
    assert_eq!(
        parse("2.17"),
        Some(GlibcVersion {
            major: 2,
            minor: 17
        })
    );
    assert_eq!(
        parse("GLIBC_2.2.5"),
        Some(GlibcVersion { major: 2, minor: 2 })
    );
    assert_eq!(parse("GLIBC_PRIVATE"), None);
    assert_eq!(parse("2"), None);
    assert_eq!(parse("2.x"), None);
    assert_eq!(
        GlibcVersion {
            major: 2,
            minor: 39
        }
        .to_string(),
        "2.39"
    );
    assert!(
        GlibcVersion { major: 2, minor: 9 }
            < GlibcVersion {
                major: 2,
                minor: 10
            }
    );
}

#[test]
fn the_tables_of_architectures_are_fixed() {
    for (machine, arch) in [
        (62, "x86_64"),
        (183, "aarch64"),
        (243, "riscv64"),
        (21, "powerpc64"),
        (22, "s390x"),
        (258, "loongarch64"),
    ] {
        assert_eq!(arch_name(machine), Some(arch));
        assert!(glibc_loader(arch).is_some());
    }
    assert_eq!(arch_name(3), None);
    assert_eq!(
        library_dirs("x86_64"),
        [
            "/lib/x86_64-linux-gnu",
            "/usr/lib/x86_64-linux-gnu",
            "/lib64",
            "/usr/lib64",
            "/lib",
            "/usr/lib"
        ]
    );
    assert_eq!(library_dirs("powerpc64")[0], "/lib/powerpc64le-linux-gnu");
}

#[test]
fn the_highest_defined_glibc_version_is_the_librarys() {
    let lib = craft(&Craft {
        e_type: 3,
        defines: &["GLIBC_2.2.5", "GLIBC_2.39", "GLIBC_2.4", "GLIBC_PRIVATE"],
        ..Craft::x86_64_dyn()
    });
    assert_eq!(
        glibc_defined(&lib),
        Some(GlibcVersion {
            major: 2,
            minor: 39
        })
    );
    assert_eq!(glibc_defined(&craft(&Craft::x86_64_exec())), None);
}

#[test]
fn the_sandboxs_libc_is_found_in_the_library_directories() {
    let lib = craft(&Craft {
        e_type: 3,
        defines: &["GLIBC_2.2.5", "GLIBC_2.39", "GLIBC_2.4", "GLIBC_PRIVATE"],
        ..Craft::x86_64_dyn()
    });
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("lib/x86_64-linux-gnu");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("libc.so.6"), &lib).unwrap();
    assert_eq!(
        sandbox_glibc(root.path(), "x86_64"),
        Some((
            dir.join("libc.so.6"),
            GlibcVersion {
                major: 2,
                minor: 39
            }
        ))
    );
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(sandbox_glibc(empty.path(), "x86_64"), None);

    // An absolute link resolves inside the root, not on the host.
    let linked = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(linked.path().join("usr/lib")).unwrap();
    std::fs::create_dir_all(linked.path().join("lib")).unwrap();
    std::fs::write(linked.path().join("usr/lib/libc-real.so"), &lib).unwrap();
    std::os::unix::fs::symlink("/usr/lib/libc-real.so", linked.path().join("lib/libc.so.6"))
        .unwrap();
    assert_eq!(
        sandbox_glibc(linked.path(), "x86_64").map(|(_, v)| v),
        Some(GlibcVersion {
            major: 2,
            minor: 39
        })
    );

    // A library with no GLIBC definition (musl) gives none.
    let musl = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(musl.path().join("lib")).unwrap();
    std::fs::write(
        musl.path().join("lib/libc.so.6"),
        craft(&Craft::x86_64_dyn()),
    )
    .unwrap();
    assert_eq!(sandbox_glibc(musl.path(), "x86_64"), None);

    // The host itself.
    let host_has = library_dirs(std::env::consts::ARCH)
        .iter()
        .any(|d| Path::new(d).join("libc.so.6").exists());
    let host = matches!(std::env::consts::ARCH, "x86_64" | "aarch64") && host_has;
    if host && let Some((_, v)) = sandbox_glibc(Path::new("/"), std::env::consts::ARCH) {
        assert!(
            v >= GlibcVersion {
                major: 2,
                minor: 17
            }
        );
    }
}

#[test]
fn the_running_test_program_is_read_as_a_real_program() {
    let me = std::env::current_exe().unwrap();
    let f = read_file(&me, u64::MAX).unwrap();
    assert_eq!(f.arch, Some(std::env::consts::ARCH));
    assert!(f.size > 0);
    if let Linking::Dynamic { interpreter } = &f.linking {
        assert!(interpreter.starts_with('/'));
        assert!(!f.needed.is_empty());
    }
}

fn libc_with(version: &str) -> Vec<u8> {
    craft(&Craft {
        e_type: 3,
        defines: &["GLIBC_2.2.5", version],
        ..Craft::x86_64_dyn()
    })
}

#[test]
fn a_directory_link_with_an_absolute_target_is_followed_inside_the_root() {
    // `/usr/lib64` exists on many hosts: the root's own copy must win.
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("usr/lib64")).unwrap();
    std::fs::write(
        root.path().join("usr/lib64/libc.so.6"),
        libc_with("GLIBC_2.31"),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/lib64", root.path().join("lib64")).unwrap();
    assert_eq!(
        sandbox_glibc(root.path(), "x86_64").map(|(_, v)| v),
        Some(GlibcVersion {
            major: 2,
            minor: 31
        })
    );
}

#[test]
fn a_relative_link_that_climbs_stays_inside_the_root() {
    let outer = tempfile::tempdir().unwrap();
    // A library outside the root that a climbing link would reach.
    std::fs::create_dir_all(outer.path().join("lib")).unwrap();
    std::fs::write(outer.path().join("lib/libc.so.6"), libc_with("GLIBC_2.40")).unwrap();
    let root = outer.path().join("sandbox");
    std::fs::create_dir_all(root.join("lib")).unwrap();
    std::os::unix::fs::symlink("../../../../lib/libc.so.6", root.join("lib/libc.so.6")).unwrap();
    assert_eq!(sandbox_glibc(&root, "x86_64"), None);
    // The same link, with the root's own library where it lands.
    std::fs::write(root.join("lib/libc-real.so"), libc_with("GLIBC_2.33")).unwrap();
    std::fs::remove_file(root.join("lib/libc.so.6")).unwrap();
    std::os::unix::fs::symlink("../../../../lib/libc-real.so", root.join("lib/libc.so.6")).unwrap();
    assert_eq!(
        sandbox_glibc(&root, "x86_64").map(|(_, v)| v),
        Some(GlibcVersion {
            major: 2,
            minor: 33
        })
    );
}

#[test]
fn a_link_loop_gives_none() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("lib")).unwrap();
    std::os::unix::fs::symlink("libc.so.6", root.path().join("lib/libc.so.6")).unwrap();
    assert_eq!(sandbox_glibc(root.path(), "x86_64"), None);
}
