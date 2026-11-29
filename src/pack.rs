//! Project archive reader: locates, extracts and runs a ZAPP footer
//! archive embedded at the tail of an executable.
//!
//! Layout appended to the host executable:
//!   [archive: u32 count, per-file (u32 path_len, path, u64 len, bytes)]
//!   [u64 archive_len][u32 magic "ZAPP"]
//! An optional ZAPR signature trailer (§18.2) may follow the footer;
//! both are ignored by ELF/PE loaders.
//!
//! `zap build` no longer produces these archives — the LLVM backend
//! emits native machine code (§18.1) — but `zap` still runs artifacts
//! from the stamped era, and `zap verify` reads their trailers.

use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"ZAPP";
const FOOTER_LEN: usize = 8 + 4;
/// ZLIC license-section footer length (§18.4): [u64 len][bytes][ZLIC]
const LIC_MAGIC: &[u8; 4] = b"ZLIC";
const LIC_FOOTER_LEN: usize = 8 + 4;
/// ZAPR signature trailer length (linker.rs TRAILER_LEN)
const SIG_TRAILER_LEN: usize = 100;

pub fn find_embedded(data: &[u8]) -> Option<Vec<u8>> {
    // footer may sit at EOF (unsigned) or before a 100-byte ZAPR trailer;
    // a ZLIC license section (§18.4) may sit after the ZAPP footer in
    // both cases
    for back in [0usize, SIG_TRAILER_LEN] {
        let mut end = data.len().checked_sub(back)?;
        if end >= LIC_FOOTER_LEN && &data[end - 4..] == LIC_MAGIC {
            let llen = u64::from_le_bytes(
                data[end - LIC_FOOTER_LEN..end - 4].try_into().ok()?,
            ) as usize;
            if llen > end - LIC_FOOTER_LEN {
                continue;
            }
            end -= LIC_FOOTER_LEN + llen;
        }
        if end < FOOTER_LEN {
            continue;
        }
        let f = &data[end - FOOTER_LEN..end];
        if &f[8..12] != MAGIC {
            continue;
        }
        let len = u64::from_le_bytes(f[..8].try_into().ok()?) as usize;
        if len > end - FOOTER_LEN {
            continue;
        }
        let start = end - FOOTER_LEN - len;
        return Some(data[start..start + len].to_vec());
    }
    None
}

/// Extract an archive blob into `dir`, returning the project root.
pub fn extract(archive: &[u8], dir: &Path) -> Result<(), String> {
    if archive.len() < 4 {
        return Err("embedded project archive is truncated".into());
    }
    let mut pos = 0usize;
    let rd32 = |pos: &mut usize| -> Result<u32, String> {
        if *pos + 4 > archive.len() {
            return Err("embedded project archive is truncated".into());
        }
        let v = u32::from_le_bytes(archive[*pos..*pos + 4].try_into().unwrap());
        *pos += 4;
        Ok(v)
    };
    let count = rd32(&mut pos)? as usize;
    for _ in 0..count {
        let plen = rd32(&mut pos)? as usize;
        if pos + plen + 8 > archive.len() {
            return Err("embedded project archive is truncated".into());
        }
        let rel = std::str::from_utf8(&archive[pos..pos + plen])
            .map_err(|_| "embedded project archive has invalid path".to_string())?;
        pos += plen;
        // path safety: relative, no traversal
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("embedded project archive has unsafe path `{rel}`"));
        }
        let dlen = u64::from_le_bytes(
            archive[pos..pos + 8].try_into().unwrap(),
        ) as usize;
        pos += 8;
        if pos + dlen > archive.len() {
            return Err("embedded project archive is truncated".into());
        }
        let dest = dir.join(rel_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, &archive[pos..pos + dlen]).map_err(|e| e.to_string())?;
        pos += dlen;
    }
    Ok(())
}

/// Cache dir for an extracted embedded project, keyed by archive hash.
pub fn extract_dir(archive: &[u8]) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    archive.hash(&mut h);
    let base = std::env::var("XDG_CACHE_HOME").map(PathBuf::from).ok()
        .or_else(|| std::env::var("HOME").map(|h| PathBuf::from(h).join(".cache")).ok());
    base.unwrap_or_else(std::env::temp_dir)
        .join("zap")
        .join("host")
        .join(format!("{:016x}", h.finish()))
}

/// Read this executable's tail looking for an embedded project.
/// Returns the extracted project root when running as an artifact.
pub fn embedded_project_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let data = std::fs::read(&exe).ok()?;
    let archive = find_embedded(&data)?;
    let dir = extract_dir(&archive);
    let marker = dir.join(".zap-host-ok");
    if !marker.exists() {
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        std::fs::create_dir_all(&dir).ok()?;
        extract(&archive, &dir).ok()?;
        std::fs::write(&marker, b"").ok()?;
    }
    Some(dir)
}
