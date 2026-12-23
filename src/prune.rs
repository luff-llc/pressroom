//! Keeping lanes in bounds (rules 32 to 35).
//!
//! Cargo keeps every build of a workspace crate it ever made in a target folder, keyed by a
//! hash that includes the path it was built from, and removes none. A lane shared by many
//! worktrees of one repository therefore holds a copy of the workspace's crates for every
//! worktree that ever built there, and for every version of each, long after the worktree
//! is gone. This module finds those copies and says which may go.
//!
//! A *set* is what one build left: a Cargo unit (its `.fingerprint/<pkg>-<hash>` folder and
//! the files in `deps`, `examples` and `build` that carry the hash) or one
//! `incremental/<crate>-<id>` folder. Its *origin* is the workspace folder it was built
//! from, read from its own files: the `.d` file names its first source relative to the
//! workspace, and the compiled output names it with the workspace's absolute path in front.

use crate::json::{self, n64, obj, s, Value};
use crate::lease;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where each slot records which work trees ran in it, and when (rule 32).
pub const USES: &str = "pressroom-uses.json";
/// Origins already read, so a set's files are searched once.
pub const ORIGINS: &str = "pressroom-origins.json";
/// The slot's size when it was last measured, for jobs in other slots (rule 35).
pub const SIZE: &str = "pressroom-size";

/// How much of one set's files is searched for its origin, at most.
const SEARCH_BYTES: u64 = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Unit,
    Incremental,
}

#[derive(Debug, Clone)]
pub struct Set {
    pub kind: Kind,
    /// The set's name inside the target folder: `debug/colophon-ffi-03ce87ab60aa5e1b`.
    pub name: String,
    /// What a newer build of the same thing has in common with this one.
    pub key: String,
    pub origin: Option<PathBuf>,
    pub paths: Vec<PathBuf>,
    /// What removing it gives back: files with no other link.
    pub bytes: u64,
    /// The newest change to any of its files, in seconds since 1970.
    pub newest: u64,
    /// A registry or git dependency's unit: it has no origin of its own and is kept for
    /// the builds that use it (rule 33).
    pub dependency: bool,
    /// The unit's own fingerprint, as the units built on it name it.
    pub own: Option<u64>,
    /// The fingerprints of the units it was built on.
    pub deps: Vec<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Slot {
    #[allow(dead_code)] // Named for whoever reads a plan; the plan itself goes by index.
    pub path: PathBuf,
    pub sets: Vec<Set>,
    /// The whole slot on disk, each file counted once.
    pub bytes: u64,
    /// Work tree → when a job last ran from it here.
    pub uses: HashMap<PathBuf, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its origin no longer exists, or was given up.
    Gone,
    /// A newer build of the same thing from the same origin is here.
    Older,
    /// The lane is over its budget and its origin was used least recently.
    Unused,
    /// The whole slot of a lane that copies another (rule 31).
    Copy,
    /// A dependency no build left in its slot is built on.
    Unneeded,
    /// Over budget, and no work tree can be read from it.
    Untraced,
}

impl Why {
    pub fn name(self) -> &'static str {
        match self {
            Why::Gone => "gone",
            Why::Older => "older",
            Why::Unused => "unused",
            Why::Copy => "copy",
            Why::Unneeded => "unneeded",
            Why::Untraced => "untraced",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Pick {
    /// Which slot of those planned over.
    #[allow(dead_code)]
    pub slot: usize,
    pub set: Set,
    pub why: Why,
}

/// What a plan is asked to do.
pub struct Ask<'a> {
    /// The most the lane's slots may hold together, in bytes.
    pub budget: Option<u64>,
    /// The asking job's work tree: its builds are never taken as unused.
    pub protect: Option<&'a Path>,
    /// Folders given up by a tool (a worktree it removed): their builds go as if gone.
    pub given_up: &'a [PathBuf],
    /// Whether a folder is gone. Only "no such file" counts; anything else keeps it.
    pub gone: &'a dyn Fn(&Path) -> bool,
    /// Disk is short (rule 40): older builds go whatever the budget.
    pub short: bool,
}

/// Whether an origin is gone: "no such file", and some folder above it, below the top
/// level, still exists. An origin none of whose folders ever existed here is a misreading
/// of the files it came from, not a worktree that went; it is kept.
pub fn is_gone(path: &Path) -> bool {
    let missing = |p: &Path| matches!(fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !missing(path) {
        return false;
    }
    path.ancestors()
        .skip(1)
        .find(|a| !missing(a))
        .is_some_and(|a| {
            a.components()
                .filter(|c| matches!(c, std::path::Component::Normal(_)))
                .count()
                >= 2
        })
}

pub fn related(a: &Path, b: &Path) -> bool {
    lease::within(a, b) || lease::within(b, a)
}

/// A dependency goes once no set of its slot that stays is built on it, whatever the
/// budget: it is kept for those builds alone. Repeated until none is left, so a chain of
/// dependencies goes with the last build that used it. One whose own fingerprint cannot be
/// read is kept, since nothing could be seen to use it.
fn unneeded(slots: &[Slot], prunable: &[bool], taken: &HashSet<(usize, usize)>) -> Vec<(usize, usize)> {
    let mut gone: HashSet<(usize, usize)> = HashSet::new();
    for (si, slot) in slots.iter().enumerate() {
        if !prunable.get(si).copied().unwrap_or(false) {
            continue;
        }
        loop {
            let used: HashSet<u64> = slot
                .sets
                .iter()
                .enumerate()
                .filter(|(i, _)| !taken.contains(&(si, *i)) && !gone.contains(&(si, *i)))
                .flat_map(|(_, set)| set.deps.iter().copied())
                .collect();
            let more: Vec<usize> = slot
                .sets
                .iter()
                .enumerate()
                .filter(|(i, set)| {
                    set.dependency
                        && !taken.contains(&(si, *i))
                        && !gone.contains(&(si, *i))
                        && set.own.is_some_and(|own| !used.contains(&own))
                })
                .map(|(i, _)| i)
                .collect();
            if more.is_empty() {
                break;
            }
            gone.extend(more.into_iter().map(|i| (si, i)));
        }
    }
    let mut out: Vec<(usize, usize)> = gone.into_iter().collect();
    out.sort();
    out
}

/// Rule 33. `slots` is every slot of one lane; only those `prunable` say lose anything.
/// A dependency is picked only once nothing left uses it.
pub fn plan(slots: &[Slot], prunable: &[bool], ask: &Ask) -> Vec<Pick> {
    let mut picks: Vec<Pick> = Vec::new();
    let mut taken: HashSet<(usize, usize)> = HashSet::new();
    let mut total: u64 = slots.iter().map(|s| s.bytes).sum();
    let over = |total: u64| ask.budget.is_some_and(|b| total > b);
    let take = |picks: &mut Vec<Pick>,
                taken: &mut HashSet<(usize, usize)>,
                total: &mut u64,
                si: usize,
                i: usize,
                why: Why| {
        if taken.insert((si, i)) {
            let set = slots[si].sets[i].clone();
            *total = total.saturating_sub(set.bytes);
            picks.push(Pick { slot: si, set, why });
        }
    };
    let candidates = || {
        slots
            .iter()
            .enumerate()
            .filter(|(si, _)| prunable.get(*si).copied().unwrap_or(false))
            .flat_map(|(si, slot)| {
                slot.sets
                    .iter()
                    .enumerate()
                    .map(move |(i, set)| (si, i, set))
            })
    };

    // Gone, whatever the budget. Asked once per origin.
    let mut gone: HashMap<PathBuf, bool> = HashMap::new();
    for (si, i, set) in candidates() {
        let Some(origin) = &set.origin else { continue };
        let is = *gone.entry(origin.clone()).or_insert_with(|| {
            ask.given_up.iter().any(|g| lease::within(origin, g)) || (ask.gone)(origin)
        });
        if is {
            take(&mut picks, &mut taken, &mut total, si, i, Why::Gone);
        }
    }
    for (si, i) in unneeded(slots, prunable, &taken) {
        take(&mut picks, &mut taken, &mut total, si, i, Why::Unneeded);
    }
    if !over(total) && !ask.short {
        return picks;
    }

    // Older builds of the same thing from the same origin, oldest first. The newest of
    // each is looked for in every slot: a newer one held elsewhere still makes this older.
    let mut newest: HashMap<(Kind, &Path, &str), u64> = HashMap::new();
    for slot in slots {
        for set in &slot.sets {
            if let Some(origin) = &set.origin {
                let at = newest.entry((set.kind, origin, &set.key)).or_insert(0);
                *at = (*at).max(set.newest);
            }
        }
    }
    let mut older: Vec<(usize, usize, u64)> = candidates()
        .filter(|(si, i, _)| !taken.contains(&(*si, *i)))
        .filter_map(|(si, i, set)| {
            let origin = set.origin.as_deref()?;
            let top = newest.get(&(set.kind, origin, set.key.as_str()))?;
            (set.newest < *top).then_some((si, i, set.newest))
        })
        .collect();
    older.sort_by_key(|&(si, i, at)| (at, si, i));
    let mut stopped = false;
    for (si, i, _) in older {
        if !over(total) && !ask.short {
            stopped = true;
            break;
        }
        take(&mut picks, &mut taken, &mut total, si, i, Why::Older);
    }
    for (si, i) in unneeded(slots, prunable, &taken) {
        take(&mut picks, &mut taken, &mut total, si, i, Why::Unneeded);
    }
    if stopped {
        return picks;
    }

    // Then whole origins and, one at a time, the builds no origin can be read from (linked
    // binaries, incremental folders and stripped libraries often name none), the least recently
    // used first; never the asker's own origin.
    let mut last: HashMap<&Path, u64> = HashMap::new();
    for slot in slots {
        for set in &slot.sets {
            if let Some(origin) = &set.origin {
                let at = last.entry(origin).or_insert(0);
                *at = (*at).max(set.newest);
            }
        }
    }
    for slot in slots {
        for (tree, at) in &slot.uses {
            for (origin, last) in last.iter_mut() {
                if related(origin, tree) {
                    *last = (*last).max(*at);
                }
            }
        }
    }
    let mut by_origin: HashMap<&Path, Vec<(usize, usize)>> = HashMap::new();
    let mut groups: Vec<(u64, Why, Vec<(usize, usize)>)> = Vec::new();
    for (si, i, set) in candidates() {
        if taken.contains(&(si, i)) {
            continue;
        }
        match &set.origin {
            Some(o) if ask.protect.is_some_and(|p| related(o, p)) => {}
            Some(o) => by_origin.entry(o).or_default().push((si, i)),
            None if set.dependency => {}
            None => groups.push((set.newest, Why::Untraced, vec![(si, i)])),
        }
    }
    groups.extend(by_origin.into_iter().map(|(o, sets)| (last[o], Why::Unused, sets)));
    groups.sort_by(|a, b| (a.0, &a.2).cmp(&(b.0, &b.2)));
    // What a build leaves unneeded is looked for after each origin, and after this many
    // untraced builds: the look reads the whole slot, and there can be thousands.
    const UNTRACED_BATCH: usize = 100;
    let mut since = 0;
    for (_, why, sets) in groups {
        if !over(total) {
            break;
        }
        for (si, i) in sets {
            take(&mut picks, &mut taken, &mut total, si, i, why);
        }
        since += 1;
        if why == Why::Unused || since >= UNTRACED_BATCH {
            since = 0;
            for (si, i) in unneeded(slots, prunable, &taken) {
                take(&mut picks, &mut taken, &mut total, si, i, Why::Unneeded);
            }
        }
    }
    for (si, i) in unneeded(slots, prunable, &taken) {
        take(&mut picks, &mut taken, &mut total, si, i, Why::Unneeded);
    }
    picks
}

/// Remove one set, checking before each path that the slot is still held.
pub fn remove(set: &Set, still_held: &dyn Fn() -> bool) -> Result<(), String> {
    for path in &set.paths {
        if !still_held() {
            return Err("the slot is no longer held".into());
        }
        let result = match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(_) => continue,
        };
        if let Err(e) = result {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("cannot remove {}: {e}", path.display()));
            }
        }
    }
    Ok(())
}

// ---- Reading a slot ----

/// The 16-hex hash Cargo put in a file name: `name-0123456789abcdef`, `libname-….rlib`.
pub fn unit_hash(file: &str) -> Option<&str> {
    let b = file.as_bytes();
    for (at, _) in file
        .match_indices('-')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let start = at + 1;
        let end = start + 16;
        if end <= b.len()
            && b[start..end]
                .iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && (end == b.len() || b[end] == b'.')
        {
            return Some(&file[start..end]);
        }
    }
    None
}

fn names(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    out.sort();
    out
}

fn mtime(meta: &fs::Metadata) -> u64 {
    meta.mtime().max(0) as u64
}

/// Bytes a path gives back when removed (files with one link), and its newest change.
fn measure(path: &Path) -> (u64, u64) {
    let (mut bytes, mut newest, mut dir_time) = (0, 0, 0);
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            dir_time = dir_time.max(mtime(&meta));
            stack.extend(names(&p).into_iter().map(|(_, p)| p));
        } else {
            // Files only: a folder's time moves when anything is added or removed.
            newest = newest.max(mtime(&meta));
            if meta.nlink() <= 1 {
                bytes += meta.blocks() * 512;
            }
        }
    }
    (bytes, if newest == 0 { dir_time } else { newest })
}

/// Bytes on disk under a path, each file counted once however many links it has.
pub fn size_on_disk(path: &Path) -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        total += meta.blocks() * 512;
        if meta.is_dir() {
            stack.extend(names(&p).into_iter().map(|(_, p)| p));
        }
    }
    total
}

/// The folders under a target that Cargo builds a profile in: those with a `.fingerprint`.
/// Scripts put whole target folders inside the target (`target/apple/<triple>/<triple>/release`),
/// so they are looked for a few folders down; a profile holds no other.
fn profiles(target: &Path) -> Vec<PathBuf> {
    fn look(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        for (_, path) in names(dir) {
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            if path.join(".fingerprint").is_dir() {
                out.push(path);
            } else if depth > 1 {
                look(&path, depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    look(target, 4, &mut out);
    out
}

/// The crate and build of an object file with no unit hash,
/// `<crate>.<codegen unit>.<build>.rcgu.o`: a crate built as a dynamic or static library gets
/// its output names without the hash, and each build leaves a new set of these beside the last.
fn unhashed_object(file: &str) -> Option<(&str, &str)> {
    let mut parts = file.strip_suffix(".rcgu.o")?.split('.');
    let (krate, _unit, build) = (parts.next()?, parts.next()?, parts.next()?);
    (parts.next().is_none() && !krate.is_empty() && !build.is_empty()).then_some((krate, build))
}

/// The sources a `.d` file names, as written: `crates/x/src/lib.rs` first.
fn sources(dep_file: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(dep_file) else {
        return Vec::new();
    };
    let Some((_, line)) = text.lines().next().and_then(|l| l.split_once(": ")) else {
        return Vec::new();
    };
    // A space inside a name is written `\ `.
    let mut out = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => word.push(' '),
            ' ' => {
                if chars.peek() == Some(&' ') {
                    chars.next();
                }
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

fn first_source(dep_file: &Path) -> Option<String> {
    sources(dep_file).into_iter().next()
}

/// Where `needle` first appears in a file, with the absolute path written just before it.
/// Reads in pieces, so a large binary costs no more memory than one piece.
fn root_before(file: &Path, needles: &[Vec<u8>], budget: &mut u64) -> Option<PathBuf> {
    const PIECE: usize = 8 << 20;
    const KEEP: usize = 4096;
    let mut f = fs::File::open(file).ok()?;
    let mut buf: Vec<u8> = Vec::with_capacity(PIECE + KEEP);
    let mut piece = vec![0u8; PIECE];
    loop {
        if *budget == 0 {
            return None;
        }
        let got = f.read(&mut piece).ok()?;
        if got == 0 {
            return None;
        }
        *budget = budget.saturating_sub(got as u64);
        buf.extend_from_slice(&piece[..got]);
        for needle in needles {
            let mut from = 0;
            while let Some(at) = find(&buf[from..], needle).map(|i| i + from) {
                let mut start = at;
                while start > 0 && (33..127).contains(&buf[start - 1]) {
                    start -= 1;
                }
                if let Some(slash) = buf[start..at].iter().position(|&c| c == b'/') {
                    let root = String::from_utf8_lossy(&buf[start + slash..at]).to_string();
                    if root.contains("//") {
                        from = at + 1;
                        continue;
                    }
                    let root = Path::new(root.trim_end_matches('/'));
                    // A real workspace is at least three folders deep (`/Users/me/repo`). A
                    // shorter match is a name that happens to end the same way; a wrong origin
                    // could be taken for gone, so keep looking.
                    let deep = root
                        .components()
                        .filter(|c| matches!(c, std::path::Component::Normal(_)))
                        .count()
                        >= 3;
                    if deep
                        && !root.components().any(|c| {
                            matches!(
                                c,
                                std::path::Component::ParentDir | std::path::Component::CurDir
                            )
                        })
                    {
                        return Some(root.to_path_buf());
                    }
                }
                from = at + 1;
            }
        }
        if buf.len() > KEEP {
            buf.drain(..buf.len() - KEEP);
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        let at = hay[i..=hay.len() - needle.len()]
            .iter()
            .position(|&c| c == first)?
            + i;
        if &hay[at + 1..at + needle.len()] == rest {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// Search files for a source path with the workspace written before it: the crate's
/// metadata first (`.rmeta`, then `.rlib`), which names its sources in full, then the
/// rest smallest first. Object files keep the workspace apart from the relative name, so
/// a unit's hundreds of them would spend the budget finding nothing.
fn search(files: &[PathBuf], sources: &[String]) -> Option<PathBuf> {
    let rank = |f: &Path| match f.extension().and_then(|e| e.to_str()) {
        Some("rmeta") => 0,
        Some("rlib") => 1,
        Some("o") => 3,
        _ => 2,
    };
    let mut files: Vec<(u8, u64, &PathBuf)> = files
        .iter()
        .filter_map(|f| {
            let m = fs::symlink_metadata(f).ok()?;
            (m.is_file() && m.len() > 0 && !f.to_string_lossy().ends_with(".d"))
                .then_some((rank(f), m.len(), f))
        })
        .collect();
    files.sort();
    // Each source in full, then its package's folder (`crates/x` for `crates/x/src/lib.rs`):
    // an incremental folder's query cache names the package, not the file.
    let mut needles: Vec<Vec<u8>> = sources
        .iter()
        .take(32)
        .map(|s| format!("/{s}").into_bytes())
        .collect();
    for source in sources.iter().take(32) {
        if let Some((package, _)) = source.split_once("/src/") {
            let needle = format!("/{package}").into_bytes();
            if package.contains('/') && !needles.contains(&needle) {
                needles.push(needle);
            }
        }
    }
    let mut budget = SEARCH_BYTES;
    for (_, _, file) in files {
        if let Some(root) = root_before(file, &needles, &mut budget) {
            return Some(root);
        }
    }
    None
}

/// The folder the compiler ran in, from object files' debug strings: rustc writes a
/// compile unit's name (a source as the `.d` file names it, then `/@/` and an id) and,
/// right after it, that folder in full. Only the first few object files are read.
fn compiled_in(files: &[PathBuf], sources: &[String]) -> Option<PathBuf> {
    let mut objects: Vec<&PathBuf> = files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "o"))
        .collect();
    objects.sort();
    for file in objects.into_iter().take(4) {
        let Ok(bytes) = fs::read(file) else { continue };
        for source in sources.iter().take(32) {
            let needle = format!("\0{source}/@/").into_bytes();
            let mut from = 0;
            while let Some(at) = find(&bytes[from..], &needle).map(|i| i + from) {
                from = at + 1;
                let rest = &bytes[at + needle.len()..];
                let Some(end) = rest.iter().position(|&c| c == 0) else { break };
                let dir = &rest[end + 1..];
                let Some(len) = dir.iter().position(|&c| c == 0) else { break };
                let Ok(dir) = std::str::from_utf8(&dir[..len]) else { continue };
                let root = Path::new(dir);
                let deep = root
                    .components()
                    .filter(|c| matches!(c, std::path::Component::Normal(_)))
                    .count()
                    >= 3;
                if dir.starts_with('/')
                    && deep
                    && !root.components().any(|c| {
                        matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)
                    })
                {
                    return Some(root.to_path_buf());
                }
            }
        }
    }
    None
}

/// The incremental folder a linked unit's objects came from, as its debug map names them
/// (`…/incremental/<crate>-<id>/…`): a test or binary on macOS keeps its debug
/// information there, so that folder's tree is the unit's too.
fn incremental_named(files: &[PathBuf]) -> Option<String> {
    const NEEDLE: &[u8] = b"/incremental/";
    let mut budget = SEARCH_BYTES;
    for file in files {
        if file.extension().is_some_and(|e| e == "d") {
            continue;
        }
        let Ok(mut f) = fs::File::open(file) else { continue };
        let mut buf: Vec<u8> = Vec::new();
        let mut piece = vec![0u8; 8 << 20];
        loop {
            if budget == 0 {
                return None;
            }
            let Ok(got) = f.read(&mut piece) else { break };
            if got == 0 {
                break;
            }
            budget = budget.saturating_sub(got as u64);
            buf.extend_from_slice(&piece[..got]);
            if let Some(at) = find(&buf, NEEDLE) {
                let rest = &buf[at + NEEDLE.len()..];
                if let Some(end) = rest.iter().position(|&c| c == b'/' || c == 0) {
                    if rest.get(end) == Some(&b'/') && end > 0 {
                        return std::str::from_utf8(&rest[..end]).ok().map(str::to_string);
                    }
                }
            }
            if buf.len() > 4096 {
                buf.drain(..buf.len() - 4096);
            }
        }
    }
    None
}

fn files_in(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => stack.extend(names(&p).into_iter().map(|(_, p)| p)),
            Ok(m) if m.is_file() => out.push(p),
            _ => {}
        }
    }
    out
}

/// Fields of a unit's fingerprint that a newer build of the same thing shares: which
/// target, profile, features and flags. Not the dependencies or the source: those change.
fn unit_key(pkg: &str, fingerprint: &Path) -> String {
    let mut parts = vec![pkg.to_string()];
    for (name, path) in names(fingerprint) {
        if !name.ends_with(".json") {
            continue;
        }
        parts.push(name.clone());
        if let Some(v) = fs::read_to_string(&path)
            .ok()
            .and_then(|t| json::parse(&t).ok())
        {
            for field in [
                "target",
                "profile",
                "features",
                "rustflags",
                "compile_kind",
                "config",
                "rustc",
            ] {
                if let Some(value) = v.get(field) {
                    parts.push(format!("{field}={}", json::write(value)));
                }
            }
        }
    }
    parts.join("|")
}

/// A unit's own fingerprint and those of the units it was built on, from its
/// `.fingerprint` folder: Cargo writes its own as 16 hex digits of the number's
/// little-endian bytes, beside a JSON file whose `deps` name each dependency's as a number.
fn fingerprints(fingerprint: &Path) -> (Option<u64>, Vec<u64>) {
    let (mut own, mut deps) = (None, Vec::new());
    for (name, path) in names(fingerprint) {
        if name.ends_with(".json") {
            deps.extend(dep_fingerprints(&fs::read_to_string(&path).unwrap_or_default()));
        } else if !name.starts_with("dep-") && !name.contains('.') {
            let text = fs::read_to_string(&path).unwrap_or_default();
            let text = text.trim();
            if text.len() == 16 {
                if let Ok(bytes) = (0..8)
                    .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16))
                    .collect::<Result<Vec<u8>, _>>()
                {
                    own = Some(u64::from_le_bytes(bytes.try_into().unwrap_or([0; 8])));
                }
            }
        }
    }
    (own, deps)
}

/// The fourth field of each entry in a fingerprint's `"deps":[[id,"name",bool,N],...]`,
/// read from the text: the numbers are 64-bit and would lose digits as floating point.
fn dep_fingerprints(text: &str) -> Vec<u64> {
    let Some(at) = text.find("\"deps\":[") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let (mut depth, mut quoted, mut field, mut word) = (1, false, 0, String::new());
    for c in text[at + 8..].chars() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '[' => {
                depth += 1;
                field = 0;
                word.clear();
            }
            ',' if depth == 2 => {
                field += 1;
                word.clear();
            }
            ']' => {
                if depth == 2 && field == 3 {
                    if let Ok(n) = word.trim().parse() {
                        out.push(n);
                    }
                }
                if depth == 1 {
                    break;
                }
                depth -= 1;
            }
            c if depth == 2 && field == 3 => word.push(c),
            _ => {}
        }
    }
    out
}

/// Origins read before: set name → (origin, or "" for none; its newest change then).
pub type Known = HashMap<String, (String, u64)>;

pub fn read_known(slot: &Path) -> Known {
    let mut out = Known::new();
    let Some(Value::Obj(fields)) = fs::read_to_string(slot.join(ORIGINS))
        .ok()
        .and_then(|t| json::parse(&t).ok())
    else {
        return out;
    };
    for (name, v) in fields {
        if let (Some(origin), Some(at)) = (v.str("origin"), v.u64("newest")) {
            out.insert(name, (origin.to_string(), at));
        }
    }
    out
}

pub fn write_known(slot: &Path, sets: &[Set]) {
    let fields = sets
        .iter()
        .map(|set| {
            let origin = set
                .origin
                .as_ref()
                .map(|o| o.to_string_lossy().to_string())
                .unwrap_or_default();
            (
                set.name.as_str(),
                obj(vec![("origin", s(origin)), ("newest", n64(set.newest))]),
            )
        })
        .collect();
    write_atomic(&slot.join(ORIGINS), &json::write(&obj(fields)));
}

/// Write one of pressroom's records in a slot so that the slot itself does not look
/// changed: an unchanged record is left alone, and one that exists is rewritten in place,
/// because renaming over it would change the slot folder's time, which removal reads as
/// use (rule 3). A reader that meets a half-written record reads none and measures again.
fn write_atomic(path: &Path, text: &str) {
    match fs::read_to_string(path) {
        Ok(was) if was == text => return,
        Ok(_) => {
            let _ = fs::write(path, text);
            return;
        }
        Err(_) => {}
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

/// Read one slot: its sets, their origins, its size and its uses. Reads only.
pub fn scan(slot: &Path, known: &Known) -> Slot {
    let target = slot.join("target");
    let target = if target.is_dir() {
        target
    } else {
        slot.to_path_buf()
    };
    let mut sets = Vec::new();
    for profile in profiles(&target) {
        let rel = |p: &Path| {
            p.strip_prefix(&target)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string()
        };
        // Everything in deps, examples and build that carries a unit's hash.
        let mut by_hash: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut unhashed: HashMap<(String, String), Vec<PathBuf>> = HashMap::new();
        for dir in ["deps", "examples", "build"] {
            for (name, path) in names(&profile.join(dir)) {
                if let Some(hash) = unit_hash(&name) {
                    by_hash.entry(hash.to_string()).or_default().push(path);
                } else if let Some((krate, build)) = unhashed_object(&name) {
                    unhashed.entry((krate.into(), build.into())).or_default().push(path);
                }
            }
        }
        // Crate name → sources its `.d` files name, for the incremental folders below.
        let mut crate_sources: HashMap<String, Vec<String>> = HashMap::new();
        let mut unit_sets = Vec::new();
        let mut read_before: HashSet<String> = HashSet::new();
        for (name, fingerprint) in names(&profile.join(".fingerprint")) {
            let Some(hash) = unit_hash(&name) else {
                continue;
            };
            let pkg = &name[..name.len() - 17];
            let mut paths = vec![fingerprint.clone()];
            paths.extend(by_hash.get(hash).cloned().unwrap_or_default());
            let (mut bytes, mut newest) = (0, 0);
            for p in &paths {
                let (b, n) = measure(p);
                bytes += b;
                newest = newest.max(n);
            }
            let name = rel(&fingerprint).replace("/.fingerprint/", "/");
            // The `.d` files: deps/<crate>-<hash>.d, or inside a build script's folder.
            let mut dep_files: Vec<PathBuf> = paths
                .iter()
                .filter(|p| p.extension().is_some_and(|e| e == "d"))
                .cloned()
                .collect();
            for p in &paths {
                if p.parent().is_some_and(|d| d.ends_with("build")) && p.is_dir() {
                    dep_files.extend(
                        names(p)
                            .into_iter()
                            .map(|(_, p)| p)
                            .filter(|p| p.extension().is_some_and(|e| e == "d")),
                    );
                }
            }
            let relative: Vec<String> = dep_files
                .iter()
                .filter_map(|d| first_source(d))
                .filter(|src| !src.starts_with('/'))
                .collect();
            for d in &dep_files {
                if let Some(stem) = d.file_stem().and_then(|s| s.to_str()) {
                    if let Some(h) = unit_hash(stem) {
                        let krate = stem[..stem.len() - h.len() - 1].to_string();
                        let relative = sources(d).into_iter().filter(|s| !s.starts_with('/'));
                        crate_sources.entry(krate).or_default().extend(relative);
                    }
                }
            }
            // What was read before stands while the files are unchanged, a miss too: looking
            // again reads every file of the set, and a full lane has thousands.
            let origin = match known.get(&name) {
                Some((origin, at)) if *at == newest => {
                    read_before.insert(name.clone());
                    (!origin.is_empty()).then(|| PathBuf::from(origin))
                }
                // Only a workspace's own crates name their sources relatively; a registry
                // or git dependency names them in full and belongs to no one worktree.
                _ if relative.is_empty() => None,
                _ => {
                    let mut files: Vec<PathBuf> = Vec::new();
                    for p in &paths {
                        files.extend(files_in(p));
                    }
                    search(&files, &relative)
                }
            };
            // `/tmp/x` and `/private/tmp/x` are one folder.
            let origin = origin.map(|o| lease::normalise(&o, Path::new("/")));
            let (own, deps) = fingerprints(&fingerprint);
            unit_sets.push(Set {
                kind: Kind::Unit,
                key: unit_key(pkg, &fingerprint),
                name,
                dependency: origin.is_none() && relative.is_empty() && !dep_files.is_empty(),
                origin,
                paths,
                bytes,
                newest,
                own,
                deps,
            });
        }
        let mut incremental_origin: HashMap<String, PathBuf> = HashMap::new();
        for (name, dir) in names(&profile.join("incremental")) {
            let Some(dash) = name.rfind('-') else {
                continue;
            };
            let krate = name[..dash].to_string();
            let (bytes, newest) = measure(&dir);
            let set_name = format!("{}/incremental/{name}", rel(&profile));
            let origin = match known.get(&set_name) {
                Some((origin, at)) if *at == newest => {
                    (!origin.is_empty()).then(|| PathBuf::from(origin))
                }
                _ => crate_sources.get(&krate).and_then(|sources| {
                    let mut sources = sources.clone();
                    sources.sort();
                    sources.dedup();
                    let files = files_in(&dir);
                    search(&files, &sources).or_else(|| compiled_in(&files, &sources))
                }),
            };
            let origin = origin.map(|o| lease::normalise(&o, Path::new("/")));
            if let Some(origin) = &origin {
                incremental_origin.insert(name.clone(), origin.clone());
            }
            sets.push(Set {
                kind: Kind::Incremental,
                name: set_name,
                key: krate,
                origin,
                paths: vec![dir],
                bytes,
                newest,
                dependency: false,
                own: None,
                deps: Vec::new(),
            });
        }
        // A test or binary whose own files name no tree takes the tree of the incremental
        // folder its objects came from.
        for unit in unit_sets
            .iter_mut()
            .filter(|u| u.origin.is_none() && !u.dependency && !read_before.contains(&u.name))
        {
            unit.origin = incremental_named(&unit.paths).and_then(|inc| incremental_origin.get(&inc).cloned());
        }
        sets.extend(unit_sets);
        for ((krate, build), paths) in unhashed {
            let (mut bytes, mut newest) = (0, 0);
            for p in &paths {
                let (b, n) = measure(p);
                bytes += b;
                newest = newest.max(n);
            }
            sets.push(Set {
                kind: Kind::Unit,
                name: format!("{}/{krate}.{build}", rel(&profile)),
                key: krate,
                origin: None,
                paths,
                bytes,
                newest,
                dependency: false,
                own: None,
                deps: Vec::new(),
            });
        }
    }
    Slot {
        bytes: size_on_disk(slot),
        uses: read_uses(slot),
        path: slot.to_path_buf(),
        sets,
    }
}

pub fn read_uses(slot: &Path) -> HashMap<PathBuf, u64> {
    let mut out = HashMap::new();
    if let Some(Value::Obj(fields)) = fs::read_to_string(slot.join(USES))
        .ok()
        .and_then(|t| json::parse(&t).ok())
    {
        for (tree, at) in fields {
            if let Value::Num(at) = at {
                out.insert(PathBuf::from(tree), at as u64);
            }
        }
    }
    out
}

/// Record that a job from `tree` ran in `slot` (rule 32). Entries older than 90 days go.
pub fn record_use(slot: &Path, tree: &Path, at: u64) {
    let mut uses = read_uses(slot);
    uses.retain(|_, when| at.saturating_sub(*when) < 90 * 86400);
    uses.insert(tree.to_path_buf(), at);
    let mut fields: Vec<(String, Value)> = uses
        .into_iter()
        .map(|(tree, at)| (tree.to_string_lossy().to_string(), n64(at)))
        .collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    write_atomic(&slot.join(USES), &json::write(&Value::Obj(fields)));
}

pub fn read_size(slot: &Path) -> Option<u64> {
    fs::read_to_string(slot.join(SIZE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn write_size(slot: &Path, bytes: u64) {
    write_atomic(&slot.join(SIZE), &bytes.to_string());
}

/// The last measured size of a slot, else its size now.
pub fn known_size(slot: &Path) -> u64 {
    read_size(slot).unwrap_or_else(|| size_on_disk(slot))
}

/// Everything in a slot as one set: a slot of a lane that copies another goes whole
/// (rule 31), its records with it.
pub fn whole(slot: &Slot) -> Set {
    Set {
        kind: Kind::Unit,
        name: "(the whole slot)".into(),
        key: String::new(),
        origin: None,
        paths: names(&slot.path).into_iter().map(|(_, p)| p).collect(),
        bytes: slot.bytes,
        newest: 0,
        dependency: false,
        own: None,
        deps: Vec::new(),
    }
}

/// A slot known only by its last measured size: another job's, read for the budget.
#[cfg(test)]
pub fn sized(slot: &Path) -> Slot {
    Slot {
        path: slot.to_path_buf(),
        bytes: read_size(slot).unwrap_or(0),
        ..Slot::default()
    }
}

/// The slots of one `lanes/<repo>/<toolchain>` folder, numbered ones only, in order.
pub fn slots(lane: &Path) -> Vec<PathBuf> {
    let mut out: Vec<(u32, PathBuf)> = names(lane)
        .into_iter()
        .filter(|(_, p)| p.is_dir())
        .filter_map(|(name, p)| Some((name.parse().ok()?, p)))
        .collect();
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeping_records_does_not_make_a_slot_look_changed() {
        let slot = temp("records");
        write_size(&slot, 1);
        let old = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&slot)
            .status()
            .unwrap();
        assert!(old.success());
        let time = || fs::metadata(&slot).unwrap().modified().unwrap();
        let before = time();
        write_size(&slot, 1);
        write_size(&slot, 2);
        assert_eq!(time(), before);
        assert_eq!(read_size(&slot), Some(2));
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pr-prune-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// One workspace crate `colophon-ffi` built from `origin`, as Cargo lays it out.
    fn build(slot: &Path, origin: &str, hash: &str, inc: &str, features: &str) {
        let d = slot.join("target/debug");
        let fp = d.join(format!(".fingerprint/colophon-ffi-{hash}"));
        put(&fp.join("invoked.timestamp"), b"");
        put(
            &fp.join("lib-colophon_ffi.json"),
            format!(r#"{{"rustc":1,"features":"{features}","target":2,"profile":3,"path":4,"deps":[[5,"x",false,{hash_n}]]}}"#, hash_n = u64::from_str_radix(hash, 16).unwrap() % 1000).as_bytes(),
        );
        put(
            &d.join(format!("deps/colophon_ffi-{hash}.d")),
            format!("{}/deps/colophon_ffi-{hash}.d: crates/colophon-ffi/src/lib.rs crates/colophon-ffi/src/keys.rs\n", d.display()).as_bytes(),
        );
        let mut rlib = vec![0u8; 3000];
        rlib.extend_from_slice(
            format!("\x05{origin}/crates/colophon-ffi/src/lib.rs\x00").as_bytes(),
        );
        put(&d.join(format!("deps/libcolophon_ffi-{hash}.rlib")), &rlib);
        put(&d.join(format!("deps/libcolophon_ffi-{hash}.rmeta")), b"");
        let session = d.join(format!("incremental/colophon_ffi-{inc}/s-abc-def"));
        put(&session.join("work-products.bin"), b"RSIC");
        put(
            &session.join("query-cache.bin"),
            format!("..{origin}/crates/colophon-ffi/src/keys.rs..").as_bytes(),
        );
        // A registry dependency: named in full, so it belongs to nobody.
        let reg = d.join(".fingerprint/serde-00000000000000aa");
        put(&reg.join("lib-serde.json"), br#"{"rustc":1}"#);
        put(
            &d.join("deps/serde-00000000000000aa.d"),
            b"x: /home/someone/.cargo/registry/src/index/serde-1.0/src/lib.rs\n",
        );
    }

    fn set_age(slot: &Path, hash: &str, inc: &str, at: u64) {
        let d = slot.join("target/debug");
        let times = |p: &Path| {
            let f = fs::File::options().write(true).open(p).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(at))
                .unwrap();
        };
        for p in files_in(&d.join(format!(".fingerprint/colophon-ffi-{hash}")))
            .into_iter()
            .chain(files_in(&d.join(format!("incremental/colophon_ffi-{inc}"))))
            .chain(["rlib", "rmeta"].map(|e| d.join(format!("deps/libcolophon_ffi-{hash}.{e}"))))
            .chain([d.join(format!("deps/colophon_ffi-{hash}.d"))])
        {
            times(&p);
        }
    }

    #[test]
    fn a_short_path_before_the_source_is_not_an_origin() {
        let dir = temp("short");
        let file = dir.join("bin");
        put(
            &file,
            b"\x01/records/src/lib.rs\x00 then \x01/work/colophon-wt/a/src/lib.rs\x00",
        );
        let mut budget = 1 << 20;
        assert_eq!(
            root_before(&file, &[b"/src/lib.rs".to_vec()], &mut budget),
            Some("/work/colophon-wt/a".into())
        );
        put(&file, b"\x01/records/src/lib.rs\x00");
        let mut budget = 1 << 20;
        assert_eq!(
            root_before(&file, &[b"/src/lib.rs".to_vec()], &mut budget),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_origin_that_never_existed_here_is_not_gone() {
        let dir = temp("never");
        assert!(is_gone(&dir.join("worktree")));
        assert!(!is_gone(&dir));
        assert!(!is_gone(Path::new("/records-nowhere/x/y")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashes_in_cargo_file_names() {
        assert_eq!(
            unit_hash("colophon-ffi-03ce87ab60aa5e1b"),
            Some("03ce87ab60aa5e1b")
        );
        assert_eq!(
            unit_hash("libcolophon_ffi-2273be3353d49a23.rlib"),
            Some("2273be3353d49a23")
        );
        assert_eq!(
            unit_hash("colophon_ffi-2273be3353d49a23.d"),
            Some("2273be3353d49a23")
        );
        assert_eq!(
            unit_hash("x-2273be3353d49a23.x.rcgu.o"),
            Some("2273be3353d49a23")
        );
        assert_eq!(unit_hash("colophon_ffi-0kacwi3mra3lb"), None);
        assert_eq!(unit_hash("libcolophon_ffi.a"), None);
        assert_eq!(unit_hash("a-2273BE3353D49A23"), None);
    }

    #[test]
    fn each_build_is_traced_to_the_worktree_it_came_from() {
        let slot = temp("trace");
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a1",
            "0aaaaaaaaaaaa",
            "",
        );
        build(
            &slot,
            "/work/colophon-wt/b",
            "00000000000000b1",
            "0bbbbbbbbbbbb",
            "",
        );
        let scanned = scan(&slot, &Known::new());
        let origin_of = |name: &str| {
            scanned
                .sets
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| {
                    panic!(
                        "no set {name}: {:?}",
                        scanned.sets.iter().map(|s| &s.name).collect::<Vec<_>>()
                    )
                })
                .origin
                .clone()
        };
        assert_eq!(
            origin_of("debug/colophon-ffi-00000000000000a1"),
            Some("/work/colophon-wt/a".into())
        );
        assert_eq!(
            origin_of("debug/colophon-ffi-00000000000000b1"),
            Some("/work/colophon-wt/b".into())
        );
        assert_eq!(
            origin_of("debug/incremental/colophon_ffi-0aaaaaaaaaaaa"),
            Some("/work/colophon-wt/a".into())
        );
        assert_eq!(
            origin_of("debug/incremental/colophon_ffi-0bbbbbbbbbbbb"),
            Some("/work/colophon-wt/b".into())
        );
        assert_eq!(origin_of("debug/serde-00000000000000aa"), None);
        // A unit's set is its fingerprint and every file with its hash.
        let unit = scanned
            .sets
            .iter()
            .find(|s| s.name == "debug/colophon-ffi-00000000000000a1")
            .unwrap();
        let mut files: Vec<String> = unit
            .paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "colophon-ffi-00000000000000a1",
                "colophon_ffi-00000000000000a1.d",
                "libcolophon_ffi-00000000000000a1.rlib",
                "libcolophon_ffi-00000000000000a1.rmeta"
            ]
        );
        assert!(unit.bytes > 0);

        // What was read is kept, and read back without searching the files again.
        write_known(&slot, &scanned.sets);
        fs::remove_file(slot.join("target/debug/deps/libcolophon_ffi-00000000000000a1.rlib"))
            .unwrap();
        let again = scan(&slot, &read_known(&slot));
        let unit = again
            .sets
            .iter()
            .find(|s| s.name == "debug/colophon-ffi-00000000000000a1")
            .unwrap();
        // The newest change moved (a file went), so it was searched again and not found.
        assert!(unit.origin.is_none() || unit.origin == Some("/work/colophon-wt/a".into()));
        let _ = fs::remove_dir_all(&slot);
    }

    fn plan_for(
        slots: &[Slot],
        budget: Option<u64>,
        protect: Option<&Path>,
        gone: &[&str],
    ) -> Vec<(String, &'static str)> {
        let gone: Vec<PathBuf> = gone.iter().map(PathBuf::from).collect();
        let is_gone = |p: &Path| gone.iter().any(|g| g == p);
        let ask = Ask {
            budget,
            protect,
            given_up: &[],
            gone: &is_gone,
            short: false,
        };
        let all = vec![true; slots.len()];
        let mut out: Vec<(String, &'static str)> = plan(slots, &all, &ask)
            .into_iter()
            .map(|p| (p.set.name, p.why.name()))
            .collect();
        out.sort();
        out
    }

    /// One unit in `slot`: `own` is its fingerprint, `deps` those it was built on; a
    /// workspace crate of `origin`, or a registry dependency when `origin` is empty.
    fn unit(slot: &Path, pkg: &str, hash: &str, origin: &str, own: Option<u64>, deps: &[u64]) {
        let d = slot.join("target/debug");
        let krate = pkg.replace('-', "_");
        let fp = d.join(format!(".fingerprint/{pkg}-{hash}"));
        let deps: Vec<String> = deps.iter().map(|n| format!(r#"[1,"d",false,{n}]"#)).collect();
        put(
            &fp.join(format!("lib-{krate}.json")),
            format!(r#"{{"rustc":1,"features":"[]","deps":[{}],"local":[]}}"#, deps.join(",")).as_bytes(),
        );
        if let Some(own) = own {
            let hex: String = own.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
            put(&fp.join(format!("lib-{krate}")), hex.as_bytes());
        }
        let source = if origin.is_empty() {
            format!("/home/someone/.cargo/registry/src/index/{pkg}-1.0/src/lib.rs")
        } else {
            format!("crates/{pkg}/src/lib.rs")
        };
        put(&d.join(format!("deps/{krate}-{hash}.d")), format!("x: {source}\n").as_bytes());
        let mut rlib = vec![0u8; 100];
        if !origin.is_empty() {
            rlib.extend_from_slice(format!("\x05{origin}/crates/{pkg}/src/lib.rs\x00").as_bytes());
        }
        put(&d.join(format!("deps/lib{krate}-{hash}.rlib")), &rlib);
    }

    #[test]
    fn an_incremental_folder_is_traced_by_the_folder_its_objects_were_compiled_in() {
        let slot = temp("objects");
        build(&slot, "/work/colophon-wt/a", "00000000000000a1", "0aaaaaaaaaaaa", "");
        // An integration test's folder: its objects write the tree and the source apart.
        let session = slot.join("target/debug/incremental/colophon_ffi-0cccccccccccc/s-abc-def");
        put(&session.join("query-cache.bin"), b"..colophon-ffi/src/lib.rs..");
        put(
            &session.join("1x.o"),
            b"rustc 1.99\x00crates/colophon-ffi/src/lib.rs/@/05l3cjeug1\x00/work/colophon-wt/a\x00std\x00",
        );
        let scanned = scan(&slot, &Known::new());
        let set = scanned
            .sets
            .iter()
            .find(|s| s.name.ends_with("colophon_ffi-0cccccccccccc"))
            .unwrap();
        assert_eq!(set.origin.as_deref(), Some(Path::new("/work/colophon-wt/a")));
        // A test binary that names no tree itself, only the folder its objects came from.
        let d = slot.join("target/debug");
        let fp = d.join(".fingerprint/colophon-ffi-00000000000000e1");
        put(&fp.join("test-integration-test-law.json"), br#"{"rustc":1,"deps":[]}"#);
        put(&d.join("deps/law-00000000000000e1.d"), b"x: crates/colophon-ffi/tests/law.rs\n");
        let mut binary = vec![0u8; 100];
        binary.extend_from_slice(
            format!("\x00{}/incremental/colophon_ffi-0cccccccccccc/s-abc-def/1x.o\x00", d.display()).as_bytes(),
        );
        put(&d.join("deps/law-00000000000000e1"), &binary);
        let scanned = scan(&slot, &Known::new());
        let test = scanned.sets.iter().find(|s| s.name.ends_with("-00000000000000e1")).unwrap();
        assert_eq!(test.origin.as_deref(), Some(Path::new("/work/colophon-wt/a")));
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn a_dependency_goes_with_the_last_build_that_used_it() {
        let root = temp("deps");
        let slot = root.join("slot");
        let (a, b) = ("/work/trees/a", "/work/trees/b");
        // Big numbers: Cargo's fingerprints use all 64 bits.
        let (core, shared, only_a, deep, unread) =
            (u64::MAX - 1, 1u64 << 60, (1u64 << 63) + 7, 12_345_678_901_234_567_890u64, 99);
        unit(&slot, "deep-dep", "00000000000000d1", "", Some(deep), &[]);
        unit(&slot, "only-a", "00000000000000a1", "", Some(only_a), &[deep]);
        unit(&slot, "shared", "00000000000000b1", "", Some(shared), &[]);
        unit(&slot, "unread", "00000000000000c1", "", None, &[]);
        unit(&slot, "app", "1111111111111111", a, Some(core), &[only_a, shared]);
        unit(&slot, "app", "2222222222222222", b, Some(core + 1), &[shared, unread]);
        let scanned = scan(&slot, &Known::new());
        assert_eq!(
            dep_fingerprints(r#"{"deps":[[1,"a,b",false,18446744073709551614],[2,"c",true,5]],"x":[[9,9,9,9]]}"#),
            vec![u64::MAX - 1, 5]
        );

        // Nothing gone: every dependency is still built on.
        assert!(plan_for(std::slice::from_ref(&scanned), None, None, &[]).is_empty());
        // Tree a gone: its build goes, then what only it used, all the way down; what b
        // uses stays, and so does a dependency whose own fingerprint could not be read.
        assert_eq!(
            plan_for(&[scanned], None, None, &[a]),
            vec![
                ("debug/app-1111111111111111".to_string(), "gone"),
                ("debug/deep-dep-00000000000000d1".to_string(), "unneeded"),
                ("debug/only-a-00000000000000a1".to_string(), "unneeded"),
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn origins_are_read_as_rustc_writes_them_and_a_miss_stands_until_the_files_change() {
        let slot = temp("origins");
        build(&slot, "/work/colophon-wt/c", "00000000000000c1", "0cccccccccccc", "");
        let d = slot.join("target/debug");
        // A query cache names the package folder, not the file.
        put(
            &d.join("incremental/colophon_ffi-0cccccccccccc/s-abc-def/query-cache.bin"),
            b"\x01/work/colophon-wt/c/crates/colophon-ffi\x00",
        );
        // An object file names the source relative to a folder written elsewhere.
        put(
            &d.join("deps/colophon_ffi-00000000000000c1.0aaa.rcgu.o"),
            b"crates/colophon-ffi/src/lib.rs\x00/elsewhere/entirely\x00",
        );
        let first = scan(&slot, &Known::new());
        // A search that found nothing is not made again while the files are as they were, and is
        // once they change.
        let missed = |newest: u64| -> Known {
            first.sets.iter().map(|set| (set.name.clone(), (String::new(), set.newest + newest))).collect()
        };
        let here = Some(Path::new("/work/colophon-wt/c"));
        for (known, origin) in [(Known::new(), here), (missed(0), None), (missed(1), here)] {
            let scanned = scan(&slot, &known);
            for name in ["debug/colophon-ffi-00000000000000c1", "debug/incremental/colophon_ffi-0cccccccccccc"] {
                let set = scanned.sets.iter().find(|s| s.name == name).unwrap();
                assert_eq!(set.origin.as_deref(), origin, "{name}");
            }
        }
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn a_gone_worktree_takes_its_builds_with_it() {
        let slot = temp("gone");
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a1",
            "0aaaaaaaaaaaa",
            "",
        );
        build(
            &slot,
            "/work/colophon-wt/b",
            "00000000000000b1",
            "0bbbbbbbbbbbb",
            "",
        );
        let scanned = scan(&slot, &Known::new());
        assert_eq!(
            plan_for(
                std::slice::from_ref(&scanned),
                None,
                None,
                &["/work/colophon-wt/a"]
            ),
            [
                ("debug/colophon-ffi-00000000000000a1".to_string(), "gone"),
                (
                    "debug/incremental/colophon_ffi-0aaaaaaaaaaaa".to_string(),
                    "gone"
                ),
            ]
        );
        // Nothing else goes without a budget, and nothing at all when every worktree is there.
        assert!(plan_for(std::slice::from_ref(&scanned), None, None, &[]).is_empty());
        // A tool that gave a worktree up (removed it) names it, and its builds go too.
        let all = [true];
        let given = [PathBuf::from("/work/colophon-wt/b")];
        let ask = Ask {
            budget: None,
            protect: None,
            given_up: &given,
            gone: &|_| false,
            short: false,
        };
        assert_eq!(plan(std::slice::from_ref(&scanned), &all, &ask).len(), 2);
        // A slot that is held loses nothing.
        let ask = Ask {
            budget: None,
            protect: None,
            given_up: &given,
            gone: &|_| true,
            short: false,
        };
        assert!(plan(&[scanned], &[false], &ask).is_empty());
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn over_budget_older_builds_go_first_then_the_least_used_worktree() {
        let slot = temp("budget");
        // Worktree a: an old and a new build of the same library; b: one build.
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a1",
            "0aaaaaaaaaaa1",
            "",
        );
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a2",
            "0aaaaaaaaaaa2",
            "",
        );
        build(
            &slot,
            "/work/colophon-wt/b",
            "00000000000000b1",
            "0bbbbbbbbbbbb",
            "",
        );
        set_age(&slot, "00000000000000a1", "0aaaaaaaaaaa1", 1_000);
        set_age(&slot, "00000000000000a2", "0aaaaaaaaaaa2", 3_000);
        set_age(&slot, "00000000000000b1", "0bbbbbbbbbbbb", 2_000);
        let scanned = scan(&slot, &Known::new());
        let size = |name: &str| {
            scanned
                .sets
                .iter()
                .find(|s| s.name.ends_with(name))
                .unwrap()
                .bytes
        };
        let older = size("colophon-ffi-00000000000000a1") + size("colophon_ffi-0aaaaaaaaaaa1");

        // Within budget: nothing.
        assert!(plan_for(
            std::slice::from_ref(&scanned),
            Some(scanned.bytes),
            None,
            &[]
        )
        .is_empty());
        // Just over: the older build of a goes, nothing else.
        assert_eq!(
            plan_for(
                std::slice::from_ref(&scanned),
                Some(scanned.bytes - older),
                None,
                &[]
            ),
            [
                ("debug/colophon-ffi-00000000000000a1".to_string(), "older"),
                (
                    "debug/incremental/colophon_ffi-0aaaaaaaaaaa1".to_string(),
                    "older"
                ),
            ]
        );
        // Disk short with no budget (rule 40): older builds go, and nothing else.
        let short = Ask {
            budget: None,
            protect: None,
            given_up: &[],
            gone: &|_| false,
            short: true,
        };
        let mut picked: Vec<(String, &'static str)> =
            plan(std::slice::from_ref(&scanned), &[true], &short)
                .into_iter()
                .map(|p| (p.set.name, p.why.name()))
                .collect();
        picked.sort();
        assert_eq!(
            picked,
            [
                ("debug/colophon-ffi-00000000000000a1".to_string(), "older"),
                (
                    "debug/incremental/colophon_ffi-0aaaaaaaaaaa1".to_string(),
                    "older"
                ),
            ]
        );
        // Further over: then b, used less recently than a's newest build.
        let picked = plan_for(
            std::slice::from_ref(&scanned),
            Some(scanned.bytes - older - 1),
            None,
            &[],
        );
        assert!(
            picked.contains(&("debug/colophon-ffi-00000000000000b1".to_string(), "unused")),
            "{picked:?}"
        );
        assert!(!picked.iter().any(|(n, _)| n.ends_with("00000000000000a2")));
        // b ran a job here after a's last build: a goes instead.
        let mut used = scanned.clone();
        used.uses.insert("/work/colophon-wt/b".into(), 5_000);
        let picked = plan_for(&[used.clone()], Some(scanned.bytes - older - 1), None, &[]);
        assert!(
            picked.contains(&("debug/colophon-ffi-00000000000000a2".to_string(), "unused")),
            "{picked:?}"
        );
        // The asking job's own worktree is never taken as unused, even far over budget.
        let picked = plan_for(
            &[used],
            Some(0),
            Some(Path::new("/work/colophon-wt/a")),
            &[],
        );
        assert!(
            !picked
                .iter()
                .any(|(n, w)| n.ends_with("00000000000000a2") && *w == "unused"),
            "{picked:?}"
        );
        // Registry builds are never picked.
        let picked = plan_for(&[scanned], Some(0), None, &[]);
        assert!(!picked.iter().any(|(n, _)| n.contains("serde")));
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn over_budget_builds_with_no_origin_go_too_the_oldest_first() {
        let set = |name: &str, origin: Option<&str>, newest: u64, own: Option<u64>, deps: &[u64]| Set {
            kind: Kind::Unit,
            name: name.into(),
            key: name.into(),
            origin: origin.map(PathBuf::from),
            paths: vec![],
            bytes: 10,
            newest,
            dependency: own.is_some(),
            own,
            deps: deps.to_vec(),
        };
        let slot = Slot {
            bytes: 50,
            sets: vec![
                set("recent", None, 400, None, &[]),
                set("tree", Some("/work/colophon-wt/a"), 200, None, &[]),
                set("oldest", None, 100, None, &[7]),
                set("mine", Some("/work/colophon-wt/me"), 50, None, &[]),
                set("serde", None, 10, Some(7), &[]),
            ],
            ..Slot::default()
        };
        let mine = Path::new("/work/colophon-wt/me");
        let picked = |budget| plan_for(std::slice::from_ref(&slot), Some(budget), Some(mine), &[]);
        assert!(picked(50).is_empty());
        // The oldest goes, and the dependency only it was built on.
        let first = [("oldest".to_string(), "untraced"), ("serde".to_string(), "unneeded")];
        assert_eq!(picked(40), first);
        // By last use, whether or not the origin is known; the asking job's own tree stays.
        let all: Vec<String> = picked(0).into_iter().map(|(name, _)| name).collect();
        assert_eq!(all, ["oldest", "recent", "serde", "tree"]);
        assert!(!picked(20).iter().any(|(name, _)| name == "recent"));
    }

    #[test]
    fn nested_targets_and_objects_with_no_hash_are_builds_too() {
        let slot = temp("nested");
        let nested = "target/apple/aarch64-apple-ios/aarch64-apple-ios/release";
        put(&slot.join(nested).join(".fingerprint/forme-00000000000000a1/lib-forme"), b"x");
        put(&slot.join(nested).join("deps/libforme-00000000000000a1.rlib"), &[1; 9000]);
        let debug = slot.join("target/debug");
        fs::create_dir_all(debug.join(".fingerprint")).unwrap();
        for build in ["06dignz", "15asw4j"] {
            for unit in ["0aaa", "0bbb"] {
                put(&debug.join(format!("deps/forme_ffi.{unit}.{build}.rcgu.o")), &[2; 9000]);
            }
        }
        put(&debug.join("deps/libforme_ffi.a"), &[3; 9000]);
        let mut found: Vec<(String, usize)> =
            scan(&slot, &Known::new()).sets.into_iter().map(|s| (s.name, s.paths.len())).collect();
        found.sort();
        assert_eq!(
            found,
            [
                (format!("{}/forme-00000000000000a1", &nested[7..]), 2),
                ("debug/forme_ffi.06dignz".to_string(), 2),
                ("debug/forme_ffi.15asw4j".to_string(), 2),
            ]
        );
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn other_slots_count_toward_the_budget_but_lose_nothing() {
        let slot = temp("others");
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a1",
            "0aaaaaaaaaaa1",
            "",
        );
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a2",
            "0aaaaaaaaaaa2",
            "",
        );
        set_age(&slot, "00000000000000a1", "0aaaaaaaaaaa1", 1_000);
        let own = scan(&slot, &Known::new());
        let other = Slot {
            path: "/elsewhere/1".into(),
            bytes: 1 << 30,
            ..Slot::default()
        };
        let ask = Ask {
            budget: Some(1 << 30),
            protect: None,
            given_up: &[],
            gone: &|_| false,
            short: false,
        };
        let picks = plan(&[own.clone(), other.clone()], &[true, false], &ask);
        assert!(!picks.is_empty() && picks.iter().all(|p| p.slot == 0));
        // Within budget once the other slot is left out.
        let ask = Ask {
            budget: Some(own.bytes),
            ..ask
        };
        assert!(plan(&[own], &[true], &ask).is_empty());
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn removal_stops_when_the_slot_is_no_longer_held() {
        let slot = temp("held");
        build(
            &slot,
            "/work/colophon-wt/a",
            "00000000000000a1",
            "0aaaaaaaaaaa1",
            "",
        );
        let scanned = scan(&slot, &Known::new());
        let unit = scanned
            .sets
            .iter()
            .find(|s| s.kind == Kind::Unit && s.origin.is_some())
            .unwrap();
        assert!(remove(unit, &|| false).is_err());
        assert!(unit.paths.iter().all(|p| p.exists()));
        remove(unit, &|| true).unwrap();
        assert!(unit.paths.iter().all(|p| !p.exists()));
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn uses_and_sizes_are_kept_beside_the_target() {
        let slot = temp("uses");
        record_use(&slot, Path::new("/work/a"), 100);
        record_use(&slot, Path::new("/work/b"), 200);
        record_use(&slot, Path::new("/work/a"), 90 * 86400 + 300);
        let uses = read_uses(&slot);
        assert_eq!(uses.get(Path::new("/work/a")), Some(&(90 * 86400 + 300)));
        assert_eq!(uses.get(Path::new("/work/b")), None, "older than 90 days");
        write_size(&slot, 12345);
        assert_eq!(sized(&slot).bytes, 12345);
        let _ = fs::remove_dir_all(&slot);
    }
}
