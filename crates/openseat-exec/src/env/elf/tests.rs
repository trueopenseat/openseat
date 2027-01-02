use super::*;
use elf_craft::{BASE, Craft, Places, craft, crafted, program_header, put};
use std::cell::Cell;
use std::rc::Rc;

#[path = "../../../tests/support/elf_craft.rs"]
pub(crate) mod elf_craft;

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

/// The C library of an image is the image's: definitions that lead to
/// themselves again and again, each with the most names there can be, are
/// not read for ever.
#[test]
fn definitions_without_an_end_are_not_read_for_ever() {
    // Each of many definitions has the same name 65,535 times.
    let size = 1usize << 20;
    let mut file = craft(&Craft {
        e_type: 3,
        defines: &["GLIBC_2.39"],
        ..Craft::x86_64_dyn()
    });
    let section = |file: &[u8]| {
        let at = u64_at(file, 40).unwrap() as usize;
        let count = u16_at(file, 60).unwrap() as usize;
        (0..count)
            .map(|n| at + 64 * n)
            .find(|at| u32_at(file, at + 4) == Some(0x6fff_fffd))
            .unwrap()
    };
    let header = section(&file);
    let from = file.len().next_multiple_of(8);
    file.resize(from + size, 0);
    put(&mut file, header as u64 + 24, &(from as u64).to_le_bytes());
    put(&mut file, header as u64 + 32, &(size as u64).to_le_bytes());
    // vd_version, vd_flags, vd_ndx and vd_cnt; vd_hash, vd_aux and vd_next;
    // vda_name and vda_next, which leads to itself.
    let mut row = Vec::new();
    for v in [1u16, 0, 0, 0xffff] {
        row.extend(v.to_le_bytes());
    }
    for v in [0u32, 20, 28, 1, 0] {
        row.extend(v.to_le_bytes());
    }
    let started = std::time::Instant::now();
    for n in 0..size / row.len() {
        put(&mut file, (from + n * row.len()) as u64, &row);
    }
    let _ = glibc_defined(&file);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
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

/// A dynamic program with two libraries and three versions.
fn dynamic() -> (Vec<u8>, Places) {
    crafted(&Craft {
        needed: &["libc.so.6", "libm.so.6"],
        glibc: &["GLIBC_2.17", "GLIBC_2.34", "GLIBC_2.2.5"],
        ..Craft::x86_64_dyn()
    })
}

fn v(minor: u32) -> Option<GlibcVersion> {
    Some(GlibcVersion { major: 2, minor })
}

/// The place of the entry `n` of the dynamic table: two needed names, the
/// strings, the version needs, the end.
fn entry(places: &Places, n: u64) -> u64 {
    places.dynamic + 16 * n
}

/// The file with a new segment at its end that holds `table` as the dynamic
/// table, at an address of its own.
fn with_table(table: &[u8]) -> Vec<u8> {
    let (mut file, places) = dynamic();
    file.resize(file.len().next_multiple_of(4096), 0);
    let at = file.len() as u64;
    file.extend_from_slice(table);
    let address = 0x100_0000;
    let header = program_header(1, at, address, table.len() as u64);
    put(
        &mut file,
        places.dynamic_header + 16,
        &address.to_le_bytes(),
    );
    add_header(&mut file, &header);
    file
}

/// Adds a program header: the table is moved to the file's end, in a
/// segment of its own, as `patchelf` does.
fn add_header(file: &mut Vec<u8>, header: &[u8]) {
    let count = u16::from_le_bytes([file[56], file[57]]);
    let mut table = file[64..64 + 56 * usize::from(count)].to_vec();
    table.extend_from_slice(header);
    file.resize(file.len().next_multiple_of(4096), 0);
    let at = file.len() as u64;
    // The new segment keeps the first one's distance to its address.
    let size = table.len() as u64 + 56;
    table.extend(program_header(1, at, BASE + at, size));
    // What the file says of the table's own address moves with it.
    if table[..4] == elf::PT_PHDR.to_le_bytes() {
        put(&mut table, 16, &(BASE + at).to_le_bytes());
    }
    file.extend_from_slice(&table);
    put(file, 32, &at.to_le_bytes());
    put(file, 56, &(count + 2).to_le_bytes());
}

fn pairs(entries: &[(u64, u64)]) -> Vec<u8> {
    let bytes = |(tag, value): &(u64, u64)| [tag.to_le_bytes(), value.to_le_bytes()].concat();
    entries.iter().flat_map(bytes).collect()
}

#[test]
fn a_program_without_section_headers_shows_what_it_needs() {
    let (file, places) = dynamic();
    let whole = read_bytes(&file).unwrap();
    assert_eq!(whole.needed, ["libc.so.6", "libm.so.6"]);
    assert_eq!(whole.glibc_needed, v(34));
    // No section headers, as `strip --strip-section-headers` leaves it.
    let mut stripped = file[..places.end as usize].to_vec();
    put(&mut stripped, 40, &0u64.to_le_bytes());
    put(&mut stripped, 60, &0u32.to_le_bytes());
    let facts = read_bytes(&stripped).unwrap();
    assert_eq!(facts.needed, whole.needed);
    assert_eq!(facts.glibc_needed, whole.glibc_needed);
    // Section headers that say there is nothing, and some that are nowhere.
    let mut empty = file.clone();
    empty[places.end as usize..].fill(0);
    let mut nowhere = file.clone();
    put(&mut nowhere, 40, &u64::MAX.to_le_bytes());
    for false_ones in [empty, nowhere] {
        assert_eq!(read_bytes(&false_ones).unwrap().needed, whole.needed);
    }
}

#[test]
fn a_dynamic_table_that_points_outside_the_file_is_truncated() {
    let (file, places) = dynamic();
    let strings = entry(&places, 2) + 8;
    let versions = entry(&places, 3) + 8;
    let end = BASE + places.end;
    for outside in [0, BASE - 1, end, end + 4096, u64::MAX, u64::MAX - 4] {
        for (what, at) in [
            ("strings", strings),
            ("versions", versions),
            ("the table itself", places.dynamic_header + 16),
            ("a name", places.dynamic + 8),
        ] {
            // The name at 0 is the empty one, which is there.
            if (what, outside) == ("a name", 0) {
                continue;
            }
            let mut bad = file.clone();
            put(&mut bad, at, &outside.to_le_bytes());
            assert_eq!(
                read_bytes(&bad),
                Err(ElfRefusal::Truncated),
                "{what} at {outside:#x}"
            );
        }
    }
    // The chains of the version needs: a step out of the file, and a name.
    let need = places.verneed;
    for (what, at) in [
        ("the first version", need + 8),
        ("the next library", need + 12),
        ("a version's name", need + 16 + 8),
        ("the next version", need + 16 + 12),
    ] {
        let mut bad = file.clone();
        put(&mut bad, at, &u32::MAX.to_le_bytes());
        assert_eq!(read_bytes(&bad), Err(ElfRefusal::Truncated), "{what}");
    }
    // A version table of another layout.
    let mut bad = file.clone();
    put(&mut bad, need, &2u16.to_le_bytes());
    assert_eq!(read_bytes(&bad), Err(ElfRefusal::Truncated));
}

#[test]
fn the_tables_of_a_program_are_bounded() {
    let (_, places) = dynamic();
    let strings = BASE + places.strtab;
    // The end is the last entry that is looked at, or one too late.
    for (entries, fine) in [(4096, true), (4097, false)] {
        let mut table = vec![(1, 1), (5, strings)];
        table.resize(entries - 1, (0x1234, 0));
        table.push((0, 0));
        let read = read_bytes(&with_table(&pairs(&table)));
        assert_eq!(read.is_ok(), fine, "{entries}: {read:?}");
    }
    // A table with no end, up to the end of its segment.
    let open = pairs(&[(1, 1), (5, strings)]);
    assert_eq!(read_bytes(&with_table(&open)), Err(ElfRefusal::Truncated));
    // A chain of versions that goes on: each step is one into the next.
    for (steps, fine) in [(4095u32, true), (4096, false)] {
        let mut table = pairs(&[(5, strings), (0x6fff_fffe, 0x100_0040), (0, 0), (0, 0)]);
        table.extend([1, 0, 1, 0]);
        for value in [0, 16, 0] {
            table.extend(u32::to_le_bytes(value));
        }
        for step in 1..=steps {
            let next = if step == steps { 0 } else { 16 };
            for value in [0, 0, 1, next] {
                table.extend(u32::to_le_bytes(value));
            }
        }
        let read = read_bytes(&with_table(&table));
        assert_eq!(read.is_ok(), fine, "{steps}: {read:?}");
    }
    // A name of 1,024 bytes, one more, and one with no end.
    for (length, ended, fine) in [(1024, true, true), (1025, true, false), (100, false, false)] {
        let mut table = pairs(&[(1, 0), (5, 0x100_0030), (0, 0)]);
        table.extend(vec![b'a'; length]);
        if ended {
            table.push(0);
        }
        let read = read_bytes(&with_table(&table));
        assert_eq!(read.is_ok(), fine, "{length} {ended}: {read:?}");
    }
}

/// The loader finds the tables by address and by their own ends. What a
/// file says beside that must hide nothing.
#[test]
fn a_program_cannot_show_the_hub_less_than_the_loader() {
    let (file, places) = dynamic();
    let same = |file: &[u8], what: &str| {
        let facts = read_bytes(file).unwrap_or_else(|e| panic!("{what}: {e:?}"));
        assert_eq!(facts.needed, ["libc.so.6", "libm.so.6"], "{what}");
        assert_eq!(facts.glibc_needed, v(34), "{what}");
    };
    let refused = |file: &[u8], what: &str| {
        assert_eq!(read_bytes(file), Err(ElfRefusal::Truncated), "{what}");
    };
    let header = places.dynamic_header;
    // The dynamic header's offset and sizes, which no loader uses.
    let mut lies = file.clone();
    put(&mut lies, header + 8, &places.end.to_le_bytes());
    same(&lies, "the offset of the dynamic table");
    let mut lies = file.clone();
    put(&mut lies, header + 32, &[0; 16]);
    same(&lies, "the size of the dynamic table");
    // The counts of the version needs, which the loader does not use.
    let mut lies = file.clone();
    put(&mut lies, places.verneed + 2, &0u16.to_le_bytes());
    same(&lies, "the count of the versions");
    // The last of two tables of strings is the loader's.
    let strings = BASE + places.strtab;
    let twice = pairs(&[(5, strings + 3), (1, 1), (5, strings), (0, 0)]);
    assert_eq!(
        read_bytes(&with_table(&twice)).unwrap().needed,
        ["libc.so.6"]
    );
    // A filter's library is loaded too.
    let filter = pairs(&[(0x7fff_ffff, 1), (5, strings), (0, 0)]);
    assert_eq!(
        read_bytes(&with_table(&filter)).unwrap().needed,
        ["libc.so.6"]
    );
    // No dynamic table, or two.
    let mut none = file.clone();
    put(&mut none, header, &0u32.to_le_bytes());
    refused(&none, "no dynamic table");
    let mut two = file.clone();
    let second = program_header(2, 0, BASE + places.dynamic, 16);
    add_header(&mut two, &second);
    refused(&two, "two dynamic tables");
    // Another segment over the page of the tables, before or after them.
    for start in [BASE, BASE + 4095, BASE - 1] {
        let mut over = file.clone();
        add_header(&mut over, &program_header(1, 0, start, 16));
        refused(&over, "a second segment in the page");
    }
    let mut beside = file.clone();
    add_header(&mut beside, &program_header(1, 0, BASE - 4096, 4096));
    same(&beside, "a segment that ends where the page begins");
    // One that covers all of it: which of the two is there, no table says.
    let mut twin = file.clone();
    add_header(&mut twin, &program_header(1, 0, BASE, places.end));
    refused(&twin, "a second segment over the whole");
    // A table of program headers that memory does not have, or has at
    // another place than the loader is told.
    let mut moved = file.clone();
    add_header(&mut moved, &program_header(4, 0, 0, 0));
    let table = u64::from_le_bytes(moved[32..40].try_into().unwrap());
    let own = table + 56 * 5;
    same(&moved, "a table in a segment of its own");
    let mut unmapped = moved.clone();
    put(&mut unmapped, own, &0u32.to_le_bytes());
    refused(&unmapped, "a table that is not mapped");
    let mut elsewhere = moved.clone();
    put(&mut elsewhere, own + 16, &0x900_0000u64.to_le_bytes());
    refused(&elsewhere, "a table the older kernels do not find");
}

/// The kernel tells the loader where the program headers are, and the
/// loader counts from there, by `PT_PHDR`, to the dynamic table.
#[test]
fn a_program_cannot_send_the_loader_to_another_dynamic_table() {
    let (file, places) = dynamic();
    let refused = |file: &[u8], what: &str| {
        assert_eq!(read_bytes(file), Err(ElfRefusal::Truncated), "{what}");
    };
    // At a fixed place too: the loader still takes the distance.
    for (e_type, kind) in [(2u16, "fixed"), (3, "not fixed")] {
        let mut file = file.clone();
        put(&mut file, 16, &e_type.to_le_bytes());
        assert_eq!(read_bytes(&file).unwrap().needed.len(), 2, "{kind}");
        for address in [0, BASE, BASE + 64 - 16, BASE + 64 + 4096, u64::MAX] {
            let mut lies = file.clone();
            put(&mut lies, places.own + 16, &address.to_le_bytes());
            refused(&lies, &format!("{kind}: its own address {address:#x}"));
        }
        // The loader has not met it when it comes to the dynamic table.
        let mut late = file.clone();
        let own = place_of(&file, places.own);
        let table = place_of(&file, places.dynamic_header);
        put(&mut late, places.own, &table);
        put(&mut late, places.dynamic_header, &own);
        refused(&late, &format!("{kind}: after the dynamic table"));
        // Two, of which the loader takes the last: also when both are true.
        let mut two = file.clone();
        add_header(&mut two, &program_header(4, 0, 0, 0));
        let at = u64::from_le_bytes(two[32..40].try_into().unwrap());
        let own = place_of(&two, at);
        put(&mut two, at + 56 * 2, &own);
        put(&mut two, at + 56 * 4, &place_of(&file, places.interp));
        refused(&two, &format!("{kind}: two of them"));
    }
    // Without one the loader takes the addresses as they are: right for a
    // program at a fixed place, and no start for another.
    let mut none = file.clone();
    put(&mut none, places.own, &4u32.to_le_bytes());
    refused(&none, "no address of its own");
    put(&mut none, 16, &2u16.to_le_bytes());
    assert_eq!(
        read_bytes(&none).unwrap().needed,
        ["libc.so.6", "libm.so.6"]
    );
}

/// The program header at `at`.
fn place_of(file: &[u8], at: u64) -> Vec<u8> {
    file[at as usize..at as usize + 56].to_vec()
}

/// Real programs whose headers send the loader to another dynamic table
/// than the one they name, started under this machine's kernel and loader.
/// `ld.so --list` does not find what they load: it maps the file itself.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod under_the_real_loader {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The entries of the dynamic table whose value is an address, which the
    /// loader moves with the program.
    const ADDRESSES: [u64; 15] = [
        3,
        5,
        6,
        7,
        12,
        13,
        23,
        25,
        26,
        36,
        0x6fff_fef5,
        0x6fff_fff0,
        0x6fff_fffc,
        0x6fff_fffe,
        0x6fff_fef6,
    ];
    /// Where the test puts the table that the headers name.
    const NAMED: u64 = 0x100_0000;

    fn at(row: &[u8], place: usize) -> u64 {
        u64::from_le_bytes(row[place..place + 8].try_into().unwrap())
    }

    /// What is wrong with a program that is made here.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Lie {
        /// Nothing: its headers name the table with the hidden library.
        None,
        /// `PT_PHDR` gives another address than the headers have.
        OwnAddress,
        /// A second segment holds the headers, at another address.
        SecondHolder,
    }

    /// `true` of this machine with two dynamic tables: its own, and one that
    /// also needs the library `hidden`. The loader reads the second one.
    /// Gives the file and the name of that library, a text the program has.
    fn program(lie: Lie) -> (Vec<u8>, String) {
        const SHIFT: u64 = 0x1000_0000;
        let mut file = std::fs::read("/usr/bin/true").unwrap();
        let headers = at(&file, 32) as usize;
        let count = usize::from(u16::from_le_bytes([file[56], file[57]]));
        let mut rows: Vec<Vec<u8>> = file[headers..headers + 56 * count]
            .chunks_exact(56)
            .map(<[u8]>::to_vec)
            .collect();
        let kind = |row: &[u8]| u32::from_le_bytes(row[..4].try_into().unwrap());

        // Its own table, the strings of it, and the first of them.
        let dynamic = rows.iter().find(|row| kind(row) == elf::PT_DYNAMIC);
        let mut own: Vec<(u64, u64)> = file[at(dynamic.unwrap(), 8) as usize..]
            .chunks_exact(16)
            .map(|entry| (at(entry, 0), at(entry, 8)))
            .take_while(|(tag, _)| *tag != 0)
            .collect();
        own.push((0, 0));
        let strings = own.iter().find(|(tag, _)| *tag == 5).unwrap().1;
        let load = rows.iter().find(|row| {
            kind(row) == elf::PT_LOAD && (at(row, 16)..at(row, 16) + at(row, 32)).contains(&strings)
        });
        let load = load.unwrap();
        let text = &file[(strings - at(load, 16) + at(load, 8)) as usize + 1..];
        let end = text.iter().position(|b| *b == 0).unwrap();
        let hidden = String::from_utf8(text[..end].to_vec()).unwrap();

        // With a lie the loader takes every address `shift` further on, so
        // the second table's are that much less.
        let shift = if lie == Lie::None { 0 } else { SHIFT };
        let mut second = vec![(1, 1)];
        second.extend(own.iter().map(|&(tag, value)| {
            let moved = ADDRESSES.contains(&tag);
            (tag, value.wrapping_sub(if moved { shift } else { 0 }))
        }));

        // Three headers no loader needs make room for the new segments.
        rows.retain(|row| {
            !matches!(
                kind(row),
                elf::PT_NOTE | elf::PT_GNU_PROPERTY | elf::PT_GNU_EH_FRAME
            )
        });
        let mut segment = |address: u64, table: &[(u64, u64)]| {
            file.resize(file.len().next_multiple_of(4096), 0);
            let (offset, table) = (file.len() as u64, pairs(table));
            file.extend_from_slice(&table);
            program_header(1, offset, address, table.len() as u64)
        };
        let mut new = vec![segment(
            NAMED,
            if lie == Lie::None { &second } else { &own },
        )];
        if lie != Lie::None {
            new.push(segment(NAMED + shift, &second));
        }
        if lie == Lie::SecondHolder {
            let first = program_header(1, 0, shift, 4096);
            new.insert(1, first);
        }
        for row in &mut new {
            // Readable and writable: the loader writes into its table.
            row[4] = 6;
            row[48..56].copy_from_slice(&4096u64.to_le_bytes());
        }
        for row in &mut rows {
            let address = match kind(row) {
                elf::PT_DYNAMIC => NAMED,
                elf::PT_LOAD => continue,
                // So that the loader finds these where they are.
                _ if lie == Lie::OwnAddress => at(row, 16).wrapping_sub(shift),
                _ => continue,
            };
            put(row, 16, &address.to_le_bytes());
        }
        rows.extend(new);
        assert!(rows.len() <= count, "no room for the segments");
        rows.resize(count, vec![0; 56]);
        file[headers..headers + 56 * count].copy_from_slice(&rows.concat());
        (file, hidden)
    }

    /// The libraries the loader takes for the file, started as a program.
    fn loaded(file: &[u8]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("program");
        std::fs::write(&path, file).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(&path)
            .env_clear()
            .env("LD_TRACE_LOADED_OBJECTS", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect()
    }

    #[test]
    fn a_real_program_is_shown_with_all_its_loader_loads_or_refused() {
        let (honest, hidden) = program(Lie::None);
        assert!(loaded(&honest).contains(&hidden));
        assert_eq!(read_bytes(&honest).unwrap().needed[0], hidden);

        // Its headers name a table without the library, and it is loaded.
        let (lying, hidden) = program(Lie::OwnAddress);
        assert!(loaded(&lying).contains(&hidden));
        assert_eq!(read_bytes(&lying), Err(ElfRefusal::Truncated));

        // Here kernels before 5.18 take the table that is named.
        let (lying, _) = program(Lie::SecondHolder);
        assert!(!loaded(&lying).is_empty());
        assert_eq!(read_bytes(&lying), Err(ElfRefusal::Truncated));
    }
}

/// Linux 5.18 and later take the last segment that holds the program
/// headers, not the first.
#[test]
fn each_segment_that_holds_the_program_headers_counts() {
    let (file, places) = dynamic();
    let own = |file: &[u8]| u64::from_le_bytes(file[32..40].try_into().unwrap());
    // The segment that `add_header` makes holds the whole table; one more
    // segment comes after it.
    let with = |offset: u64, address: u64, size: u64| {
        let mut file = file.clone();
        add_header(&mut file, &program_header(4, 0, 0, 0));
        let at = own(&file);
        let spare = program_header(1, at + offset, address, size);
        let last = place_of(&file, at + 56 * 5);
        put(&mut file, at + 56 * 4, &last);
        put(&mut file, at + 56 * 5, &spare);
        read_bytes(&file)
    };
    assert_eq!(places.own, 64);
    let whole = 56 * 6;
    with(whole - 8, 0x900_0000, 8).expect("a segment that begins after the table's start");
    for (what, size) in [("all of the table", whole), ("its first bytes", 8)] {
        assert_eq!(
            with(0, 0x900_0000, size),
            Err(ElfRefusal::Truncated),
            "{what}"
        );
    }
}

#[test]
fn what_is_needed_of_glibc_and_is_no_version_is_named() {
    let read = |glibc: &[&str]| {
        let facts = read_bytes(&craft(&Craft {
            glibc,
            ..Craft::x86_64_dyn()
        }))
        .unwrap();
        (facts.glibc_needed, facts.glibc_unknown)
    };
    let known = "GLIBC_2.17";
    assert_eq!(read(&[known, "GLIBC_ABI_DT_RELR"]), (v(36), None));
    assert_eq!(read(&["GLIBC_ABI_DT_RELR", "GLIBC_2.38"]), (v(38), None));
    for unknown in [
        "GLIBC_PRIVATE",
        "GLIBC_2.99x",
        "GLIBC_",
        "GLIBC_2",
        "GLIBC_2.1234567890",
        "GLIBC_ABI_DT_RELR2",
    ] {
        for order in [[known, unknown], [unknown, known]] {
            assert_eq!(read(&order), (v(17), Some(unknown.into())));
        }
    }
    // The versions of other libraries are not glibc's.
    assert_eq!(read(&["GCC_3.0", known, "OPENSSL_3.0.0"]), (v(17), None));
    // One marked weak is not asked for.
    let (mut file, places) = crafted(&Craft {
        glibc: &[known, "GLIBC_2.99", "GLIBC_PRIVATE"],
        ..Craft::x86_64_dyn()
    });
    for row in [1, 2] {
        let flags = places.verneed + 16 + 16 * row + 4;
        put(&mut file, flags, &2u16.to_le_bytes());
    }
    let facts = read_bytes(&file).unwrap();
    assert_eq!((facts.glibc_needed, facts.glibc_unknown), (v(17), None));
}

/// A file that is longer each time its end is looked for.
struct Growing(std::io::Cursor<Vec<u8>>);

impl Read for Growing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for Growing {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let end = self.0.seek(pos)?;
        if matches!(pos, SeekFrom::End(_)) {
            self.0.get_mut().extend([0; 4096]);
        }
        Ok(end)
    }
}

/// The limit was compared with the size of before.
#[test]
fn a_file_that_grows_after_it_was_measured_is_refused() {
    let file = craft(&Craft::x86_64_exec());
    let max = file.len() as u64;
    let read = read_reader(Growing(std::io::Cursor::new(file)), max);
    let Err(ElfRefusal::Unreadable(why)) = read else {
        panic!("{read:?}");
    };
    assert_eq!(why, "its size changed while it was read");
}

/// Files put together from parts that fit each other often enough to come
/// far: segments that overlap or not, `PT_PHDR`, a dynamic table and version
/// needs, with places and figures at and beside the limits.
#[test]
fn a_file_of_any_structure_is_read_or_refused_and_never_panics() {
    let mut rng = Xorshift(0xf11e);
    let (mut read, mut dynamic) = (0, 0);
    let odds: Vec<u64> = (0..40).collect();
    for _ in 0..40_000 {
        let mut pick = |from: &[u64]| from[(rng.next() % from.len() as u64) as usize];
        let count = pick(&[1, 3, 4, 5, 8]);
        let (table, names) = (64 + 56 * count, 64 + 56 * count + 32);
        let (entries, needs) = (names + 32, names + 32 + 16 * 6);
        let size = needs + 16 * 6;
        let near = [0, 1, 64, table, names, entries, needs, size, 4096, u64::MAX];
        let mut file = vec![0u8; size as usize];
        file[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
        put(&mut file, 16, &(pick(&[2, 3, 3]) as u16).to_le_bytes());
        put(&mut file, 24, &1u64.to_le_bytes());
        put(
            &mut file,
            32,
            &pick(&[64, 64, 64, 64, 64, 64, 8]).to_le_bytes(),
        );
        put(&mut file, 54, &56u16.to_le_bytes());
        put(&mut file, 56, &(count as u16).to_le_bytes());
        file[table as usize..][..3].copy_from_slice(b"/l\0");
        file[names as usize..][..23].copy_from_slice(b"\0libc.so.6\0GLIBC_2.34\0\0");
        for n in 0..count {
            let kind = [6, 1, 3, 2, 1].get(n as usize).copied().unwrap_or(1);
            let kind = pick(&[kind, kind, kind, kind, kind, 1, 2, 3, 6]);
            let whole = [(0, size), (64, 56 * count), (table, 3), (entries, 96)];
            let at = [1, 6, 3, 2].iter().position(|k| *k == kind).unwrap();
            let (mut offset, mut length) = whole[at];
            // A second segment is in most files a page of its own.
            let mut address = BASE + offset + if n > 3 && kind == 1 { n << 20 } else { 0 };
            match pick(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]) {
                0 => offset = pick(&near),
                1 => length = pick(&near),
                2 => address = pick(&near).wrapping_add(BASE),
                3 => address = address.wrapping_sub(pick(&near)),
                _ => {}
            }
            let header = program_header(kind as u32, offset, address, length);
            put(&mut file, 64 + 56 * n, &header);
        }
        let tags = [1u64, 5, 0x6fff_fffe, 0x7fff_ffff, 0, 7];
        let values = [1, BASE + names, BASE + needs, 1, 0, 0];
        for n in 0..6 {
            let from = pick(&[n, n, n, n, n, n, n, 0, 1, 2]) as usize;
            let other = pick(&near);
            let value = pick(&[values[from], values[from], values[from], other]);
            put(&mut file, entries + 16 * n, &tags[from].to_le_bytes());
            put(&mut file, entries + 16 * n + 8, &value.to_le_bytes());
        }
        // One library, its versions, and the steps between them.
        let row = [0x0001_0001u32, 1, 16, 0, 0, 0, 11, 16, 0, 2, 11, 0];
        for (n, value) in row.into_iter().enumerate() {
            let other = pick(&near) as u32;
            let value = if pick(&odds) == 0 { other } else { value };
            put(&mut file, needs + 4 * n as u64, &value.to_le_bytes());
        }
        if let Ok(facts) = read_bytes(&file) {
            read += 1;
            dynamic += u32::from(facts.glibc_needed.is_some());
        }
    }
    // Not every file is refused at its first header.
    assert!(read > 1_000 && dynamic > 200, "{read} {dynamic}");
}

#[test]
fn a_file_whose_segments_are_not_in_it_is_truncated() {
    let refused = |file: &[u8], what: &str| {
        assert_eq!(read_bytes(file), Err(ElfRefusal::Truncated), "{what}");
    };
    for (kind, (file, places)) in [
        ("dynamic", dynamic()),
        ("static", crafted(&Craft::x86_64_exec())),
        (
            "static-pie",
            crafted(&Craft {
                interp: None,
                ..Craft::x86_64_dyn()
            }),
        ),
    ] {
        read_bytes(&file).unwrap();
        // An upload that stopped: the headers are whole, the rest is not.
        refused(&file[..places.end as usize - 1], kind);
        let field = |at: u64, value: u64| {
            let mut bad = file.clone();
            put(&mut bad, places.load + at, &value.to_le_bytes());
            bad
        };
        refused(&field(8, u64::MAX), "an offset that overflows");
        refused(&field(8, 1 << 40), "an offset outside the file");
        refused(&field(16, u64::MAX - 8), "an address that overflows");
        refused(&field(32, u64::MAX), "a size that overflows");
        refused(&field(40, 1), "less memory than file");
        refused(&field(40, u64::MAX), "memory that overflows");
        // Nothing to map, a table of another layout, and one too long.
        let mut bad = file.clone();
        put(&mut bad, places.load, &0u32.to_le_bytes());
        refused(&bad, "no segment");
        for (at, value) in [(54, 32u16), (54, 0), (56, 0), (56, 1171), (56, 0xffff)] {
            let mut bad = file.clone();
            bad.resize(8 << 20, 0);
            put(&mut bad, at, &value.to_le_bytes());
            refused(&bad, "the table of program headers");
        }
        for at in [u64::MAX, u64::MAX - 100, file.len() as u64] {
            let mut bad = file.clone();
            put(&mut bad, 32, &at.to_le_bytes());
            refused(&bad, "the place of the program headers");
        }
    }
    // The loader's path: too short, too long, with no end, not there.
    let (file, places) = dynamic();
    for (offset, size) in [
        (0, 1),
        (0, 0),
        (0, 4097),
        (0, u64::MAX),
        (u64::MAX, 28),
        (1, 20),
    ] {
        let mut bad = file.clone();
        bad.resize(1 << 20, b'a');
        put(&mut bad, places.interp + 8, &u64::to_le_bytes(offset));
        put(&mut bad, places.interp + 32, &u64::to_le_bytes(size));
        refused(&bad, "the path of the loader");
    }
    // The kernel reads the path to its first NUL.
    let long = craft(&Craft {
        interp: Some("/tmp/ld.so\0/lib64/ld-linux-x86-64.so.2"),
        ..Craft::x86_64_dyn()
    });
    assert_eq!(
        read_bytes(&long).unwrap().linking,
        Linking::Dynamic {
            interpreter: "/tmp/ld.so".into()
        }
    );
}

#[test]
fn large_figures_in_the_headers_make_no_large_read() {
    use std::io::Write;
    let (file, places) = dynamic();
    let big = 64u64 << 20;
    let dir = tempfile::tempdir().unwrap();
    let mut interp = file.clone();
    put(&mut interp, places.interp + 32, &(big / 2).to_le_bytes());
    let mut table = file.clone();
    put(&mut table, 56, &u16::MAX.to_le_bytes());
    let mut open = file.clone();
    // One segment of the whole file, and a dynamic table with no end.
    put(&mut open, places.load + 32, &big.to_le_bytes());
    put(&mut open, places.load + 40, &big.to_le_bytes());
    put(&mut open, entry(&places, 4), &7u64.to_le_bytes());
    open.truncate(places.end as usize);
    open.resize(1 << 20, 7);
    for (what, bytes) in [("loader", interp), ("headers", table), ("dynamic", open)] {
        let path = dir.path().join(what);
        let mut out = std::fs::File::create(&path).unwrap();
        out.write_all(&bytes).unwrap();
        out.set_len(big).unwrap();
        drop(out);
        let count = Rc::new(Cell::new(0));
        let reader = Counting {
            inner: std::fs::File::open(&path).unwrap(),
            bytes: count.clone(),
        };
        assert_eq!(
            read_reader(reader, u64::MAX),
            Err(ElfRefusal::Truncated),
            "{what}"
        );
        assert!(count.get() < 256 * 1024, "{what}: {} bytes", count.get());
    }
}

#[test]
fn a_library_is_found_as_the_loader_finds_it() {
    let root = tempfile::tempdir().unwrap();
    let make = |place: &str, bytes: &[u8]| {
        let path = root.path().join(place);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let has = |name: &str| sandbox_has_library(root.path(), "x86_64", name);
    let good = craft(&Craft::x86_64_dyn());
    make("lib64/libgood.so.1", &good);
    // One of 32 bits comes first, and the loader passes it over.
    let narrow = craft(&Craft {
        class64: false,
        ..Craft::x86_64_dyn()
    });
    make("lib/x86_64-linux-gnu/libgood.so.1", &narrow);
    assert!(has("libgood.so.1"));
    make("lib/libnarrow.so.1", &narrow);
    make(
        "lib/libtext.so.1",
        b"INPUT(libgood.so.1) /* a linker script */",
    );
    make("lib/libshort.so.1", &good[..19]);
    make(
        "lib/libarm.so.1",
        &craft(&Craft {
            machine: 183,
            ..Craft::x86_64_dyn()
        }),
    );
    std::fs::create_dir(root.path().join("lib/libdir.so.1")).unwrap();
    for name in [
        "libnarrow.so.1",
        "libtext.so.1",
        "libshort.so.1",
        "libarm.so.1",
        "libdir.so.1",
        "libnone.so.1",
        "",
        "../lib64/libgood.so.1",
        "/lib64/libgood.so.1",
    ] {
        assert!(!has(name), "{name}");
    }
    assert!(sandbox_has(root.path(), "/lib64/libgood.so.1"));
    assert!(!sandbox_has(root.path(), "/lib/libdir.so.1"));
    assert!(!sandbox_has(root.path(), "/lib64/none"));
}

#[path = "../../../../openseat-shim/tests/support/no_openat2.rs"]
mod no_openat2;

/// The Hub's own unit has `RestrictSUIDSGID=yes`, under which systemd
/// answers `openat2` with ENOSYS.
#[test]
fn the_sandboxs_libraries_are_found_where_the_system_has_no_openat2() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("usr/lib64")).unwrap();
    std::fs::write(
        root.path().join("usr/lib64/libc.so.6"),
        libc_with("GLIBC_2.31"),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/lib64", root.path().join("lib64")).unwrap();
    let (found, there, library) = no_openat2::without_openat2(|| {
        (
            sandbox_glibc(root.path(), "x86_64").map(|(_, v)| v.to_string()),
            sandbox_has(root.path(), "/lib64/libc.so.6"),
            sandbox_has_library(root.path(), "x86_64", "libc.so.6"),
        )
    });
    assert_eq!(found.as_deref(), Some("2.31"));
    assert!(there);
    assert!(library);
}

/// The other way of `podman::transfer`, which is the one a Hub in its
/// packaged unit always takes: as strict as `openat2` with its flags.
#[test]
fn a_transfer_directory_is_opened_without_links_where_the_system_has_no_openat2() {
    use crate::podman::transfer::{open_dir_beneath_no_links, open_dir_no_links};
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(top.join("real/dir")).unwrap();
    std::fs::write(top.join("real/file"), "").unwrap();
    std::os::unix::fs::symlink("real", top.join("link")).unwrap();
    std::os::unix::fs::symlink("dir", top.join("real/last")).unwrap();
    let held = std::fs::File::open(&top).unwrap();
    let look = || {
        use std::os::fd::AsFd;
        assert!(open_dir_no_links(&top.join("real/dir")).is_ok());
        assert!(open_dir_beneath_no_links(held.as_fd(), Path::new("real/dir")).is_ok());
        for path in [
            "link/dir",
            "real/last",
            "real/file",
            "real/none",
            "real/../real",
        ] {
            assert!(open_dir_no_links(&top.join(path)).is_err(), "{path}");
            let beneath = open_dir_beneath_no_links(held.as_fd(), Path::new(path));
            assert!(beneath.is_err(), "{path}");
        }
    };
    look();
    no_openat2::without_openat2(look);
}
