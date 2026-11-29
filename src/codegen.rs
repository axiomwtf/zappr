//! Artifact build (SPEC §18.1, §20, §21).
//! `zap build` compiles the project to a native executable with LLVM:
//! reachable Zappr functions lower to LLVM IR, llvm-sys emits a native
//! object, and the system clang links it. The artifact needs nothing
//! external at run time but libc.

use crate::project::Project;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

/// `zap build` entry point — content-hash artifact cache (§21).
/// `release` selects dist/release vs dist/debug.
pub fn build(p: &Project, target: &str, release: bool) -> Result<(), String> {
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

    let out = artifact_path(p, target, release);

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

    build_inner(p, target, release, &out)?;

    // populate cache
    if let Ok(bytes) = std::fs::read(&out) {
        let _ = std::fs::write(&cfile, &bytes);
        let _ = std::fs::write(&meta, format!("target={target}"));
    }
    Ok(())
}

/// dist/{debug|release}/<name>[.exe] under the project root (§18.1)
fn artifact_path(p: &Project, target: &str, release: bool) -> PathBuf {
    let name = p.config.name.clone().unwrap_or_else(|| "app".into());
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let dir = p.root.join("dist").join(if release { "release" } else { "debug" });
    let _ = std::fs::create_dir_all(&dir);
    let stem = dir.join(&safe);
    match target {
        "windows" | "windows-x86_64" => stem.with_extension("exe"),
        _ => stem,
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
/// sources, Zappr.yaml, cli files, sign key, target, tool version (§21).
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
    // the compiler binary is part of the artifact: a different zap build
    // invalidates every cached artifact
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(b) = std::fs::read(&exe) { b.hash(&mut h); }
    }
    h.finish()
}

fn build_inner(p: &Project, target: &str, release: bool, out: &std::path::Path) -> Result<(), String> {
    if !matches!(target, "linux" | "linux-x86_64") {
        return Err(format!(
            "target '{target}' is not supported by the LLVM backend yet (linux-x86_64 only)"
        ));
    }
    crate::llgen::compile(p, release, out)?;

    // sign the artifact (§18.2) — trailer keeps the binary directly runnable
    if p.config.sign {
        let bytes = std::fs::read(out).map_err(|e| format!("cannot read {}: {e}", out.display()))?;
        let signed = if let Some(k) = &p.config.sign_key {
            // signKey is project-relative (§18.2)
            crate::linker::sign(&bytes, Some(&p.root.join(k)))?
        } else {
            crate::linker::sign(&bytes, None)?
        };
        std::fs::write(out, &signed).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    }
    println!("built {} (native, x86_64-unknown-linux-gnu{})", out.display(),
        if p.config.sign { ", signed" } else { "" });
    Ok(())
}
