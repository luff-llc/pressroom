//! The repository's rules, written as a test instead of as sentences in AGENTS.md
//! (Galley D93/D94: "write the law, not just the doc"). The same file is copied unchanged
//! between LUFF's Rust repositories; anything repository-specific goes in the constants at
//! the top.
//!
//! Run: `cargo test --test repo_rules`. Files are read as staged in the index (what a commit
//! would hold). Pressroom has no dependencies, so this copy reads Cargo.lock as text instead of
//! `cargo metadata`, and its decisions live in Galley.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

/// Tracked files allowed over `MAX_BYTES` (vendored vectors and the like).
const LARGE_FILE_ALLOWLIST: &[&str] = &[];
const MAX_BYTES: u64 = 1024 * 1024;
/// Files that hold synthetic keys or tokens on purpose (test fixtures).
const SYNTHETIC_KEY_FILES: &[&str] = &[];
/// This repository's own crate.
const OWN_CRATE: &str = "pressroom";
/// Licences an allowlisted dependency may name.
const PERMISSIVE: &[&str] = &[
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "0BSD",
    "ISC",
    "Zlib",
    "Unlicense",
    "CC0-1.0",
    "BSL-1.0",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "LLVM-exception",
];

// Cargo runs tests from the package root. A shared build lane can reuse a test
// executable compiled under another checkout, so never bake that path into it.
fn git_ok(args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

fn git(args: &[&str]) -> Vec<u8> {
    git_ok(args).unwrap_or_else(|| panic!("git {args:?} failed"))
}

fn root() -> String {
    let out = String::from_utf8_lossy(&git(&["rev-parse", "--show-toplevel"])).into_owned();
    out.trim_end_matches(['\n', '\r']).to_owned()
}

/// One file as staged in the index.
struct Staged {
    path: String,
    bytes: Vec<u8>,
}

/// Every staged regular file and its content, read from the index with `git cat-file --batch`.
/// Symlinks and submodules are not files and are left out.
fn staged() -> Vec<Staged> {
    let list = git(&["ls-files", "-s", "-z", "--full-name", ":/"]);
    let mut entries = vec![];
    for rec in list.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = rec
            .iter()
            .position(|b| *b == b'\t')
            .expect("ls-files -s has a tab");
        let meta = String::from_utf8_lossy(&rec[..tab]).into_owned();
        let path = String::from_utf8_lossy(&rec[tab + 1..]).into_owned();
        let mut parts = meta.split(' ');
        let mode = parts.next().unwrap_or("");
        let sha = parts.next().unwrap_or("").to_owned();
        if mode.starts_with("100") {
            entries.push((path, sha));
        }
    }
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git cat-file runs");
    let mut stdin = child.stdin.take().expect("stdin");
    let shas: Vec<String> = entries.iter().map(|(_, s)| s.clone()).collect();
    let writer = std::thread::spawn(move || {
        for s in shas {
            writeln!(stdin, "{s}").expect("write to cat-file");
        }
    });
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut files = vec![];
    for (path, _) in entries {
        let mut header = String::new();
        out.read_line(&mut header).expect("cat-file header");
        let size: usize = header
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("cat-file: {header}"));
        let mut bytes = vec![0; size + 1]; // the content and its trailing newline
        out.read_exact(&mut bytes).expect("cat-file content");
        bytes.truncate(size);
        files.push(Staged { path, bytes });
    }
    writer.join().expect("writer");
    child.wait().expect("cat-file ends");
    files
}

fn fail_if(problems: Vec<String>, rule: &str, fix: &str) {
    assert!(
        problems.is_empty(),
        "{rule}:\n  {}\nFix: {fix}",
        problems.join("\n  ")
    );
}

// ── Dependencies: none unless docs/references.md names it, its version and its licence ──

/// Every locked `(name, version)` in a Cargo.lock.
pub fn locked(lock: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut name: Option<String> = None;
    for line in lock.lines() {
        if let Some(n) = line
            .strip_prefix("name = \"")
            .and_then(|r| r.strip_suffix('"'))
        {
            name = Some(n.to_owned());
        } else if let Some(v) = line
            .strip_prefix("version = \"")
            .and_then(|r| r.strip_suffix('"'))
        {
            if let Some(n) = name.take() {
                out.push((n, v.to_owned()));
            }
        }
    }
    out
}

/// What is missing from the allowlist for one locked crate, if anything: a line of
/// `docs/references.md` must name it in backticks, its exact version and a permissive licence.
pub fn allowlist_problem(refs: &str, name: &str, version: &str) -> Option<String> {
    let lines: Vec<&str> = refs
        .lines()
        .filter(|l| l.contains(&format!("`{name}`")))
        .collect();
    if lines.is_empty() {
        return Some(format!(
            "{name} {version} is locked but not named in docs/references.md"
        ));
    }
    let licensed = |l: &str| {
        l.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .any(|w| PERMISSIVE.contains(&w.trim_matches(['(', ')', '.'])))
    };
    if !lines.iter().any(|l| l.contains(version) && licensed(l)) {
        return Some(format!(
            "{name}: docs/references.md does not give version {version} and a permissive licence on its line"
        ));
    }
    None
}

#[test]
fn allowlist_shapes() {
    let lock = "[[package]]\nname = \"pressroom\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"libc\"\nversion = \"0.2.1\"\n";
    assert_eq!(
        locked(lock),
        vec![
            ("pressroom".into(), "1.0.0".into()),
            ("libc".into(), "0.2.1".into())
        ]
    );
    let refs = "- `libc` 0.2.1, MIT OR Apache-2.0: no std binding for getrlimit.\n";
    assert_eq!(allowlist_problem(refs, "libc", "0.2.1"), None);
    assert!(
        allowlist_problem(refs, "libc", "0.2.2").is_some(),
        "a new version needs a new line"
    );
    assert!(allowlist_problem("Talks about `libc` in passing.", "libc", "0.2.1").is_some());
    assert!(allowlist_problem("- `x` 1.0, GPL-3.0", "x", "1.0").is_some());
}

#[test]
fn every_dependency_is_on_the_allowlist() {
    let root = root();
    let lock = std::fs::read_to_string(format!("{root}/Cargo.lock")).expect("Cargo.lock");
    let refs =
        std::fs::read_to_string(format!("{root}/docs/references.md")).expect("docs/references.md");
    let problems: Vec<String> = locked(&lock)
        .into_iter()
        .filter(|(n, _)| n != OWN_CRATE)
        .filter_map(|(n, v)| allowlist_problem(&refs, &n, &v))
        .collect();
    fail_if(
        problems,
        "dependencies",
        "remove it, or add a line to docs/references.md first: `name`, version, licence (MIT, Apache-2.0 or BSD) and why std is not enough",
    );
}

// ── Secrets: no private keys, live tokens or secrets files ──

/// True when a file of this name is a secrets file whatever it holds.
pub fn secrets_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let sample = [".example", ".sample", ".template"]
        .iter()
        .any(|s| name.ends_with(s));
    if sample {
        return false;
    }
    name == ".env"
        || name.starts_with(".env.")
        || name == ".dev.vars"
        || name.starts_with(".dev.vars.")
        || [".p12", ".pfx", ".key", ".keystore", ".jks"]
            .iter()
            .any(|e| name.ends_with(e))
        || (name.contains("enrollment") && name.ends_with(".json"))
}

/// Files whose `NAME = value` settings are read for secret-named values.
fn config_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    [
        ".toml", ".yaml", ".yml", ".json", ".jsonc", ".ini", ".conf", ".cfg", ".vars", ".plist",
    ]
    .iter()
    .any(|e| name.ends_with(e))
        || name.starts_with(".env")
        || name.starts_with(".dev.vars")
}

fn looks_random(value: &str) -> bool {
    let distinct = value.chars().collect::<HashSet<_>>().len();
    let lower = value.to_ascii_lowercase();
    value.len() >= 20
        && distinct >= 10
        && ![
            "example",
            "changeme",
            "placeholder",
            "dummy",
            "xxxx",
            "${",
            "<",
            "{{",
        ]
        .iter()
        .any(|w| lower.contains(w))
}

/// Names the kind of secret in `text`, if any. `config` turns on the secret-named setting rule.
/// Samples in tests are assembled at runtime so that this file never matches itself.
pub fn secret_in(text: &str, config: bool) -> Option<&'static str> {
    let pem = [concat!("-----BEG", "IN "), concat!("PRIVATE", " KEY-----")];
    if text
        .lines()
        .any(|l| l.contains(pem[0]) && l.contains(pem[1]))
    {
        return Some("PEM private key");
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    for object in compact.split(['{', '}']) {
        if object.contains("\"kty\":") {
            let oct = object.contains("\"kty\":\"oct\"") && object.contains("\"k\":\"");
            if oct || object.contains("\"d\":\"") {
                return Some("private JWK");
            }
        }
    }
    for (prefix, min, what) in [
        ("ghp_", 36, "GitHub token"),
        ("github_pat_", 40, "GitHub token"),
        ("sk-ant-", 30, "Anthropic key"),
        ("sk-proj-", 30, "OpenAI key"),
        ("xoxb-", 20, "Slack token"),
        ("AKIA", 16, "AWS key id"),
    ] {
        for (i, _) in text.match_indices(prefix) {
            let tail: String = text[i + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if tail.len() >= min && looks_random(&tail) {
                return Some(what);
            }
        }
    }
    if config {
        for line in text.lines() {
            let Some((name, value)) = line.split_once(['=', ':']) else {
                continue;
            };
            let name = name.trim().trim_matches('"').to_ascii_uppercase();
            let value = value.trim().trim_end_matches(',').trim_matches(['"', '\'']);
            let secret_name = [
                "SECRET",
                "TOKEN",
                "PASSWORD",
                "API_KEY",
                "APIKEY",
                "PRIVATE_KEY",
            ]
            .iter()
            .any(|w| name.contains(w));
            if secret_name && !value.contains(' ') && looks_random(value) {
                return Some("secret-named setting with a value");
            }
        }
    }
    None
}

#[test]
fn secret_shapes() {
    let pem = format!(
        "{}{}",
        concat!("-----BEG", "IN EC "),
        concat!("PRIVATE", " KEY-----")
    );
    assert_eq!(secret_in(&pem, false), Some("PEM private key"));
    let d = "d";
    let jwk = format!("{{\"kty\":\"EC\",\"{d}\":\"abc\"}}");
    assert_eq!(secret_in(&jwk, false), Some("private JWK"));
    let oct = format!("{{\"kty\":\"oct\",\"{}\":\"abc\"}}", "k");
    assert_eq!(secret_in(&oct, false), Some("private JWK"));
    let public = format!("{{\"kty\":\"EC\",\"x\":\"abc\"}} {{\"{d}\":\"not a key\"}}");
    assert_eq!(
        secret_in(&public, false),
        None,
        "a public JWK beside a field named d"
    );
    let token = format!("{}{}", "ghp_", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5");
    assert_eq!(secret_in(&token, false), Some("GitHub token"));
    let placeholder = format!("{}{}", "ghp_", "x".repeat(40));
    assert_eq!(
        secret_in(&placeholder, false),
        None,
        "a placeholder is not a token"
    );
    let setting = format!(
        "{} = \"{}\"",
        "ROOM_TOKEN_SECRET", "q8Zr2LmP0vXa7Kd4NcTy1Be6"
    );
    assert_eq!(
        secret_in(&setting, true),
        Some("secret-named setting with a value")
    );
    assert_eq!(
        secret_in(&setting, false),
        None,
        "only config files are read for settings"
    );
    let empty = format!("{} = \"\"\n{} = \"${{ROOM}}\"", "ROOM_TOKEN", "API_KEY");
    assert_eq!(secret_in(&empty, true), None);
    assert!(secrets_file(".env") && secrets_file("a/.dev.vars.prod") && secrets_file("x.p12"));
    assert!(secrets_file("enrollment-mac.json"));
    assert!(!secrets_file(".env.example") && !secrets_file("src/enrollment.rs"));
}

#[test]
fn no_secrets_are_staged() {
    let mut problems = vec![];
    for f in staged() {
        if SYNTHETIC_KEY_FILES.contains(&f.path.as_str()) {
            continue;
        }
        if secrets_file(&f.path) {
            problems.push(format!("{}: a secrets file is tracked", f.path));
            continue;
        }
        let text = String::from_utf8_lossy(&f.bytes);
        if let Some(what) = secret_in(&text, config_file(&f.path)) {
            problems.push(format!("{}: {what}", f.path));
        }
    }
    fail_if(
        problems,
        "secrets (known shapes only; never commit secrets, keys or enrollment files)",
        "remove it from the tree and from history, rotate it, and use a synthetic fixture (list it in SYNTHETIC_KEY_FILES)",
    );
}

// ── Build output: no compiled or generated files ──

/// Why a staged file is build output, if it is. `manifests` holds the directories that have
/// a `Cargo.toml`, `package.json` or `Package.swift`, so `build/` counts only beside one.
pub fn build_output(path: &str, bytes: &[u8], manifests: &HashSet<String>) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    let dirs = &segments[..segments.len() - 1];
    for (i, d) in dirs.iter().enumerate() {
        let parent = dirs[..i].join("/");
        let always = [
            "target",
            "node_modules",
            "dist",
            ".build",
            ".wrangler",
            ".cloudflare",
        ];
        if always.contains(d) || (*d == "build" && (i == 0 || manifests.contains(&parent))) {
            return Some(format!("in a build directory ({d}/)"));
        }
    }
    let name = segments[segments.len() - 1];
    let compiled = [
        ".a", ".rlib", ".rmeta", ".o", ".so", ".dylib", ".dll", ".exe", ".class", ".wasm", ".pdb",
    ];
    if let Some(ext) = compiled.iter().find(|e| name.ends_with(*e)) {
        return Some(format!("compiled file ({ext})"));
    }
    let magic: [(&[u8], &str); 8] = [
        (b"\x7fELF", "ELF binary"),
        (b"\xfe\xed\xfa\xce", "Mach-O binary"),
        (b"\xfe\xed\xfa\xcf", "Mach-O binary"),
        (b"\xce\xfa\xed\xfe", "Mach-O binary"),
        (b"\xcf\xfa\xed\xfe", "Mach-O binary"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary or Java class"),
        (b"\xca\xfe\xba\xbf", "Mach-O universal binary"),
        (b"\0asm", "WebAssembly module"),
    ];
    if let Some((_, what)) = magic.iter().find(|(m, _)| bytes.starts_with(m)) {
        return Some((*what).into());
    }
    if bytes.starts_with(b"!<arch>\n") {
        return Some("static library archive".into());
    }
    if bytes.starts_with(b"MZ") && bytes.len() >= 64 {
        let at = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
        if bytes.get(at..at + 4) == Some(b"PE\0\0") {
            return Some("PE binary".into());
        }
    }
    let size = bytes.len() as u64;
    if size > MAX_BYTES && !LARGE_FILE_ALLOWLIST.contains(&path) {
        return Some(format!("{size} bytes, over {MAX_BYTES}"));
    }
    None
}

fn manifests(paths: &[&str]) -> HashSet<String> {
    paths
        .iter()
        .filter_map(|p| {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            ["Cargo.toml", "package.json", "Package.swift"]
                .contains(&name)
                .then(|| dir.to_owned())
        })
        .collect()
}

#[test]
fn build_output_shapes() {
    let m = manifests(&["packages/a/package.json", "Cargo.toml"]);
    assert!(build_output("target/debug/x", b"", &m).is_some());
    assert!(build_output("packages/a/dist/x.js", b"", &m).is_some());
    assert!(build_output("packages/a/build/x.js", b"", &m).is_some());
    assert!(build_output("build/x.js", b"", &m).is_some());
    assert!(
        build_output("docs/build/notes.md", b"", &m).is_none(),
        "docs/build is prose"
    );
    assert!(build_output("App/.build/debug/x", b"", &m).is_some());
    assert!(build_output("x.wasm", b"\0asm\x01", &m).is_some());
    assert!(build_output("lib/libx.a", b"", &m).is_some());
    assert!(build_output("bin/x", b"\xca\xfe\xba\xbf", &m).is_some());
    assert!(build_output("notes.txt", b"MZ is a postcode", &m).is_none());
    let mut pe = vec![0u8; 128];
    pe[..2].copy_from_slice(b"MZ");
    pe[60] = 64;
    pe[64..68].copy_from_slice(b"PE\0\0");
    assert!(build_output("x", &pe, &m).is_some());
    let big = vec![b'{'; MAX_BYTES as usize + 1];
    assert!(build_output("big.json", &big, &m).is_some());
    assert!(build_output("src/lib.rs", b"//", &m).is_none());
}

#[test]
fn no_build_output_is_staged() {
    let files = staged();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let m = manifests(&paths);
    let problems: Vec<String> = files
        .iter()
        .filter_map(|f| build_output(&f.path, &f.bytes, &m).map(|why| format!("{}: {why}", f.path)))
        .collect();
    fail_if(
        problems,
        "build output",
        "`git rm --cached` it and add it to .gitignore; a needed large file goes in LARGE_FILE_ALLOWLIST",
    );
}
