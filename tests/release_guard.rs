//! The release rules (apps/menubar/scripts/release-guard.sh): one release at a time through the
//! floor hold, only from origin/main, never over an existing tag, and nothing published when
//! main moved during the build. Run against a real git origin, with stand-ins for `galley` (a
//! hold is a folder) and `gh` (records what it was asked).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const GUARD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/apps/menubar/scripts/release-guard.sh");

fn scratch(name: &str) -> PathBuf {
    let root = PathBuf::from(format!("/tmp/release-guard-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").current_dir(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Kit {
    root: PathBuf,
    work: PathBuf,
}

/// An origin with one commit on main, a clean clone of it, and the stand-ins.
fn kit(name: &str) -> Kit {
    let root = scratch(name);
    let origin = root.join("origin.git");
    let work = root.join("work");
    git(&root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git(&root, &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]);
    for (k, v) in [("user.name", "Test"), ("user.email", "test@example.invalid"), ("commit.gpgsign", "false")] {
        git(&work, &["config", k, v]);
    }
    git(&work, &["checkout", "-q", "-b", "main"]);
    fs::write(work.join("a"), "1").unwrap();
    git(&work, &["add", "a"]);
    git(&work, &["commit", "-q", "-m", "one"]);
    git(&work, &["push", "-q", "origin", "main"]);
    fs::write(root.join("zip"), "bytes").unwrap();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    script(
        &bin.join("galley"),
        // As the real CLI: `hold NAME [--hours N] [--why TEXT]`, anything else refused; a session
        // that already holds the name holds it again; `release` by another session fails.
        r#"verb=$1 name=$2; shift 2
while [ $# -gt 0 ]; do case $1 in --hours|--why) shift 2 ;; *) echo "Give one name: galley hold NAME"; exit 1 ;; esac; done
case $verb in
hold) if mkdir "$STATE/hold" 2>/dev/null; then echo "$GALLEY_SESSION" > "$STATE/hold/by"
      elif [ "$(cat "$STATE/hold/by")" != "$GALLEY_SESSION" ]; then echo "$name is held by someone else"; exit 1; fi ;;
release) [ "$(cat "$STATE/hold/by" 2>/dev/null)" = "$GALLEY_SESSION" ] || exit 1; rm -r "$STATE/hold" ;;
esac"#,
    );
    script(&bin.join("gh"), r#"echo "$*" >> "$STATE/gh.log""#);
    Kit { root, work }
}

/// Runs `release_start`, then (when `wait`) waits until the file `go` exists, then runs
/// `release_publish`.
fn release(kit: &Kit, version: &str, wait: bool) -> Child {
    let pause = if wait { r#"while [ ! -e "$STATE/go" ]; do sleep 0.05; done"# } else { "" };
    let body = format!(
        r#"set -eu; . "{GUARD}"; release_start "$1" "$2"; touch "$STATE/started-$$"
{pause}
release_publish "$2" "$STATE/zip""#
    );
    Command::new("sh")
        .args(["-c", &body, "sh", kit.work.to_str().unwrap(), version])
        .env("STATE", &kit.root)
        .env("GALLEY", kit.root.join("bin/galley"))
        .env("GH", kit.root.join("bin/gh"))
        // Both runs come from one agent session: the script must still tell them apart.
        .env("GALLEY_SESSION", "one-agent-session")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for(path: impl Fn() -> bool) {
    let start = Instant::now();
    while !path() {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn started(kit: &Kit) -> bool {
    fs::read_dir(&kit.root).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("started-"))
}

fn finish(child: Child) -> Output {
    child.wait_with_output().unwrap()
}

fn gh_log(kit: &Kit) -> String {
    fs::read_to_string(kit.root.join("gh.log")).unwrap_or_default()
}

fn origin_tags(kit: &Kit) -> String {
    let out = Command::new("git").current_dir(&kit.work).args(["ls-remote", "--tags", "origin"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_second_concurrent_release_is_refused() {
    let kit = kit("concurrent");
    let first = release(&kit, "9.9.1", true);
    wait_for(|| started(&kit));
    let second = finish(release(&kit, "9.9.1", false));
    assert_eq!(second.status.code(), Some(75), "{}", String::from_utf8_lossy(&second.stderr));
    assert!(String::from_utf8_lossy(&second.stderr).contains("hold pressroom:release was not taken"), "refused before building");
    fs::write(kit.root.join("go"), "").unwrap();
    let first = finish(first);
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    assert_eq!(gh_log(&kit).lines().count(), 1, "one release published");
    assert!(gh_log(&kit).starts_with("release create v9.9.1 --verify-tag"));
    assert!(origin_tags(&kit).contains("refs/tags/v9.9.1"));
    assert!(!kit.root.join("hold").exists(), "the hold is freed");
}

#[test]
fn nothing_is_published_when_main_moved_during_the_build() {
    let kit = kit("moved");
    let child = release(&kit, "9.9.2", true);
    wait_for(|| started(&kit));
    let other = kit.root.join("other");
    git(&kit.root, &["clone", "-q", kit.root.join("origin.git").to_str().unwrap(), other.to_str().unwrap()]);
    git(&other, &["config", "user.name", "Test"]);
    git(&other, &["config", "user.email", "test@example.invalid"]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "fix"]);
    git(&other, &["push", "-q", "origin", "main"]);
    fs::write(kit.root.join("go"), "").unwrap();
    let out = finish(child);
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("origin/main moved"));
    assert!(gh_log(&kit).is_empty());
    assert!(!origin_tags(&kit).contains("v9.9.2"));
    assert!(!kit.root.join("hold").exists(), "the hold is freed on refusal");
}

#[test]
fn a_release_over_an_existing_tag_or_off_main_is_refused() {
    let kit = kit("tag");
    git(&kit.work, &["push", "-q", "origin", "HEAD:refs/tags/v9.9.3"]);
    let out = finish(release(&kit, "9.9.3", false));
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("tag v9.9.3 already exists"));
    git(&kit.work, &["commit", "-q", "--allow-empty", "-m", "local only"]);
    let out = finish(release(&kit, "9.9.4", false));
    assert_eq!(out.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not origin/main"));
    assert!(gh_log(&kit).is_empty());
    assert!(!kit.root.join("hold").exists());
}

#[test]
fn a_release_whose_hold_lapsed_during_the_build_publishes_nothing() {
    let kit = kit("lapsed");
    let child = release(&kit, "9.9.6", true);
    wait_for(|| started(&kit));
    // The hold lapses and another release takes it.
    fs::write(kit.root.join("hold/by"), "another-release\n").unwrap();
    fs::write(kit.root.join("go"), "").unwrap();
    let out = finish(child);
    assert_eq!(out.status.code(), Some(75), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no longer this run's"));
    assert!(gh_log(&kit).is_empty());
    assert!(!origin_tags(&kit).contains("v9.9.6"));
    assert_eq!(fs::read_to_string(kit.root.join("hold/by")).unwrap(), "another-release\n", "the other release keeps its hold");
}
