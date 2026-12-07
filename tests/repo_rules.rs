//! The repository's rules, written as a test instead of as sentences in AGENTS.md
//! (Galley D93/D94: "write the law, not just the doc"). The same file is meant to be copied
//! unchanged between LUFF's Rust repositories; anything repository-specific goes in the
//! constants at the top.
//!
//! Run: `cargo test --test repo_rules`. Pressroom has no dependencies, so this copy reads
//! Cargo.lock as text instead of `cargo metadata`, and its decisions live in Galley.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Tracked files allowed over `MAX_BYTES` (vendored vectors and the like).
const LARGE_FILE_ALLOWLIST: &[&str] = &[];
const MAX_BYTES: u64 = 1024 * 1024;
/// This repository's own crate.
const OWN_CRATE: &str = "pressroom";
/// Files that hold synthetic keys on purpose (test fixtures).
const SYNTHETIC_KEY_FILES: &[&str] = &[];

fn root() -> PathBuf {
    let out = git(&["rev-parse", "--show-toplevel"]);
    PathBuf::from(out.trim())
}

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("git prints UTF-8")
}

fn tracked() -> Vec<String> {
    git(&["ls-files", "-z", "--full-name", ":/"])
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn fail_if(problems: Vec<String>, rule: &str, fix: &str) {
    assert!(
        problems.is_empty(),
        "{rule}:\n  {}\nFix: {fix}",
        problems.join("\n  ")
    );
}

// ── Dependencies: none unless docs/references.md names it, with its licence ──

/// Every `[[package]]` name in a Cargo.lock.
pub fn locked_names(lock: &str) -> Vec<String> {
    lock.lines()
        .filter_map(|l| {
            l.strip_prefix("name = \"")?
                .strip_suffix('"')
                .map(str::to_owned)
        })
        .collect()
}

#[test]
fn lockfile_names() {
    let lock =
        "[[package]]\nname = \"pressroom\"\nversion = \"1\"\n\n[[package]]\nname = \"libc\"\n";
    assert_eq!(locked_names(lock), vec!["pressroom", "libc"]);
}

#[test]
fn every_dependency_is_on_the_allowlist() {
    let root = root();
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
    let refs =
        std::fs::read_to_string(root.join("docs/references.md")).expect("docs/references.md");
    let problems: Vec<String> = locked_names(&lock)
        .into_iter()
        .filter(|n| n != OWN_CRATE && !refs.contains(&format!("`{n}`")))
        .map(|n| format!("{n} is locked but not named in docs/references.md"))
        .collect();
    fail_if(problems, "dependencies", "remove it, or add `name`, version, licence (MIT, Apache-2.0 or BSD) and why std is not enough to docs/references.md first");
}

// ── Secrets: no private keys or live tokens in tracked files ──

/// Names the kind of secret in `text`, if any. Samples in tests are assembled at runtime so
/// that this file never matches itself.
pub fn secret_in(text: &str) -> Option<&'static str> {
    let pem = [concat!("-----BEG", "IN "), concat!("PRIVATE", " KEY-----")];
    if text
        .lines()
        .any(|l| l.contains(pem[0]) && l.contains(pem[1]))
    {
        return Some("PEM private key");
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("\"kty\":") && compact.contains("\"d\":\"") {
        return Some("private JWK");
    }
    for (prefix, min, what) in [
        ("ghp_", 36, "GitHub token"),
        ("github_pat_", 40, "GitHub token"),
        ("sk-ant-", 30, "Anthropic key"),
        ("xoxb-", 20, "Slack token"),
        ("AKIA", 16, "AWS key id"),
    ] {
        for (i, _) in text.match_indices(prefix) {
            let tail: String = text[i + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            let distinct = tail.chars().collect::<std::collections::HashSet<_>>().len();
            if tail.len() >= min && distinct >= 10 {
                return Some(what);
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
    assert_eq!(secret_in(&pem), Some("PEM private key"));
    assert_eq!(
        secret_in(&format!("{{\"kty\":\"EC\",\"{}\":\"abc\"}}", "d")),
        Some("private JWK")
    );
    assert_eq!(
        secret_in(&format!(
            "{}{}",
            "ghp_", "aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3zA5"
        )),
        Some("GitHub token")
    );
    assert_eq!(
        secret_in(&format!("{}{}", "ghp_", "x".repeat(40))),
        None,
        "a placeholder is not a token"
    );
    assert_eq!(
        secret_in("{\"kty\":\"EC\",\"x\":\"abc\"}"),
        None,
        "a public JWK is fine"
    );
}

#[test]
fn no_secrets_in_tracked_files() {
    let root = root();
    let mut problems = vec![];
    for f in tracked() {
        if SYNTHETIC_KEY_FILES.contains(&f.as_str()) {
            continue;
        }
        let name = Path::new(&f)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if name == ".env"
            || name.starts_with(".env.")
            || name.ends_with(".jwk")
            || name == ".dev.vars"
        {
            problems.push(format!("{f}: a secrets file is tracked"));
            continue;
        }
        if let Some(what) = std::fs::read_to_string(root.join(&f))
            .ok()
            .as_deref()
            .and_then(secret_in)
        {
            problems.push(format!("{f}: {what}"));
        }
    }
    fail_if(
        problems,
        "secrets",
        "remove it from the tree and from history, rotate it, and use a synthetic fixture (list it in SYNTHETIC_KEY_FILES)",
    );
}

// ── Build output: no compiled or generated files ──

pub fn build_output(path: &str, head: &[u8], size: u64) -> Option<String> {
    let dirs = [
        "target/",
        "node_modules/",
        "dist/",
        "build/",
        ".wrangler/",
        ".cloudflare/",
    ];
    if dirs
        .iter()
        .any(|d| path.starts_with(d) || path.contains(&format!("/{d}")))
    {
        return Some("in a build directory".into());
    }
    let magic: [(&[u8], &str); 5] = [
        (b"\x7fELF", "ELF binary"),
        (b"\xcf\xfa\xed\xfe", "Mach-O binary"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary"),
        (b"MZ", "PE binary"),
        (b"\0asm", "WebAssembly module"),
    ];
    if let Some((_, what)) = magic.iter().find(|(m, _)| head.starts_with(m)) {
        return Some((*what).into());
    }
    (size > MAX_BYTES && !LARGE_FILE_ALLOWLIST.contains(&path))
        .then(|| format!("{size} bytes, over {MAX_BYTES}"))
}

#[test]
fn build_output_shapes() {
    assert!(build_output("target/debug/x", b"", 1).is_some());
    assert!(build_output("packages/a/dist/x.js", b"", 1).is_some());
    assert!(build_output("x.wasm", b"\0asm\x01", 8).is_some());
    assert!(build_output("big.json", b"{", MAX_BYTES + 1).is_some());
    assert!(build_output("src/lib.rs", b"//", 100).is_none());
}

#[test]
fn no_build_output_is_tracked() {
    use std::io::Read;
    let root = root();
    let mut problems = vec![];
    for f in tracked() {
        let Ok(mut file) = std::fs::File::open(root.join(&f)) else {
            continue;
        };
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut head = [0u8; 4];
        let n = file.read(&mut head).unwrap_or(0);
        if let Some(why) = build_output(&f, &head[..n], size) {
            problems.push(format!("{f}: {why}"));
        }
    }
    fail_if(
        problems,
        "build output",
        "`git rm --cached` it and add it to .gitignore; a needed large file goes in LARGE_FILE_ALLOWLIST",
    );
}
