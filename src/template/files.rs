//! The files of a `COPY`: which they are, their hash (the key of the server's layer cache, the same as the official
//! SDKs compute) and the archive that is uploaded.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

fn unreadable(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::FileUpload(format!("{}: {e}", path.display()))
}

/// What `src` names below `context`, relative to it and sorted; directories with everything in them.
fn list(context: &Path, src: &str) -> Result<Vec<PathBuf>> {
    let ignore = context.join(".dockerignore");
    if ignore.exists() {
        // Leaving it unread would upload what somebody meant to keep out.
        return Err(Error::InvalidArgument(format!("{} is not supported", ignore.display())));
    }
    let escaped = glob::Pattern::escape(&context.to_string_lossy());
    let pattern = format!("{escaped}/{}", src.trim_start_matches("./"));
    let hits = glob::glob(&pattern).map_err(|e| Error::InvalidArgument(format!("`{src}`: {e}")))?;
    let mut found = BTreeSet::new();
    for hit in hits {
        let path = hit.map_err(|e| Error::FileUpload(e.to_string()))?;
        walk(context, &path, &mut found)?;
    }
    if found.is_empty() {
        return Err(Error::FileUpload(format!("no files found in {}", context.join(src).display())));
    }
    // As the official SDKs order them: by the text of the path, not by its parts.
    let mut files: Vec<PathBuf> = found.into_iter().collect();
    files.sort_by_key(|p| p.to_string_lossy().into_owned());
    Ok(files)
}

fn walk(context: &Path, path: &Path, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    let relative = path.strip_prefix(context).map_err(|e| unreadable(path, e))?;
    found.insert(relative.to_owned());
    if fs::symlink_metadata(path).map_err(|e| unreadable(path, e))?.is_dir() {
        for entry in fs::read_dir(path).map_err(|e| unreadable(path, e))? {
            walk(context, &entry.map_err(|e| unreadable(path, e))?.path(), found)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(meta)
}
#[cfg(not(unix))]
fn mode(meta: &fs::Metadata) -> u32 {
    if meta.is_dir() {
        0o40755
    } else {
        0o100644
    }
}

/// SHA-256 over the instruction and, for every file, its path, mode, size and content.
pub(super) fn hash(context: &Path, src: &str, dest: &str) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(format!("COPY {src} {dest}"));
    let mut buffer = vec![0u8; 1 << 20];
    for relative in list(context, src)? {
        let path = context.join(&relative);
        let failed = |e| unreadable(&path, e);
        hash.update(relative.to_string_lossy().as_bytes());
        let meta = fs::symlink_metadata(&path).map_err(failed)?;
        hash.update(mode(&meta).to_string());
        if meta.is_dir() {
            continue;
        }
        hash.update(meta.len().to_string());
        if meta.is_symlink() {
            hash.update(fs::read_link(&path).map_err(failed)?.to_string_lossy().as_bytes());
            continue;
        }
        let mut file = fs::File::open(&path).map_err(failed)?;
        loop {
            let read = file.read(&mut buffer).map_err(failed)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The files as a gzipped tar with paths relative to `context`; links stay links.
pub(super) fn archive(context: &Path, src: &str) -> Result<Vec<u8>> {
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    tar.follow_symlinks(false);
    for relative in list(context, src)? {
        let path = context.join(&relative);
        tar.append_path_with_name(&path, &relative).map_err(|e| unreadable(&path, e))?;
    }
    tar.into_inner().and_then(|gzip| gzip.finish()).map_err(|e| unreadable(context, e))
}
