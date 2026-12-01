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
    // the runtime archive is linked into the artifact but lives in the lib
    // crate — the exe hash above does not cover zaprt/zaprt_ext changes, so
    // hash the runtime sources directly
    let manifest = env!("CARGO_MANIFEST_DIR");
    for f in ["src/zaprt.rs", "src/zaprt_ext.rs"] {
        if let Ok(b) = std::fs::read(std::path::Path::new(manifest).join(f)) {
            b.hash(&mut h);
        }
    }
    h.finish()
}

fn build_inner(p: &Project, target: &str, release: bool, out: &std::path::Path) -> Result<(), String> {
    if !matches!(target, "linux" | "linux-x86_64" | "windows" | "windows-x86_64") {
        return Err(format!(
            "target '{target}' is not supported by the LLVM backend (linux-x86_64, windows-x86_64)"
        ));
    }
    crate::llgen::compile(p, release, out, target)?;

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
    let arch = if matches!(target, "windows" | "windows-x86_64") {
        "x86_64-w64-windows-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    };
    println!("built {} (native, {}{})", out.display(), arch,
        if p.config.sign { ", signed" } else { "" });
    Ok(())
}

/// Link the emitted object with the runtime archive (§18.1): the archive
/// is this crate built as a staticlib (renderer + zaprt), so the artifact
/// needs nothing external but libc.
pub fn link_artifact(obj: &std::path::Path, out: &std::path::Path, target: &str) -> Result<(), String> {
    let rt = runtime_archive(target)?;
    if matches!(target, "windows" | "windows-x86_64") {
        link_windows(obj, &rt, out)
    } else {
        let mut cmd = std::process::Command::new("clang");
        cmd.arg(obj)
            .arg(&rt)
            .arg("-o").arg(out)
            .args(["-lm", "-lpthread", "-ldl"]);
        // ZAP_WATCH=1 links the zaprt_ext malloc interposers for heap debugging
        if std::env::var("ZAP_WATCH").is_ok() {
            cmd.args([
                "-Wl,--wrap=malloc",
                "-Wl,--wrap=free",
                "-Wl,--wrap=realloc",
                "-Wl,--wrap=calloc",
            ]);
        }
        let status = cmd.output()
            .map_err(|e| format!("LLVM backend: cannot run clang linker: {e}"))?;
        if !status.status.success() {
            return Err(format!(
                "LLVM backend: link failed:\n{}",
                String::from_utf8_lossy(&status.stderr)
            ));
        }
        Ok(())
    }
}

/// Build (or reuse) the runtime staticlib for `target` (§18.1). Built with
/// cargo from the compiler's own source: the Rust GUI runtime is part of
/// the artifact, so the runtime archive rebuilds only when the compiler
/// does. LTO is off and CGUs are wide so the archive stays module-shaped.
fn runtime_archive(target: &str) -> Result<std::path::PathBuf, String> {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let base = std::env::var("XDG_CACHE_HOME").map(std::path::PathBuf::from).ok()
        .or_else(|| std::env::var("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")).ok())
        .unwrap_or_else(std::env::temp_dir);
    let windows = matches!(target, "windows" | "windows-x86_64");
    let tdir = base.join("zap").join("runtime").join(if windows { "win" } else { "host" });
    let _ = std::fs::create_dir_all(&tdir);
    let a = if windows {
        tdir.join("x86_64-pc-windows-gnu").join("release").join("libzapgui.a")
    } else {
        tdir.join("release").join("libzapgui.a")
    };
    if a.exists() {
        // rebuild when any runtime source is newer than the archive —
        // zaprt/zaprt_ext changes must reach already-cached builds
        let stale = std::fs::read_dir(std::path::Path::new(manifest).join("src"))
            .map(|rd| {
                let am = std::fs::metadata(&a).and_then(|m| m.modified()).ok();
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().map(|x| x == "rs").unwrap_or(false))
                    .any(|e| {
                        am.map(|t| {
                            e.path()
                                .metadata()
                                .and_then(|m| m.modified())
                                .map(|mt| mt > t)
                                .unwrap_or(false)
                        })
                        .unwrap_or(false)
                    })
            })
            .unwrap_or(false);
        if !stale {
            return Ok(a);
        }
    }
    let mut cmd = std::process::Command::new("cargo");
    cmd.current_dir(manifest)
        .arg("build").arg("--release").arg("--lib")
        .arg("--no-default-features")
        .env("CARGO_TARGET_DIR", &tdir)
        .env("CARGO_PROFILE_RELEASE_LTO", "off")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16")
        .env("CARGO_PROFILE_RELEASE_DEBUG", "0");
    if windows {
        // the windows-gnu std must be installed for the active toolchain
        cmd.arg("--target").arg("x86_64-pc-windows-gnu")
            .env("RUSTUP_TOOLCHAIN", "stable");
    }
    let st = cmd.output().map_err(|e| format!("runtime archive: cannot run cargo: {e}"))?;
    if !st.status.success() {
        return Err(format!(
            "runtime archive build failed:\n{}",
            String::from_utf8_lossy(&st.stderr)
        ));
    }
    if !a.exists() {
        return Err(format!("runtime archive missing after build: {}", a.display()));
    }
    Ok(a)
}

/// Windows cross-link: lld-link with the mingw-w64 CRT (crt2.o, startup,
/// libgcc) plus the import libraries Rust std and msvcrt need. The mingw
/// runtime is discovered via ZAP_MINGW, ~/.local/zap-mingw, or the system
/// /usr prefix (SPEC §18.1.3).
fn link_windows(obj: &std::path::Path, rt: &std::path::Path, out: &std::path::Path) -> Result<(), String> {
    let sys = mingw_sysroot()?;
    let mg = sys.join("x86_64-w64-mingw32").join("lib");
    let gccdir = std::fs::read_dir(sys.join("lib").join("gcc").join("x86_64-w64-mingw32"))
        .map_err(|_| "windows target: no lib/gcc/x86_64-w64-mingw32 under the mingw prefix".to_string())?
        .filter_map(|e| e.ok())
        .find(|e| e.path().is_dir())
        .map(|e| e.path())
        .ok_or_else(|| "windows target: empty lib/gcc/x86_64-w64-mingw32".to_string())?;
    let args: Vec<String> = vec![
        "-out:".to_string() + &out.display().to_string(),
        "-entry:mainCRTStartup".into(),
        "-subsystem:console".into(),
        obj.display().to_string(),
        mg.join("crt2.o").display().to_string(),
        gccdir.join("crtbegin.o").display().to_string(),
        mg.join("libmingw32.a").display().to_string(),
        gccdir.join("libgcc.a").display().to_string(),
        gccdir.join("libgcc_eh.a").display().to_string(),
        mg.join("libmingwex.a").display().to_string(),
        rt.display().to_string(),
        mg.join("libmsvcrt.a").display().to_string(),
        mg.join("libkernel32.a").display().to_string(),
        mg.join("libuser32.a").display().to_string(),
        mg.join("libgdi32.a").display().to_string(),
        mg.join("libshell32.a").display().to_string(),
        mg.join("libcomdlg32.a").display().to_string(),
        mg.join("libwinmm.a").display().to_string(),
        mg.join("libimm32.a").display().to_string(),
        mg.join("libdwmapi.a").display().to_string(),
        mg.join("libuxtheme.a").display().to_string(),
        mg.join("libadvapi32.a").display().to_string(),
        mg.join("libws2_32.a").display().to_string(),
        mg.join("libbcrypt.a").display().to_string(),
        mg.join("libuserenv.a").display().to_string(),
        mg.join("libntdll.a").display().to_string(),
        mg.join("libcfgmgr32.a").display().to_string(),
        mg.join("librpcrt4.a").display().to_string(),
        mg.join("libsynchronization.a").display().to_string(),
        gccdir.join("crtend.o").display().to_string(),
    ];
    let status = std::process::Command::new("lld-link")
        .args(&args)
        .output()
        .map_err(|e| format!("LLVM backend: cannot run lld-link: {e}"))?;
    if !status.status.success() {
        return Err(format!(
            "LLVM backend: link failed:\n{}",
            String::from_utf8_lossy(&status.stderr)
        ));
    }
    Ok(())
}

fn mingw_sysroot() -> Result<std::path::PathBuf, String> {
    if let Some(p) = std::env::var_os("ZAP_MINGW") {
        let p = std::path::PathBuf::from(p);
        if p.join("x86_64-w64-mingw32").join("lib").join("crt2.o").exists() {
            return Ok(p);
        }
        return Err(format!("ZAP_MINGW={} has no x86_64-w64-mingw32/lib/crt2.o", p.display()));
    }
    if let Ok(home) = std::env::var("HOME") {
        let p = std::path::PathBuf::from(&home).join(".local").join("zap-mingw");
        if p.join("x86_64-w64-mingw32").join("lib").join("crt2.o").exists() {
            return Ok(p);
        }
    }
    let p = std::path::PathBuf::from("/usr");
    if p.join("x86_64-w64-mingw32").join("lib").join("crt2.o").exists() {
        return Ok(p);
    }
    Err("windows target: mingw-w64 runtime not found — install it to ~/.local/zap-mingw (usr tree with x86_64-w64-mingw32/lib/crt2.o) or set ZAP_MINGW".into())
}
