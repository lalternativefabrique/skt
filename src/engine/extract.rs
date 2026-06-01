//! Archive extraction. tar.gz, tar.xz, and zip today. A "raw" variant
//! covers tools shipped as a bare uncompressed binary (kubectl).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use xz2::read::XzDecoder;

use crate::engine::EngineError;

/// Supported archive formats. `Raw` is a single uncompressed binary
/// (no container), copied verbatim into the slot under its own name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Archive {
    TarGz,
    TarXz,
    Zip,
    Raw,
}

impl Archive {
    /// Infer the format from a filename. Unknown extensions error rather
    /// than guessing. A name with no recognised archive extension is
    /// treated as a raw binary (e.g. `kubectl`), which the caller opts
    /// into by naming the download after the binary itself.
    pub fn from_filename(name: &str) -> Result<Self, EngineError> {
        if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Ok(Archive::TarGz)
        } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
            // xz-compressed tar (zig, shellcheck). Decoded with the same
            // streaming Read → tar::Archive path as gzip.
            Ok(Archive::TarXz)
        } else if name.ends_with(".zip") {
            Ok(Archive::Zip)
        } else if name.ends_with(".tar.bz2") || name.ends_with(".tar") || name.ends_with(".gz") {
            // Recognised-but-unsupported container: error rather than
            // mis-treating it as a raw binary.
            Err(EngineError::UnsupportedArchive(name.to_string()))
        } else {
            Ok(Archive::Raw)
        }
    }

    /// Extract `archive_path` into `dest_dir`, returning every extracted
    /// path. The caller locates the binary among the returned paths.
    /// `raw_name` is the destination filename for the `Raw` format
    /// (ignored by container formats).
    pub fn extract(
        self,
        archive_path: &Path,
        dest_dir: &Path,
        raw_name: &str,
    ) -> Result<Vec<PathBuf>, EngineError> {
        match self {
            Archive::TarGz => {
                let file = File::open(archive_path).map_err(EngineError::Io)?;
                untar(GzDecoder::new(file), dest_dir)
            }
            Archive::TarXz => {
                let file = File::open(archive_path).map_err(EngineError::Io)?;
                untar(XzDecoder::new(file), dest_dir)
            }
            Archive::Zip => unzip(archive_path, dest_dir),
            Archive::Raw => copy_raw(archive_path, dest_dir, raw_name),
        }
    }
}

/// Unpack a tar stream (already decompressed by the caller's `Read`) into
/// `dest_dir`, returning every extracted path. Shared by the gzip and xz
/// paths since only the decompressor differs.
fn untar<R: io::Read>(reader: R, dest_dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    std::fs::create_dir_all(dest_dir).map_err(EngineError::Io)?;
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);

    let mut written = Vec::new();
    for entry in archive.entries().map_err(EngineError::Io)? {
        let mut entry = entry.map_err(EngineError::Io)?;
        let rel = entry.path().map_err(EngineError::Io)?.into_owned();
        // Reject path traversal before unpacking anywhere.
        if rel
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(EngineError::Extract(format!(
                "unsafe path in archive: {}",
                rel.display()
            )));
        }
        let out = dest_dir.join(&rel);
        // Create the parent so files whose directory entry wasn't unpacked
        // first (or isn't present at all) still land correctly.
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(EngineError::Io)?;
        }
        entry.unpack(&out).map_err(EngineError::Io)?;
        written.push(out);
    }
    Ok(written)
}

/// Unzip every file entry into `dest_dir`. Directory entries are
/// created on demand; the unix mode (executable bit) is preserved when
/// the zip records one. Path traversal is rejected before any write.
fn unzip(archive_path: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, EngineError> {
    std::fs::create_dir_all(dest_dir).map_err(EngineError::Io)?;
    let file = File::open(archive_path).map_err(EngineError::Io)?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|e| EngineError::Extract(format!("open zip: {e}")))?;

    let mut written = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| EngineError::Extract(format!("zip entry {i}: {e}")))?;
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| EngineError::Extract(format!("unsafe path in zip: {}", entry.name())))?;
        let out = dest_dir.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(EngineError::Io)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(EngineError::Io)?;
        }
        let mut out_file = File::create(&out).map_err(EngineError::Io)?;
        io::copy(&mut entry, &mut out_file).map_err(EngineError::Io)?;
        set_unix_mode(&out, entry.unix_mode())?;
        written.push(out);
    }
    Ok(written)
}

#[cfg(unix)]
fn set_unix_mode(path: &Path, mode: Option<u32>) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(EngineError::Io)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_unix_mode(_path: &Path, _mode: Option<u32>) -> Result<(), EngineError> {
    Ok(())
}

/// Copy a bare uncompressed binary into `dest_dir/<name>` with the
/// executable bit set. Covers tools (kubectl) shipped without a
/// container.
fn copy_raw(src: &Path, dest_dir: &Path, name: &str) -> Result<Vec<PathBuf>, EngineError> {
    std::fs::create_dir_all(dest_dir).map_err(EngineError::Io)?;
    let out = dest_dir.join(name);
    std::fs::copy(src, &out).map_err(EngineError::Io)?;
    make_executable(&out)?;
    Ok(vec![out])
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(EngineError::Io)
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), EngineError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn infers_tar_gz() {
        assert_eq!(
            Archive::from_filename("go1.25.5.linux-amd64.tar.gz").unwrap(),
            Archive::TarGz
        );
        assert_eq!(Archive::from_filename("x.tgz").unwrap(), Archive::TarGz);
    }

    #[test]
    fn infers_tar_xz() {
        // zig ships zig-x86_64-linux-0.16.0.tar.xz; shellcheck likewise.
        assert_eq!(
            Archive::from_filename("zig-x86_64-linux-0.16.0.tar.xz").unwrap(),
            Archive::TarXz
        );
        assert_eq!(Archive::from_filename("x.txz").unwrap(), Archive::TarXz);
    }

    #[test]
    fn infers_zip() {
        assert_eq!(
            Archive::from_filename("bun-linux-x64.zip").unwrap(),
            Archive::Zip
        );
    }

    #[test]
    fn bare_name_is_raw() {
        // kubectl ships as a single uncompressed binary named "kubectl".
        assert_eq!(Archive::from_filename("kubectl").unwrap(), Archive::Raw);
    }

    #[test]
    fn rejects_recognised_unsupported_containers() {
        assert!(Archive::from_filename("foo.tar.bz2").is_err());
        assert!(Archive::from_filename("foo.tar").is_err());
        assert!(Archive::from_filename("foo.gz").is_err());
    }

    #[test]
    fn unzips_nested_entry() {
        // Build a minimal zip with one nested file in-memory, then extract.
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(io::Cursor::new(&mut buf));
            let opts: zip::write::FileOptions<()> =
                zip::write::FileOptions::default().unix_permissions(0o755);
            w.start_file("bun-linux-x64/bun", opts).unwrap();
            w.write_all(b"#!/bin/true\n").unwrap();
            w.finish().unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("a.zip");
        std::fs::write(&zip_path, &buf).unwrap();

        let out = tmp.path().join("dest");
        let written = Archive::Zip.extract(&zip_path, &out, "ignored").unwrap();
        let bin = out.join("bun-linux-x64/bun");
        assert!(bin.exists());
        assert!(written.contains(&bin));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&bin).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "executable bit preserved");
        }
    }

    #[test]
    fn untars_xz_nested_entry() {
        // Build a minimal .tar.xz in-memory (one nested file), then extract.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let body = b"zig-binary\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "zig-x86_64-linux-0.16.0/zig", &body[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut xz_bytes = Vec::new();
        {
            let mut enc = xz2::write::XzEncoder::new(&mut xz_bytes, 6);
            enc.write_all(&tar_bytes).unwrap();
            enc.finish().unwrap();
        }
        let tmp = tempfile::tempdir().unwrap();
        let arc = tmp.path().join("zig.tar.xz");
        std::fs::write(&arc, &xz_bytes).unwrap();

        let out = tmp.path().join("dest");
        let written = Archive::TarXz.extract(&arc, &out, "ignored").unwrap();
        let bin = out.join("zig-x86_64-linux-0.16.0/zig");
        assert!(bin.exists());
        assert!(written.contains(&bin));
        assert_eq!(std::fs::read(&bin).unwrap(), b"zig-binary\n");
    }

    #[test]
    fn raw_copies_under_name() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("download");
        std::fs::write(&src, b"binary-bytes").unwrap();
        let out = tmp.path().join("slot");
        let written = Archive::Raw.extract(&src, &out, "kubectl").unwrap();
        let bin = out.join("kubectl");
        assert_eq!(written, vec![bin.clone()]);
        assert_eq!(std::fs::read(&bin).unwrap(), b"binary-bytes");
    }
}
