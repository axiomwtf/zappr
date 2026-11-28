//! GitHub dependencies (SPEC §13): clone into a shared cache keyed by
//! commit, verify `resolved:` content on every load, write back on first
//! fetch. A dep is source code, nothing more.

use crate::parser::Program;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One fetched dep: (dep name, checkout dir).
pub struct FetchedDep {
    pub name: String,
    pub dir: PathBuf,
}

/// Parse `github:owner/repo@ref` (ref optional → default branch).
fn parse_spec(spec: &str) -> Result<(String, String, Option<String>), String> {
    let rest = spec
        .strip_prefix("github:")
        .ok_or_else(|| format!("dep spec must start with `github:` — got `{spec}`"))?;
    let (repo, reference) = match rest.rsplit_once('@') {
        Some((r, f)) => (r.to_string(), Some(f.to_string())),
        None => (rest.to_string(), None),
    };
    let mut it = repo.split('/');
    let owner = it.next().unwrap_or("");
    let name = it.next().unwrap_or("");
    if owner.is_empty() || name.is_empty() || it.next().is_some() {
        return Err(format!("bad github dep spec `{spec}` — want github:owner/repo[@ref]"));
    }
    Ok((owner.to_string(), name.to_string(), reference))
}

fn cache_root() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(x).join("zap").join("deps");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".cache").join("zap").join("deps")
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn init_remote(dir: &Path, url: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    git(dir, &["init", "-q"])?;
    git(dir, &["remote", "add", "origin", url])?;
    Ok(())
}

/// recorded form: `owner/repo@commit/treehash`
fn recorded_commit(rec: &str) -> &str {
    rec.split('@')
        .nth(1)
        .and_then(|s| s.split('/').next())
        .unwrap_or("")
}

/// recorded tree hash: `owner/repo@commit/treehash`
fn recorded_tree(rec: &str) -> &str {
    rec.split('@')
        .nth(1)
        .and_then(|s| s.split('/').nth(1))
        .unwrap_or("")
}

// ---------- SHA-256 (§13 verifies content; no external crates) ----------

const SHA_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    n: usize,
    total: u64,
}

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            n: 0,
            total: 0,
        }
    }

    fn block(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.n > 0 {
            let take = (64 - self.n).min(data.len());
            self.buf[self.n..self.n + take].copy_from_slice(&data[..take]);
            self.n += take;
            data = &data[take..];
            if self.n == 64 {
                let b = self.buf;
                self.block(&b);
                self.n = 0;
            }
        }
        while data.len() >= 64 {
            let (blk, rest) = data.split_at(64);
            self.block(blk);
            data = rest;
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.n = data.len();
        }
    }

    fn finish(mut self) -> String {
        let bits = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.n != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        self.h.iter().map(|x| format!("{x:08x}")).collect()
    }
}

/// Content hash of a checkout (§13): every file under `dir` except `.git`,
/// sorted by path, hashed as `path\0len\0content`. Repo-relative paths so
/// the hash is location-independent.
fn tree_hash(dir: &Path) -> Result<String, String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
        for e in entries {
            let e = e.map_err(|e| e.to_string())?;
            let p = e.path();
            if p.file_name().map_or(false, |n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.is_file() {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    files.sort();
    let mut h = Sha256::new();
    for f in &files {
        let rel = f
            .strip_prefix(dir)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        h.update(rel.as_bytes());
        h.update(&[0]);
        let data = std::fs::read(f).map_err(|e| format!("cannot read {}: {e}", f.display()))?;
        h.update(&(data.len() as u64).to_le_bytes());
        h.update(&[0]);
        h.update(&data);
    }
    Ok(h.finish())
}

/// SHA-256 hex digest — shared with the AST cache (§18 content-hashed).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

/// Fetch all githubDeps — direct and transitive (§13). Deps bring their
/// own `githubDeps`; the full graph is resolved into one flat lock. The
/// lock counts repos, not names: two names for the same repo must agree
/// on one commit, else it's an error you resolve by hand. Every build
/// re-hashes the checkout (SHA-256 of every file, sorted) and compares it
/// to `resolved:` — mismatch is a hard error (§13 verify, never hope).
///
/// Returns deps (direct first, then transitive keyed `owner/repo`) plus
/// newly-written resolved entries the caller must persist into Zappr.yaml.
pub fn fetch_all(
    deps: &BTreeMap<String, String>,
    resolved: &BTreeMap<String, String>,
) -> Result<(Vec<FetchedDep>, Vec<(String, String)>), String> {
    let mut out: Vec<FetchedDep> = Vec::new();
    let mut pending: Vec<(String, String)> = Vec::new();
    // repo path → the commit the lock settled on; a second name for the
    // same repo must agree (§13 — the lock counts repos, not names)
    let mut repo_commit: BTreeMap<String, String> = BTreeMap::new();
    let mut fetched_repos: Vec<String> = Vec::new();

    // work queue: (lock key, spec, resolved entries of the Zappr.yaml that
    // declared it). Direct deps use their app name as key; transitive deps
    // use `owner/repo`.
    let mut queue: Vec<(String, String, BTreeMap<String, String>)> = deps
        .iter()
        .map(|(k, v)| (k.clone(), v.clone(), resolved.clone()))
        .collect();
    let mut queued_keys: Vec<String> = deps.keys().cloned().collect();

    while let Some((key, spec, parent_resolved)) = queue.pop() {
        let (owner, repo, reference) = parse_spec(&spec)?;
        let repo_path = format!("{owner}/{repo}");
        let url = format!("https://github.com/{owner}/{repo}.git");
        let base = cache_root().join(format!("{owner}__{repo}"));

        // Same repo through two names — one commit, or it's a diamond (§13)
        if let Some(seen) = repo_commit.get(&repo_path) {
            let want = parent_resolved
                .get(&key)
                .map(|r| recorded_commit(r).to_string());
            if let Some(want) = want {
                if want != *seen {
                    return Err(format!(
                        "deps `{key}` and the lock disagree on {repo_path} — {want} vs {seen}; two names for one repo must agree on one commit (SPEC §13, resolve by hand)"
                    ));
                }
            }
            // same repo, same commit (or floating): one checkout serves
            // both — no second module load
            continue;
        }
        repo_commit.insert(repo_path.clone(), String::new());

        let dir = if let Some(rec) = parent_resolved.get(&key).or_else(|| resolved.get(&repo_path)) {
            let commit = recorded_commit(rec).to_string();
            let want_tree = recorded_tree(rec).to_string();
            if commit.is_empty() || want_tree.is_empty() {
                return Err(format!("dep `{key}`: malformed resolved entry `{rec}` — want owner/repo@commit/tree"));
            }
            let cdir = base.join(&commit);
            if !cdir.join(".git").exists() {
                init_remote(&cdir, &url)?;
                git(&cdir, &["fetch", "-q", "--depth", "1", "origin", &commit])?;
                git(&cdir, &["checkout", "-q", "FETCH_HEAD"])?;
            }
            let head = git(&cdir, &["rev-parse", "HEAD"])?;
            if head != commit {
                return Err(format!(
                    "dep `{key}`: cache poisoned — HEAD {head} != resolved {commit}"
                ));
            }
            // verify, never hope: re-hash the checkout on every build
            let got_tree = tree_hash(&cdir)?;
            if got_tree != want_tree {
                return Err(format!(
                    "dep `{key}`: content mismatch — resolved tree {want_tree}, checkout hashes to {got_tree} (SPEC §13: upstream rewrite or poisoned cache). Delete the `resolved:` entry for `{key}` to re-resolve deliberately."
                ));
            }
            repo_commit.insert(repo_path.clone(), commit);
            cdir
        } else {
            // first fetch: clone the requested ref (or default branch),
            // then re-key the checkout by commit so cache is content-stable.
            let work = base.join("work");
            if !work.join(".git").exists() {
                init_remote(&work, &url)?;
            }
            let reference = reference.clone().unwrap_or_else(|| "HEAD".into());
            git(&work, &["fetch", "-q", "--depth", "1", "origin", &reference])
                .map_err(|e| format!("dep `{key}`: cannot fetch `{reference}` from {url}: {e}"))?;
            git(&work, &["checkout", "-q", "FETCH_HEAD"])?;
            let commit = git(&work, &["rev-parse", "HEAD"])?;
            let tree = tree_hash(&work)?;
            let final_dir = base.join(&commit);
            if final_dir.exists() {
                let _ = std::fs::remove_dir_all(&work);
            } else {
                std::fs::create_dir_all(base.parent().unwrap_or(&base)).map_err(|e| e.to_string())?;
                std::fs::rename(&work, &final_dir)
                    .map_err(|e| format!("cannot move dep checkout: {e}"))?;
            }
            pending.push((key.clone(), format!("{owner}/{repo}@{commit}/{tree}")));
            repo_commit.insert(repo_path.clone(), commit);
            final_dir
        };

        fetched_repos.push(repo_path.clone());
        out.push(FetchedDep {
            name: key.clone(),
            dir: dir.clone(),
        });

        // transitive graph (§13): the dep's own githubDeps join the same
        // flat lock, keyed by repo. Its resolved: entries verify its pins.
        let dep_yaml = dir.join("Zappr.yaml");
        if let Ok(text) = std::fs::read_to_string(&dep_yaml) {
            let cfg = crate::config::parse(&text)
                .map_err(|e| format!("dep `{key}`: {}", e))?;
            for (_tname, tspec) in &cfg.github_deps {
                let tok = tspec
                    .strip_prefix("github:")
                    .ok_or_else(|| format!("dep `{key}`: bad dep spec `{tspec}`"))?;
                let trepo = tok.split('@').next().unwrap_or("");
                let tkey = trepo.to_string();
                if !queued_keys.contains(&tkey) && !fetched_repos.iter().any(|r| r == trepo) {
                    queued_keys.push(tkey.clone());
                    queue.push((tkey, tspec.clone(), cfg.resolved.clone()));
                }
            }
        }
    }
    Ok((out, pending))
}

/// Load a dep's zap/ modules. Module names fuse as usual; the dep key
/// only selects the repo — `use.` sees the dep's own module names.
pub fn load_dep_modules(
    dep: &FetchedDep,
    include_tests: bool,
) -> Result<Vec<(String, PathBuf, Program)>, String> {
    let src = dep.dir.join("zap");
    if !src.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    crate::project::collect_znz_pub(&src, &src, &mut files)?;
    let mut out = Vec::new();
    for (mname, path) in files {
        if !include_tests && mname.starts_with("tests") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("dep `{}`: cannot read {}: {e}", dep.name, path.display()))?;
        let prog = crate::astcache::parse_cached(&text).map_err(|e| {
            format!(
                "dep `{}` {}:{}:{}: parse error: {}",
                dep.name, path.display(), e.line, e.col, e.msg
            )
        })?;
        out.push((mname, path, prog));
    }
    Ok(out)
}

/// Rewrite the `resolved:` block in Zappr.yaml with the merged map.
/// Replaces the existing top-level `resolved:` block in place (preserving
/// all other keys and comments), or appends one at EOF.
pub fn write_resolved(root: &Path, map: &BTreeMap<String, String>) -> Result<(), String> {
    let yaml_path = root.join("Zappr.yaml");
    let src = std::fs::read_to_string(&yaml_path).map_err(|e| e.to_string())?;
    let mut block = String::from("resolved:\n");
    for (k, v) in map {
        block.push_str(&format!("  {k}: {v}\n"));
    }
    let lines: Vec<&str> = src.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut replaced = false;
    while i < lines.len() {
        let l = lines[i];
        if !replaced && l.starts_with("resolved:") {
            // skip the old block: indented lines following the key
            i += 1;
            while i < lines.len() && (lines[i].starts_with(' ') || lines[i].trim().is_empty()) {
                i += 1;
            }
            out.push_str(&block);
            replaced = true;
            continue;
        }
        out.push_str(l);
        out.push('\n');
        i += 1;
    }
    if !replaced {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&block);
    }
    std::fs::write(&yaml_path, out).map_err(|e| e.to_string())
}
