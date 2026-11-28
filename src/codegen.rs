//! Artifact build (SPEC §18.1, §20, §21).
//! `zap build` emits a self-contained artifact: the zap host binary (the
//! full Rust toolchain runtime) with the project source tree packed into
//! a footer archive. The host detects the archive at startup and runs the
//! project's `main` in-process — Rust only, no external compiler.

use crate::callcollector::CallGraph;
use crate::interp::Vm;
use crate::pack;
use crate::project::Project;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// `zap build` entry point — content-hash artifact cache (§21).
/// `release` selects dist/release vs dist/debug.
pub fn build(p: &Project, vm: &mut Vm, target: &str, release: bool) -> Result<(), String> {
    // §18 pipeline: build = check + codegen. Checker errors are compile
    // errors — no artifact without a clean check. Warnings print, never block.
    let notes = crate::project::check_project(p)?;
    for n in &notes {
        eprintln!("zap: {n}");
    }
    let key = build_cache_key(p, target, release);
    let cdir = artifact_cache_dir();
    let cfile = cdir.join(format!("{key:016x}"));
    let meta = cdir.join(format!("{key:016x}.json"));

    let (out, _) = artifact_paths(p, target, release);

    // cache hit: artifact present and fresh
    if cfile.exists() && std::fs::metadata(&cfile).map(|m| m.len() > 0).unwrap_or(false) {
        std::fs::copy(&cfile, &out).map_err(|e| format!("cache restore failed: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755));
        }
        println!("built {} (cached)", out.display());
        return Ok(());
    }

    build_inner(p, vm, target, release, &out)?;

    // populate cache
    if let Ok(bytes) = std::fs::read(&out) {
        let _ = std::fs::write(&cfile, &bytes);
        let _ = std::fs::write(&meta, format!("target={target}"));
    }
    Ok(())
}

/// dist/{debug|release}/<name>[.exe] under the project root (§18.1)
pub(crate) fn artifact_paths(p: &Project, target: &str, release: bool) -> (PathBuf, PathBuf) {
    let name = p.config.name.clone().unwrap_or_else(|| "app".into());
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let dir = p.root.join("dist").join(if release { "release" } else { "debug" });
    let _ = std::fs::create_dir_all(&dir);
    let stem = dir.join(&safe);
    match target {
        "windows" | "windows-x86_64" => (stem.with_extension("exe"), stem.with_extension("html")),
        _ => (stem.clone(), stem.with_extension("html")),
    }
}

fn artifact_cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME").map(PathBuf::from).ok()
        .or_else(|| std::env::var("HOME").map(|h| PathBuf::from(h).join(".cache")).ok());
    let d = base.unwrap_or_else(std::env::temp_dir).join("zap").join("artifacts");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// Content key over everything that can change the artifact: all module
/// sources, Zappr.yaml, cli files, sign key, target, tool version, and
/// every zap source file (the host binary is part of the artifact) (§21).
fn build_cache_key(p: &Project, target: &str, release: bool) -> u64 {
    let mut h = DefaultHasher::new();
    target.hash(&mut h);
    release.hash(&mut h);
    p.config.sign.hash(&mut h);
    env!("CARGO_PKG_VERSION").hash(&mut h);
    for (m, path, _) in &p.modules {
        m.hash(&mut h);
        path.hash(&mut h);
        if let Ok(b) = std::fs::read(path) { b.hash(&mut h); }
    }
    if let Ok(b) = std::fs::read(p.root.join("Zappr.yaml")) { b.hash(&mut h); }
    // §18.4: the license travels with the artifact — a changed LICENSE
    // must invalidate the cached artifact
    if let Ok(b) = std::fs::read(p.root.join("LICENSE")) { b.hash(&mut h); }
    for rel in &p.config.cli {
        if let Ok(b) = std::fs::read(p.root.join(rel)) { b.hash(&mut h); }
    }
    if let Some(k) = &p.config.sign_key {
        if let Ok(b) = std::fs::read(p.root.join(k)) { b.hash(&mut h); }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Ok(rd) = std::fs::read_dir(manifest.join("src")) {
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|f| f.extension().map(|e| e == "rs").unwrap_or(false))
            .collect();
        files.sort();
        for f in files {
            if let Ok(b) = std::fs::read(&f) { b.hash(&mut h); }
        }
    }
    if let Ok(b) = std::fs::read(manifest.join("Cargo.toml")) { b.hash(&mut h); }
    h.finish()
}

/// by build.rs so it stays valid when the zap binary is installed or
/// copied away from the source tree. Host blobs under src/hosts/ are
/// excluded from the hash (they are outputs, and hashing them would
/// make regeneration unstable).
#[cfg(unix)]
fn src_fingerprint() -> u64 {
    env!("ZAP_SRC_FP").parse().unwrap_or(0)
}

/* ---------- prebuilt host blobs (zero-toolchain builds) ---------- */
//
// `zap build` never compiles anything and never runs an external
// compiler: it stamps the project archive onto host binaries that ship
// inside the zap binary as stamped blobs under src/hosts/. A blob is
// `<host bytes> + u64 src_fingerprint + "ZAH1"`. If the fingerprint
// does not match the running sources, `zap build` fails with a message
// telling the maintainer to regenerate and commit the blobs with
// `zap __hostblob <target>` (see tools/make-host-blobs.sh).

#[cfg(unix)]
const BLOB_MAGIC: &[u8; 4] = b"ZAH1";

// The blobs live only in the builder binary (unix). Host binaries built
// from this same crate (windows-gnu) must NOT embed them:
// each blob is a full host binary, so embedding would recurse — every
// restamp would grow the host binaries by the previous blob sizes.
#[cfg(unix)]
const HOST_LINUX_BLOB: &[u8] = include_bytes!("hosts/linux-x86_64");
#[cfg(unix)]
const HOST_WIN_BLOB: &[u8] = include_bytes!("hosts/windows-gnu.exe");

/// Extract host bytes from a stamped blob when its fingerprint
/// matches the current sources.
#[cfg(unix)]
fn stamped_blob(blob: &[u8]) -> Option<Vec<u8>> {
    let n = blob.len();
    if n < 12 || &blob[n - 4..] != BLOB_MAGIC {
        return None;
    }
    let h = u64::from_le_bytes(blob[n - 12..n - 4].try_into().ok()?);
    if h != src_fingerprint() {
        return None;
    }
    Some(blob[..n - 12].to_vec())
}

/// The zap host binary bytes for a target.
/// Cross-compiling uses the stamped blob for the foreign target;
/// building for the host OS reuses the running binary itself.
fn host_bytes(target: &str) -> Result<Vec<u8>, String> {
    let current_exe = |what: &str| -> Result<Vec<u8>, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("cannot locate zap binary: {e}"))?;
        std::fs::read(&exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))
            .map_err(|e| format!("{what}: {e}"))
    };
    #[cfg(unix)]
    match target {
        "linux" | "linux-x86_64" => {
            if cfg!(target_os = "linux") {
                current_exe("linux host")
            } else if let Some(b) = stamped_blob(HOST_LINUX_BLOB) {
                Ok(b)
            } else {
                Err("no linux host blob: build zap on linux and run \
                     `zap __hostblob linux`, then commit src/hosts/linux-x86_64"
                    .into())
            }
        }
        "windows" | "windows-x86_64" => {
            if cfg!(windows) {
                current_exe("windows host")
            } else if let Some(b) = stamped_blob(HOST_WIN_BLOB) {
                Ok(b)
            } else {
                Err("no windows host blob matching these sources: run \
                     `zap __hostblob windows` (needs llvm-mingw, maintainer \
                     only) and commit src/hosts/windows-gnu.exe"
                    .into())
            }
        }
        _ => Err(format!("no host binary for target {target}")),
    }
    #[cfg(not(unix))]
    match target {
        "windows" | "windows-x86_64" => current_exe("windows host"),
        _ => Err(format!("no host binary for target {target} — \
                          build artifacts with the zap builder binary")),
    }
}

/// Stamp a prebuilt host binary into src/hosts/ with the current source
/// fingerprint. Zap never cross-compiles and never runs an external
/// compiler: `zap build` only stamps the project archive onto the blob
/// that ships inside the zap binary. Producing the host binaries
/// themselves is repo maintenance, done with cargo by the script in
/// `tools/make-host-blobs.sh` on a machine with the cross toolchains.
/// Maintainer command: `zap __hostblob <linux|windows> <host-file>`.
#[cfg(unix)]
pub fn make_host_blob(target: &str, file: &str) -> Result<PathBuf, String> {
    let bytes = std::fs::read(file)
        .map_err(|e| format!("cannot read host binary {file}: {e}"))?;
    let name = match target {
        "linux" | "linux-x86_64" => "linux-x86_64",
        "windows" | "windows-x86_64" => "windows-gnu.exe",
        _ => return Err(format!("no host blob for target {target}")),
    };
    let mut out = bytes;
    out.extend_from_slice(&src_fingerprint().to_le_bytes());
    out.extend_from_slice(BLOB_MAGIC);
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/hosts");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(name);
    std::fs::write(&path, &out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!("wrote {} ({} bytes)", path.display(), out.len());
    Ok(path)
}

fn build_inner(p: &Project, _vm: &mut Vm, target: &str, _release: bool, out: &Path) -> Result<(), String> {
    let supported = matches!(target, "linux" | "linux-x86_64" | "windows" | "windows-x86_64");
    if !supported {
        return Err(format!("unknown target '{target}' (expected linux or windows)"));
    }

    // a main fn must exist for the artifact to do anything (§12)
    let graph = CallGraph::build(p.modules.iter().map(|(m, _, prog)| (m.as_str(), prog)));
    let reachable: HashSet<String> = graph.reachable_from_main();
    if reachable.is_empty() {
        return Err("no `main` module with a `main` fn found".into());
    }

    // artifact = host binary + appended project archive — only reachable
    // modules ride (§12.2, §21: binary size = sum of what you called)
    let reachable_modules: HashSet<String> = p
        .modules
        .iter()
        .filter(|(m, _, _)| reachable.iter().any(|f| f.starts_with(&format!("{m}."))))
        .map(|(m, _, _)| m.clone())
        .collect();
    let mut bytes = host_bytes(target)?;
    let section = pack::pack_section(p, Some(&reachable_modules))?;
    bytes.extend_from_slice(&section);

    // sign the artifact (§18.2) — trailer keeps the binary directly runnable
    let artifact = if p.config.sign {
        if let Some(k) = &p.config.sign_key {
            // signKey is project-relative (§18.2)
            crate::linker::sign(&bytes, Some(&p.root.join(k)))?
        } else {
            crate::linker::sign(&bytes, None)?
        }
    } else {
        bytes
    };
    std::fs::write(&out, &artifact).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755));
    }
    let kind = if target.starts_with("windows") { "PE x86_64" } else { "ELF x86_64" };
    println!("built {} ({} bytes, {}, signed={})",
        out.display(), artifact.len(), kind, p.config.sign);
    Ok(())
}
