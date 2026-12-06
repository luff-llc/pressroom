//! Which lane a job gets: one folder per repository and toolchain (rules 29 to 31).
//!
//! Every spelling of a lane used to make a folder of its own, and each folder is a whole
//! Cargo target and a cold build. So the names are made canonical before they become
//! paths: the toolchain the way pressroom spells it (`rust-1.99.1`), and the lane after
//! the repository the work is in, not the task.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What a lane is called when no toolchain could be told.
pub const NO_TOOLCHAIN: &str = "default";

/// Pressroom's spelling of a Rust toolchain: `rust-` and the channel, without the host.
/// `1.99.1`, `rust-1.99.1` and `1.99.1-aarch64-apple-darwin` are all `rust-1.99.1`;
/// `nightly-2026-01-01-x86_64-unknown-linux-gnu` is `rust-nightly-2026-01-01`. Anything
/// that is not a rustup name (`default`, `xcode-16`) is left as it is.
pub fn canonical_toolchain(name: &str) -> String {
    let name = name.trim();
    let bare = name.strip_prefix("rust-").unwrap_or(name);
    let channel = if bare.starts_with(|c: char| c.is_ascii_digit()) {
        let end = bare
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(bare.len());
        let version = &bare[..end];
        let parts: Vec<&str> = version.split('.').collect();
        let ok = (2..=3).contains(&parts.len())
            && parts.iter().all(|p| !p.is_empty())
            && (end == bare.len() || bare[end..].starts_with('-'));
        ok.then(|| version.to_string())
    } else {
        ["stable", "beta", "nightly"].iter().find_map(|channel| {
            let rest = bare.strip_prefix(channel)?;
            if rest.is_empty() {
                return Some(channel.to_string());
            }
            let rest = rest.strip_prefix('-')?;
            // A dated channel keeps its date; the host after it is dropped.
            let date = rest
                .get(..10)
                .filter(|d| is_date(d))
                .filter(|_| rest.len() == 10 || rest.as_bytes()[10] == b'-');
            Some(match date {
                Some(date) => format!("{channel}-{date}"),
                None => channel.to_string(),
            })
        })
    };
    match channel {
        Some(channel) => format!("rust-{channel}"),
        None => name.to_string(),
    }
}

fn is_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// Make a name one safe path part: letters, digits, `.`, `-`, `_`, at most 64 long.
fn safe_part(name: &str) -> Option<String> {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    out.truncate(64);
    let out = out.trim_matches(|c| c == '.' || c == '-').to_string();
    (!out.is_empty()).then_some(out)
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The work tree a folder is in (`git rev-parse --show-toplevel`), else the folder.
pub fn work_tree(cwd: &Path) -> PathBuf {
    git(cwd, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.to_path_buf())
}

/// The last part of a remote's address: `git@host:owner/colophon.git`,
/// `https://host/owner/colophon` and `/home/someone/colophon` are all `colophon`.
fn name_of_remote(url: &str) -> Option<String> {
    let url = url.trim_end_matches('/');
    let last = url.rsplit(['/', ':']).next()?;
    safe_part(last.strip_suffix(".git").unwrap_or(last))
}

/// The repository the folder is in: the name of its `origin` remote, else of the folder
/// that holds the repository's common git directory, which every worktree of it shares.
/// None outside a repository.
pub fn repository(cwd: &Path) -> Option<String> {
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if let Some(name) = git(cwd, &["config", "--get", "remote.origin.url"])
        .as_deref()
        .and_then(name_of_remote)
    {
        return Some(name);
    }
    let common = PathBuf::from(common);
    let dir = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent()?.to_path_buf()
    } else {
        common
    };
    let name = dir.file_name()?.to_str()?;
    safe_part(name.strip_suffix(".git").unwrap_or(name))
}

/// The toolchain a job in `cwd` builds with, and where that was read. In order:
/// `RUSTUP_TOOLCHAIN`; the nearest `rust-toolchain` or `rust-toolchain.toml` in the folder
/// or above it; and, for a Rust project (a `Cargo.toml` there or above), rustup's active
/// toolchain for the folder. Else `default`.
pub fn resolve_toolchain(cwd: &Path, rustup_env: Option<String>) -> (String, &'static str) {
    if let Some(name) = rustup_env.filter(|n| !n.trim().is_empty()) {
        return (canonical_toolchain(&name), "RUSTUP_TOOLCHAIN");
    }
    let mut rust_project = false;
    for dir in cwd.ancestors() {
        // rustup reads the older `rust-toolchain` first where both are present.
        for (file, source) in [
            ("rust-toolchain", "rust-toolchain"),
            ("rust-toolchain.toml", "rust-toolchain.toml"),
        ] {
            if let Ok(text) = fs::read_to_string(dir.join(file)) {
                if let Some(channel) = channel_in(&text) {
                    return (canonical_toolchain(&channel), source);
                }
            }
        }
        rust_project |= dir.join("Cargo.toml").is_file();
    }
    if rust_project {
        if let Some(name) = rustup_active(cwd) {
            return (canonical_toolchain(&name), "rustup");
        }
    }
    (NO_TOOLCHAIN.to_string(), "nothing")
}

/// The channel a toolchain file names: `channel = "…"` in TOML, or the whole of an old
/// one-line file.
fn channel_in(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .collect();
    for line in &lines {
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "channel" {
                let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
                return (!value.is_empty()).then(|| value.to_string());
            }
        }
    }
    match lines.as_slice() {
        [one] if !one.contains(['=', '[']) => Some(one.to_string()),
        _ => None,
    }
}

fn rustup_active(cwd: &Path) -> Option<String> {
    let out = Command::new("rustup")
        .args(["show", "active-toolchain"])
        .current_dir(cwd)
        // Asking must never download a toolchain.
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let name = text.split_whitespace().next()?.to_string();
    out.status.success().then_some(name)
}

/// The lane a `run` asks for, and what was decided on the way.
#[derive(Debug, PartialEq)]
pub struct Choice {
    pub repo: String,
    pub toolchain: String,
    /// One plain line when the lane is not what was literally asked for.
    pub note: Option<String>,
}

/// What a `run` is asked for, and where it runs.
pub struct Ask<'a> {
    pub lane: Option<&'a str>,
    pub toolchain: Option<&'a str>,
    pub command: &'a [String],
    pub cwd: &'a Path,
    pub rustup_env: Option<String>,
    /// `CARGO_TARGET_DIR` is already set: the caller chose where cargo builds.
    pub target_set: bool,
    /// The lanes folder, to find a repository's one named toolchain when none can be told.
    pub lanes: Option<&'a Path>,
}

/// With no `lane_budget_gb`, a lane may hold 15 GB for each of its slots, and never more than
/// a tenth of the disk (rule 33).
pub const SLOT_BUDGET: u64 = 15 * crate::admit::GB;

/// A lane's budget: `lane_budget_gb` when set, else the default above. A lane that copies
/// another (rule 31) has none: everything in it that can be pruned is.
pub fn budget(explicit: Option<u64>, lane: &Path, disk_total: u64, duplicate: bool) -> u64 {
    if duplicate {
        return 0;
    }
    explicit.unwrap_or_else(|| {
        let slots = crate::prune::slots(lane).len().max(1) as u64;
        let share = if disk_total > 0 { disk_total / 10 } else { u64::MAX };
        (SLOT_BUDGET * slots).min(share)
    })
}

/// Whether a lane is the same repository's lane under another toolchain spelling, or
/// `default` beside a named Rust toolchain (rule 31): its builds belong in the other.
/// A lane named for a task may be a repository of its own, so it keeps its budget.
pub fn is_copy(copies: &[(Folder, Folder, &'static str)], lane: &Path) -> bool {
    copies
        .iter()
        .any(|(copy, other, _)| copy.path == lane && copy.repo == other.repo)
}

/// The one named Rust toolchain a repository already has a lane for, if exactly one.
pub fn only_toolchain(lanes: &Path, repo: &str) -> Option<String> {
    let named: Vec<String> = folders(lanes)
        .into_iter()
        .filter(|f| f.repo == repo && f.toolchain.starts_with("rust-"))
        .filter(|f| canonical_toolchain(&f.toolchain) == f.toolchain)
        .filter(|f| !crate::prune::slots(&f.path).is_empty())
        .map(|f| f.toolchain)
        .collect();
    match named.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// Rule 29 to 30: the lane follows the repository. A `--lane` that is not the repository
/// the work is in gives way to it; a cargo command with no `--lane` (and no
/// `CARGO_TARGET_DIR` of its own) is given the repository's lane. Outside a repository the
/// `--lane` given stands, and without one there is no lane.
pub fn choose(ask: Ask) -> Option<Choice> {
    let is_cargo = ask
        .command
        .first()
        .is_some_and(|c| Path::new(c).file_name().is_some_and(|n| n == "cargo"));
    let derived = (ask.lane.is_some() || (is_cargo && !ask.target_set))
        .then(|| repository(ask.cwd))
        .flatten();
    let mut why = Vec::new();
    let repo = match (ask.lane, derived) {
        (Some(given), Some(repo)) if given != repo => {
            why.push(format!("--lane {given} is not this repository"));
            repo
        }
        (Some(given), _) => given.to_string(),
        (None, Some(repo)) => {
            why.push("a cargo build with no --lane".to_string());
            repo
        }
        (None, None) => return None,
    };
    let toolchain = match ask.toolchain {
        Some(given) => {
            let canonical = canonical_toolchain(given);
            if canonical != given {
                why.push(format!("--toolchain {given} is spelled {canonical}"));
            }
            canonical
        }
        None => {
            let (toolchain, source) = resolve_toolchain(ask.cwd, ask.rustup_env);
            if toolchain != NO_TOOLCHAIN {
                why.push(format!("toolchain from {source}"));
                toolchain
            } else if let Some(only) = ask.lanes.and_then(|l| only_toolchain(l, &repo)) {
                // Nothing here says, but the repository builds with one toolchain: keep its lane.
                why.push(format!("no --toolchain, and {repo}'s only lane is {only}"));
                only
            } else {
                why.push("no --toolchain, and none could be told here".to_string());
                toolchain
            }
        }
    };
    let note =
        (!why.is_empty()).then(|| format!("using lane {repo}/{toolchain} ({})", why.join("; ")));
    Some(Choice {
        repo,
        toolchain,
        note,
    })
}

/// One `lanes/<repo>/<toolchain>` folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Folder {
    pub repo: String,
    pub toolchain: String,
    pub path: PathBuf,
}

/// Every lane folder, sorted. Reads folder names only; cheap.
pub fn folders(lanes: &Path) -> Vec<Folder> {
    let names = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    };
    let mut out = Vec::new();
    for repo in names(lanes) {
        for toolchain in names(&lanes.join(&repo)) {
            out.push(Folder {
                path: lanes.join(&repo).join(&toolchain),
                repo: repo.clone(),
                toolchain,
            });
        }
    }
    out
}

/// Rule 31: folders that look like a copy of another, with the other and why. Nothing is
/// removed or moved; this only names them.
/// - the same repository and toolchain spelled two ways (`1.99.1` beside `rust-1.99.1`);
/// - `default` beside a named toolchain of the same repository (no `--toolchain` given);
/// - a repository named for a task in another (`colophon-join` beside `colophon`).
pub fn duplicates(folders: &[Folder]) -> Vec<(Folder, Folder, &'static str)> {
    let mut out = Vec::new();
    let find = |repo: &str, toolchain: &str| {
        folders
            .iter()
            .find(|f| f.repo == repo && f.toolchain == toolchain)
    };
    for f in folders {
        let canonical = canonical_toolchain(&f.toolchain);
        if canonical != f.toolchain {
            if let Some(other) = find(&f.repo, &canonical) {
                out.push((
                    f.clone(),
                    other.clone(),
                    "the same toolchain spelled another way",
                ));
                continue;
            }
        }
        if f.toolchain == NO_TOOLCHAIN {
            if let Some(other) = folders.iter().find(|o| {
                o.repo == f.repo && o.toolchain != NO_TOOLCHAIN && o.toolchain.starts_with("rust-")
            }) {
                out.push((f.clone(), other.clone(), "no --toolchain was given"));
                continue;
            }
        }
        // The longest repository this one is named after, with the same toolchain.
        let parent = folders
            .iter()
            .filter(|o| {
                f.repo.len() > o.repo.len() + 1
                    && f.repo.starts_with(&o.repo)
                    && f.repo.as_bytes()[o.repo.len()] == b'-'
                    && canonical_toolchain(&o.toolchain) == canonical
            })
            .max_by_key(|o| o.repo.len());
        if let Some(other) = parent {
            out.push((
                f.clone(),
                other.clone(),
                "named for a task, not the repository",
            ));
        }
    }
    out
}

/// Bytes on disk under a path, not following symbolic links. Walks every file: slow on a
/// big lane, so only `pressroom lanes` does it.
pub fn size_on_disk(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        total += meta.blocks() * 512;
        if meta.is_dir() {
            stack.extend(
                fs::read_dir(&p)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_from_outside_its_work_tree_keeps_the_repository_s_only_lane() {
        let root = std::env::temp_dir().join(format!("pressroom-only-lane-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let lanes = root.join("lanes");
        fs::create_dir_all(lanes.join("colophon/rust-1.99.1/0")).unwrap();
        fs::create_dir_all(lanes.join("colophon/1.99.1")).unwrap();
        let away = root.join("notes");
        fs::create_dir_all(&away).unwrap();
        let command = vec!["cargo".to_string(), "build".to_string()];
        fn ask<'a>(lanes: Option<&'a Path>, command: &'a [String], cwd: &'a Path) -> Ask<'a> {
            Ask {
                lane: Some("colophon"),
                toolchain: None,
                command,
                cwd,
                rustup_env: None,
                target_set: false,
                lanes,
            }
        }
        let chosen = choose(ask(Some(&lanes), &command, &away)).unwrap();
        assert_eq!(chosen.toolchain, "rust-1.99.1", "{:?}", chosen.note);
        assert_eq!(choose(ask(None, &command, &away)).unwrap().toolchain, NO_TOOLCHAIN);
        // Two named toolchains: nothing says which, so it stays `default`.
        fs::create_dir_all(lanes.join("colophon/rust-1.100.0/0")).unwrap();
        assert_eq!(choose(ask(Some(&lanes), &command, &away)).unwrap().toolchain, NO_TOOLCHAIN);

        // Budgets: the setting, else 15 GB a slot up to a tenth of the disk; a copy has none.
        let lane = lanes.join("colophon/rust-1.99.1");
        fs::create_dir_all(lane.join("1")).unwrap();
        let gb = crate::admit::GB;
        assert_eq!(budget(Some(40 * gb), &lane, 1000 * gb, false), 40 * gb);
        assert_eq!(budget(None, &lane, 1000 * gb, false), 30 * gb);
        assert_eq!(budget(None, &lane, 200 * gb, false), 20 * gb);
        assert_eq!(budget(Some(40 * gb), &lane, 1000 * gb, true), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rustup_names_and_pressroom_labels_are_one_toolchain() {
        for name in [
            "1.99.1",
            "rust-1.99.1",
            "1.99.1-aarch64-apple-darwin",
            "rust-1.99.1-x86_64-unknown-linux-gnu",
            " 1.99.1 ",
        ] {
            assert_eq!(canonical_toolchain(name), "rust-1.99.1", "{name}");
        }
        assert_eq!(canonical_toolchain("1.99"), "rust-1.99");
        assert_eq!(canonical_toolchain("stable"), "rust-stable");
        assert_eq!(
            canonical_toolchain("stable-aarch64-apple-darwin"),
            "rust-stable"
        );
        assert_eq!(
            canonical_toolchain("nightly-2026-01-01-aarch64-apple-darwin"),
            "rust-nightly-2026-01-01"
        );
        assert_eq!(
            canonical_toolchain("rust-nightly-2026-01-01"),
            "rust-nightly-2026-01-01"
        );
        for other in ["default", "T", "xcode-16", "node-22", "1", "1.x", "stablex"] {
            assert_eq!(canonical_toolchain(other), other);
        }
    }

    #[test]
    fn toolchain_files_are_read() {
        assert_eq!(
            channel_in("[toolchain]\nchannel = \"1.99.1\" # pinned\nprofile = \"minimal\"\n"),
            Some("1.99.1".into())
        );
        assert_eq!(
            channel_in("nightly-2026-01-01\n"),
            Some("nightly-2026-01-01".into())
        );
        assert_eq!(channel_in("[toolchain]\nprofile = \"minimal\"\n"), None);
    }

    #[test]
    fn remotes_name_the_repository() {
        for url in [
            "git@example.com:someone/colophon.git",
            "https://example.com/someone/colophon",
            "https://example.com/someone/colophon.git/",
            "/home/someone/projects/colophon",
            "ssh://git@example.com/colophon.git",
        ] {
            assert_eq!(name_of_remote(url), Some("colophon".into()), "{url}");
        }
    }

    #[test]
    fn duplicates_are_named() {
        let f = |repo: &str, toolchain: &str| Folder {
            repo: repo.into(),
            toolchain: toolchain.into(),
            path: PathBuf::from(format!("/l/{repo}/{toolchain}")),
        };
        let all = vec![
            f("colophon", "1.99.1"),
            f("colophon", "default"),
            f("colophon", "rust-1.99.1"),
            f("colophon-join", "rust-1.99.1"),
            f("later-swift", "default"),
            f("forme", "1.99.1"),
        ];
        let found: Vec<(String, String)> = duplicates(&all)
            .into_iter()
            .map(|(a, b, _)| {
                (
                    format!("{}/{}", a.repo, a.toolchain),
                    format!("{}/{}", b.repo, b.toolchain),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("colophon/1.99.1".into(), "colophon/rust-1.99.1".into()),
                ("colophon/default".into(), "colophon/rust-1.99.1".into()),
                (
                    "colophon-join/rust-1.99.1".into(),
                    "colophon/rust-1.99.1".into()
                ),
            ]
        );
    }
}
