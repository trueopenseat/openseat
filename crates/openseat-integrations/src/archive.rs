//! Turns a service's archive of a repository into a bundle archive: the
//! top-level directory dropped, only `path` kept, its contents at the root.
//!
//! Nothing is written to disk but the new archive; the bundle intake then
//! checks it as it checks any upload.

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read};
use std::path::{Component, Path, PathBuf};

/// Why an archive could not be turned into a bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepackError {
    /// More was unpacked than allowed.
    TooLarge,
    /// The archive is not a gzip tar, or holds an entry that is not safe.
    Rejected(String),
    /// Nothing is under `path`.
    PathMissing,
}

/// Counts the bytes read, and stops at a limit.
struct Counted<R> {
    inner: R,
    left: u64,
    over: bool,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            self.over = true;
            return Err(io::Error::other("over the limit"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The path of an entry once the top-level directory and `path` are
/// dropped: `None` for an entry outside `path` or `path` itself.
fn inside(entry: &Path, path: &str) -> Result<Option<PathBuf>, RepackError> {
    let mut parts = Vec::new();
    for component in entry.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_owned()),
            Component::CurDir => {}
            _ => {
                return Err(RepackError::Rejected(format!(
                    "the archive holds an entry that is not safe: `{}`",
                    entry.display()
                )));
            }
        }
    }
    if parts.len() < 2 {
        // The top-level directory itself, or a file beside it.
        return Ok(None);
    }
    let rest: PathBuf = parts[1..].iter().collect();
    if path == "." {
        return Ok(Some(rest));
    }
    match rest.strip_prefix(path) {
        Ok(under) if under.as_os_str().is_empty() => Ok(None),
        Ok(under) => Ok(Some(under.to_owned())),
        Err(_) => Ok(None),
    }
}

/// Reads the gzip tar at `from` and writes the bundle archive at `to`.
/// At most `limit` bytes are unpacked, the part outside `path` included.
/// Returns how many entries were kept.
pub fn repack(from: &Path, to: &Path, path: &str, limit: u64) -> Result<u64, RepackError> {
    let io_error = |e: io::Error| RepackError::Rejected(format!("the archive cannot be read: {e}"));
    let file = File::open(from).map_err(io_error)?;
    let counted = Counted {
        inner: GzDecoder::new(BufReader::new(file)),
        left: limit,
        over: false,
    };
    let mut archive = tar::Archive::new(counted);
    let out = File::create(to).map_err(io_error)?;
    let mut builder = tar::Builder::new(GzEncoder::new(BufWriter::new(out), Compression::fast()));
    let mut kept = 0u64;
    let result = (|| -> Result<(), RepackError> {
        let entries = archive.entries().map_err(|e| {
            RepackError::Rejected(format!("the archive is not a gzip tar archive: {e}"))
        })?;
        for entry in entries {
            let entry = entry
                .map_err(|e| RepackError::Rejected(format!("the archive cannot be read: {e}")))?;
            let kind = entry.header().entry_type();
            if matches!(
                kind,
                tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
            ) {
                continue;
            }
            let name = entry
                .path()
                .map_err(|_| RepackError::Rejected("an entry's name is not readable".into()))?
                .into_owned();
            let Some(rest) = inside(&name, path)? else {
                // Read past it; its bytes count towards the limit.
                io::copy(&mut { entry }, &mut io::sink()).map_err(|e| {
                    RepackError::Rejected(format!("the archive cannot be read: {e}"))
                })?;
                continue;
            };
            let mut header = entry.header().clone();
            let write =
                |e: io::Error| RepackError::Rejected(format!("an entry cannot be kept: {e}"));
            match kind {
                tar::EntryType::Symlink | tar::EntryType::Link => {
                    let target = entry
                        .link_name()
                        .map_err(write)?
                        .map(|t| t.into_owned())
                        .unwrap_or_default();
                    builder
                        .append_link(&mut header, &rest, &target)
                        .map_err(write)?;
                }
                _ => builder
                    .append_data(&mut header, &rest, entry)
                    .map_err(write)?,
            }
            kept += 1;
        }
        Ok(())
    })();
    if archive.into_inner().over {
        return Err(RepackError::TooLarge);
    }
    result?;
    builder
        .into_inner()
        .and_then(|gz| gz.finish())
        .and_then(|mut w| io::Write::flush(&mut w))
        .map_err(io_error)?;
    if kept == 0 {
        return Err(RepackError::PathMissing);
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gz_tar(entries: &[(&str, &[u8])], links: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            builder.append_data(&mut h, name, *data).unwrap();
        }
        for (name, target) in links {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            builder.append_link(&mut h, name, target).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn names(archive: &Path) -> Vec<String> {
        let mut a = tar::Archive::new(GzDecoder::new(File::open(archive).unwrap()));
        let mut out: Vec<String> = a
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        out.sort();
        out
    }

    fn run(bytes: &[u8], path: &str, limit: u64) -> (tempfile::TempDir, Result<u64, RepackError>) {
        let dir = tempfile::tempdir().unwrap();
        File::create(dir.path().join("in"))
            .unwrap()
            .write_all(bytes)
            .unwrap();
        let r = repack(&dir.path().join("in"), &dir.path().join("out"), path, limit);
        (dir, r)
    }

    #[test]
    fn the_top_directory_is_dropped_and_only_path_kept() {
        let bytes = gz_tar(
            &[
                ("acme-app-abc/README.md", b"r"),
                ("acme-app-abc/apps/sales/openseat.toml", b"t"),
                ("acme-app-abc/apps/sales/app/main.py", b"p"),
                ("acme-app-abc/apps/salesforce/x", b"x"),
            ],
            &[("acme-app-abc/apps/sales/link", "app/main.py")],
        );
        let (dir, r) = run(&bytes, "apps/sales", 1 << 20);
        assert_eq!(r, Ok(3));
        assert_eq!(
            names(&dir.path().join("out")),
            ["app/main.py", "link", "openseat.toml"]
        );
        let (dir, r) = run(&bytes, ".", 1 << 20);
        assert_eq!(r, Ok(5));
        assert!(names(&dir.path().join("out")).contains(&"README.md".to_owned()));
        let (_dir, r) = run(&bytes, "apps/none", 1 << 20);
        assert_eq!(r, Err(RepackError::PathMissing));
    }

    #[test]
    fn unsafe_entries_large_archives_and_other_files_are_refused() {
        let mut raw = Vec::new();
        {
            let mut b = tar::Builder::new(&mut raw);
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_entry_type(tar::EntryType::Regular);
            // Written by hand: the tar crate refuses `..` in a name it sets.
            h.as_gnu_mut().unwrap().name[..17].copy_from_slice(b"top/../etc/passwd");
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
            b.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&raw).unwrap();
        let (_d, r) = run(&gz.finish().unwrap(), ".", 1 << 20);
        assert!(matches!(r, Err(RepackError::Rejected(_))), "{r:?}");

        let big = vec![0u8; 100_000];
        let bytes = gz_tar(&[("top/openseat.toml", &big)], &[]);
        let (_d, r) = run(&bytes, ".", 50_000);
        assert_eq!(r, Err(RepackError::TooLarge));
        // The part outside `path` counts too.
        let bytes = gz_tar(
            &[("top/other/big", &big), ("top/app/openseat.toml", b"t")],
            &[],
        );
        let (_d, r) = run(&bytes, "app", 50_000);
        assert_eq!(r, Err(RepackError::TooLarge));

        let (_d, r) = run(b"not an archive", ".", 1 << 20);
        assert!(matches!(r, Err(RepackError::Rejected(_))), "{r:?}");
    }
}
