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

    // figure out expected outputs for this target (§18.1)
    let is_web = matches!(target, "web" | "wasm" | "wasm32");
    let (out, html) = artifact_paths(p, target, release);

    // cache hit: artifact + optional html sidecar present and fresh
    if cfile.exists() && std::fs::metadata(&cfile).map(|m| m.len() > 0).unwrap_or(false)
        && (!is_web || html.exists() || std::fs::metadata(cdir.join(format!("{key:016x}.html"))).is_ok())
    {
        std::fs::copy(&cfile, &out).map_err(|e| format!("cache restore failed: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755));
        }
        if is_web {
            let hp = cdir.join(format!("{key:016x}.html"));
            if hp.exists() {
                std::fs::copy(&hp, &html).map_err(|e| format!("cache restore failed: {e}"))?;
            }
        }
        println!("built {} (cached)", out.display());
        return Ok(());
    }

    build_inner(p, vm, target, release, &out)?;

    // populate cache
    if let Ok(bytes) = std::fs::read(&out) {
        let _ = std::fs::write(&cfile, &bytes);
        let _ = std::fs::write(&meta, format!("target={target}"));
        if is_web {
            if let Ok(h) = std::fs::read(&html) {
                let _ = std::fs::write(cdir.join(format!("{key:016x}.html")), &h);
            }
        }
    }
    Ok(())
}

/// dist/{debug|release}/<name>[.exe|.wasm] under the project root (§18.1)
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
        "linux" | "linux-x86_64" => (stem.clone(), stem.with_extension("html")),
        "windows" | "windows-x86_64" => (stem.with_extension("exe"), stem.with_extension("html")),
        _ => (stem.with_extension("wasm"), stem.with_extension("html")),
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
    if let Ok(b) = std::fs::read(manifest.join("src/webshim.js")) { b.hash(&mut h); }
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
// from this same crate (windows-gnu, wasm32-wasip1) must NOT embed them:
// each blob is a full host binary, so embedding would recurse — every
// restamp would grow the host binaries by the previous blob sizes.
#[cfg(unix)]
const HOST_LINUX_BLOB: &[u8] = include_bytes!("hosts/linux-x86_64");
#[cfg(unix)]
const HOST_WIN_BLOB: &[u8] = include_bytes!("hosts/windows-gnu.exe");
#[cfg(unix)]
const HOST_WASM_BLOB: &[u8] = include_bytes!("hosts/wasm32-wasip1.wasm");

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

/// The zap host binary bytes for a native (non-web) target.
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
/// Maintainer command: `zap __hostblob <linux|windows|web> <host-file>`.
#[cfg(unix)]
pub fn make_host_blob(target: &str, file: &str) -> Result<PathBuf, String> {
    let bytes = std::fs::read(file)
        .map_err(|e| format!("cannot read host binary {file}: {e}"))?;
    let name = match target {
        "linux" | "linux-x86_64" => "linux-x86_64",
        "windows" | "windows-x86_64" => "windows-gnu.exe",
        "web" | "wasm" | "wasm32" => "wasm32-wasip1.wasm",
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

/* ---------------- web target (wasm32-wasip1) ---------------- */

#[cfg(unix)]
fn u32leb(n: u32) -> Vec<u8> {
    let mut n = n;
    let mut out = Vec::new();
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 { b |= 0x80; }
        out.push(b);
        if n == 0 { break; }
    }
    out
}

fn build_inner(p: &Project, _vm: &mut Vm, target: &str, _release: bool, out: &Path) -> Result<(), String> {
    let is_web = matches!(target, "web" | "wasm" | "wasm32");
    if is_web {
        #[cfg(unix)]
        { return build_web(p, out); }
        #[cfg(not(unix))]
        { return Err("web artifacts are built by the zap builder binary".into()); }
    }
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

/// Web target (§18.1): the zap host compiled to wasm32-wasip1, with the
/// packed project archive embedded as a `zappr` custom section (legal
/// anywhere in a wasm module, ignored by engines). Emits `app.wasm`
/// plus `404.html`, a self-contained loader carrying a minimal WASI
/// preview1 shim over an in-memory filesystem.
#[cfg(unix)]
fn build_web(p: &Project, out: &Path) -> Result<(), String> {
    // reachability (§12.2): only called code rides in the archive
    let graph = CallGraph::build(p.modules.iter().map(|(m, _, prog)| (m.as_str(), prog)));
    let reachable: HashSet<String> = graph.reachable_from_main();
    if reachable.is_empty() {
        return Err("no `main` module with a `main` fn found".into());
    }
    let reachable_modules: HashSet<String> = p
        .modules
        .iter()
        .filter(|(m, _, _)| reachable.iter().any(|f| f.starts_with(&format!("{m}."))))
        .map(|(m, _, _)| m.clone())
        .collect();
    // the wasm host ships prebuilt inside the zap binary. `zap build`
    // never runs a cross compiler — if the blob is stale, regenerate it
    // with `zap __hostblob web` (maintainer) and commit it.
    let wasm = stamped_blob(HOST_WASM_BLOB).ok_or_else(|| {
        "no wasm host blob matching these sources: run `zap __hostblob web` \
         (needs rustup's wasm32-wasip1 target, maintainer only) and commit \
         src/hosts/wasm32-wasip1.wasm"
    })?;

    // embed the project archive as a `zappr` custom section right after
    // the 8-byte wasm header; valid position for custom sections.
    let archive = pack::pack(p, Some(&reachable_modules))?;
    let name = b"zappr";
    let mut payload_len = u32leb(name.len() as u32);
    payload_len.extend_from_slice(name);
    payload_len.extend_from_slice(&archive);
    let mut section = vec![0x00u8]; // custom section id
    section.extend_from_slice(&u32leb(payload_len.len() as u32));
    section.extend_from_slice(&payload_len);

    let mut artifact = Vec::with_capacity(wasm.len() + section.len() + 200);
    artifact.extend_from_slice(&wasm[..8]);
    artifact.extend_from_slice(&section);
    // §18.4: the license travels with the artifact — a `license` custom
    // section carries the LICENSE text inside the .wasm itself.
    if let Ok(lic) = std::fs::read_to_string(p.root.join("LICENSE")) {
        let lname = b"license";
        let mut lpay = u32leb(lname.len() as u32);
        lpay.extend_from_slice(lname);
        lpay.extend_from_slice(lic.as_bytes());
        let mut lsec = vec![0x00u8];
        lsec.extend_from_slice(&u32leb(lpay.len() as u32));
        lsec.extend_from_slice(&lpay);
        artifact.extend_from_slice(&lsec);
    }
    // fonts ride in the archive as plain assets (§18.1): pack.rs ships
    // non-source files, and the Rust font engine (guifont.rs) reads
    // them from the project root at runtime — no browser fonts, no
    // loader text logic.
    artifact.extend_from_slice(&wasm[8..]);

    // sign (§18.2): trailer is stripped by the html loader before compile
    let artifact = if p.config.sign {
        if let Some(k) = &p.config.sign_key {
            crate::linker::sign(&artifact, Some(&p.root.join(k)))?
        } else {
            crate::linker::sign(&artifact, None)?
        }
    } else {
        artifact
    };
    // §18.1: the web target is exactly two files — app.wasm + 404.html.
    // The name is fixed so the loader (identical bytes for every project)
    // can fetch a relative app.wasm from any static host.
    let dir = out.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let wasm_path = dir.join("app.wasm");
    // §1: web output is `app.wasm + 404.html` — the loader is served
    // as 404.html so static hosts (GitHub Pages) hand it every unmatched
    // path, making location.pathname the real deep-link route (§16.3).
    let html_path = dir.join("404.html");
    std::fs::write(&wasm_path, &artifact)
        .map_err(|e| format!("cannot write {}: {e}", wasm_path.display()))?;

    let wasm_name = "app.wasm";
    let title = p.config.name.clone().unwrap_or_else(|| "zap app".into());
    // §18.4: the license rides as a comment in the web artifact
    let lic_comment = std::fs::read_to_string(p.root.join("LICENSE"))
        .map(|l| {
            let one_line: String = l
                .lines()
                .map(|ln| format!("{} ", ln.trim()))
                .collect::<String>()
                .replace("-->", "--\\x3e")
                .trim()
                .to_string();
            format!("<!--\nLicense:\n{one_line}\n-->\n")
        })
        .unwrap_or_default();
    let js = include_str!("webshim.js")
        .replace("__ZAP_WASM_NAME__", &wasm_name)
        .replace("__ZAP_TITLE__", &title);
    let html = format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{title}</title>\n\
         {lic_comment}\
         <style>body{{background:#111;color:#ddd;font:14px/1.5 monospace;padding:1em;white-space:pre-wrap}}</style>\n\
         </head><body><div id=\"out\"></div><script>\n{js}\n</script></body></html>\n"
    );
    std::fs::write(&html_path, html)
        .map_err(|e| format!("cannot write {}: {e}", html_path.display()))?;

    println!("built {} + {} (wasm32-wasip1, {} bytes, signed={})",
        wasm_path.display(), html_path.display(), artifact.len(), p.config.sign);
    Ok(())
}
