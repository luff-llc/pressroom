//! press: what an agent may run on this machine without asking anyone. The table below is
//! the allowlist; a harness allows `press` whole. contracts/agent-v1.md.

use std::ffi::{CStr, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const USAGE: i32 = 64;
const UNAVAILABLE: i32 = 69;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Program {
    Pressroom,
    Devdisk,
}

impl Program {
    fn file(self) -> &'static str {
        match self {
            Program::Pressroom => "pressroom",
            Program::Devdisk => "devdisk",
        }
    }
}

/// One thing an agent may run (rule A3). `words` is what follows `press`: one word allows
/// anything after it, two words only that pair (rule A4). `to` is what it becomes.
struct Entry {
    words: &'static str,
    program: Program,
    to: &'static str,
    what: &'static str,
}

const fn e(words: &'static str, program: Program, to: &'static str, what: &'static str) -> Entry {
    Entry {
        words,
        program,
        to,
        what,
    }
}

use Program::{Devdisk as D, Pressroom as P};

/// The allowlist (rules A6 and A7). Change contracts/agent-v1.md first.
#[rustfmt::skip]
const TABLE: &[Entry] = &[
    e("status", P, "status", "what runs, what waits and why, what is leased"),
    e("version", P, "version", "pressroom's version"),
    e("idle", P, "idle", "give your job's threads back while you wait on review, instructions or a device"),
    e("lanes", P, "lanes", "build lanes, their sizes and budgets"),
    e("leases", P, "leases", "live leases"),
    e("may-delete", P, "may-delete", "may a cleanup tool remove this path?"),
    e("job show", P, "job show", "a placed job's state"),
    e("job fetch", P, "job fetch", "a placed job's results, as a tar stream"),
    e("job recipes", P, "job recipes", "the recipes this machine has"),
    e("disk help", D, "help", "devdisk's own help"),
    e("disk status", D, "status", "free space and pressure; --need SIZE: is there room?"),
    e("disk scan", D, "scan", "what is using space, by category and tier"),
    e("disk where", D, "where", "size tree of a folder; --growth: what grew"),
    e("disk hidden", D, "hidden", "space no scan can see"),
    e("disk guide", D, "guide", "disk and simulator conventions for agents"),
    e("disk clean", D, "clean", "remove safe findings (dry run unless --apply)"),
    e("disk claim", D, "claim", "mark what this session made in the last day"),
    e("disk claims", D, "claims", "what is claimed"),
    e("disk release", D, "release", "drop claims of yours; removes nothing"),
    e("disk finish", D, "finish", "remove what you claimed, or the named paths (dry run unless --apply)"),
    e("disk version", D, "version", "devdisk's version"),
    e("sim help", D, "sim help", "the simulator pool's own help"),
    e("sim status", D, "sim status", "the shared simulator pool"),
    e("sim acquire", D, "sim acquire", "lease a pool simulator"),
    e("sim renew", D, "sim renew", "extend simulator leases of yours"),
    e("sim release", D, "sim release", "end a simulator lease of yours"),
    e("sim reap", D, "sim reap", "free idle simulators (dry run unless --apply)"),
];

/// Never in the table, and why (rule A11). Named so a refusal says what to do instead.
#[rustfmt::skip]
const KEPT: &[(&str, &str)] = &[
    ("run", "`pressroom run` runs any command, so it is not on the allowlist; ask for it"),
    ("person", "`pressroom person` is the person's own say over their machine"),
    ("place", "placed work runs code from your tree outside your harness; ask for it"),
    ("do", "recipes run code from your tree outside your harness; ask for `pressroom place`"),
    ("service", "restarting the daemon drops the person's hold; ask for it"),
    ("lease", "a lease with a devdisk holder is a claim; claim what you make with `press disk claim`"),
    ("delete-begin", "removal goes through `press disk clean` and `press disk finish`"),
    ("delete-end", "removal goes through `press disk clean` and `press disk finish`"),
    ("sim run", "it runs any command; run `devdisk sim run -- <command>`, which your harness judges as that command"),
    ("prune", "the daemon prunes lanes itself when work needs room"),
    ("measure", "measuring runs the toolchains it finds in folders an agent can write"),
    ("daemon", "the daemon runs at login; starting one measures toolchains as measure does"),
    ("job probe", "probing measures toolchains as measure does"),
    ("job run", "the machine-to-machine half of placed work is not for agents"),
    ("job exec", "the machine-to-machine half of placed work is not for agents"),
    ("job ssh", "the machine-to-machine half of placed work is not for agents"),
];

/// Options refused under a verb (rule A8): review findings need a person, and roots,
/// exclusions, ages, pool limits and cache claims are the owner's settings, not the caller's.
#[rustfmt::skip]
const OPTIONS_REFUSED: &[(&str, &str, &str)] = &[
    ("disk clean", "--allow-review", "review findings need a decision: claim what you make and `press disk finish`, or ask"),
    ("disk clean", "--root", "project roots are the owner's setting"),
    ("disk clean", "--exclude", "the exclusion list is the owner's setting"),
    ("disk clean", "--older-than", "how long things must lie idle is the owner's setting"),
    ("disk clean", "--tmp-older-than", "how long things must lie idle is the owner's setting"),
    ("disk claim", "--kind cache", "a cache claim keeps a folder of reusable entries; the owner makes those"),
    ("disk claim", "--keep-days", "a cache claim keeps a folder of reusable entries; the owner makes those"),
    ("sim", "--idle", "how long a simulator must lie idle is the owner's setting"),
    ("sim", "--temp-age", "how long a simulator must lie idle is the owner's setting"),
    ("sim", "--max-booted", "the pool's limits are the owner's setting"),
    ("sim", "--pool-max", "the pool's limits are the owner's setting"),
];

/// What reaches the program from the caller's environment (rule A13). Everything else is
/// left out, and PATH and HOME are press's own.
const PASSED: &[&str] = &[
    "USER",
    "LOGNAME",
    "LANG",
    "TERM",
    "NO_COLOR",
    "PRESSROOM_HOLDER",
    "PRESSROOM_JOB",
    "DEVDISK_OWNER",
    "DEVDISK_SCOPE",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
];

const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin";

const HELP_HEAD: &str = "\
press: what an agent may run on this machine without asking anyone

Everything below is allowed for agents, and nothing else is. A harness allows `press`
whole; `press allowlist` prints the rule for each. contracts/agent-v1.md.

";

#[derive(Debug, PartialEq)]
enum Decision {
    /// Run this program with these arguments.
    Run(Program, Vec<String>),
    Help,
    Allowlist {
        json: bool,
    },
    Refuse(String),
}

fn decide(args: &[String]) -> Decision {
    let first = args.first().map(String::as_str).unwrap_or("help");
    let second = args.get(1).map(String::as_str);
    match first {
        "help" | "--help" | "-h" => return Decision::Help,
        "allowlist" => {
            return match &args[1..] {
                [] => Decision::Allowlist { json: false },
                [j] if j == "--json" => Decision::Allowlist { json: true },
                _ => Decision::Refuse("allowlist takes only --json".into()),
            }
        }
        _ => {}
    }
    let pair = second.map(|s| format!("{first} {s}"));
    for (words, why) in KEPT {
        if *words == first || Some(*words) == pair.as_deref() {
            return Decision::Refuse(format!("`press {words}` is refused: {why}."));
        }
    }
    // A word is matched as a word: `press 'disk status'` is not `press disk status`.
    let one = TABLE
        .iter()
        .find(|t| !t.words.contains(' ') && t.words == first);
    let two = pair
        .as_deref()
        .filter(|_| !first.contains(' '))
        .and_then(|p| TABLE.iter().find(|t| t.words.contains(' ') && t.words == p));
    let (entry, rest) = match (one, two) {
        (Some(t), _) => (t, &args[1..]),
        (None, Some(t)) => (t, &args[2..]),
        (None, None) => {
            let verbs: Vec<&str> = TABLE
                .iter()
                .filter(|t| t.words.starts_with(&format!("{first} ")))
                .map(|t| t.words)
                .collect();
            return Decision::Refuse(if verbs.is_empty() {
                format!(
                    "`press {}` is not on the allowlist (press help lists it)",
                    args.join(" ")
                )
            } else {
                format!(
                    "`press {}` is not on the allowlist; {first} offers: {}",
                    args.join(" "),
                    verbs.join(", ")
                )
            });
        }
    };
    if let Some((option, why)) = refused_option(entry.words, rest) {
        return Decision::Refuse(format!(
            "`press {} {option}` is refused: {why}.",
            entry.words
        ));
    }
    let mut out: Vec<String> = entry.to.split(' ').map(String::from).collect();
    out.extend(rest.iter().cloned());
    Decision::Run(entry.program, out)
}

/// The first option the verb refuses, given as `--opt`, `--opt=value` or, for an option
/// with its value in the table (`--kind cache`), as those two words or `--kind=cache`.
fn refused_option(words: &str, rest: &[String]) -> Option<(&'static str, &'static str)> {
    for (verb, option, why) in OPTIONS_REFUSED {
        if !(words == *verb || words.starts_with(&format!("{verb} "))) {
            continue;
        }
        let hit = match option.split_once(' ') {
            Some((name, value)) => {
                rest.windows(2).any(|w| w[0] == name && w[1] == value)
                    || rest.iter().any(|a| *a == format!("{name}={value}"))
            }
            None => rest
                .iter()
                .any(|a| a == option || a.starts_with(&format!("{option}="))),
        };
        if hit {
            return Some((option, why));
        }
    }
    None
}

fn help() -> String {
    let mut out = String::from(HELP_HEAD);
    for t in TABLE {
        out.push_str(&format!("  press {:<18} {}\n", t.words, t.what));
    }
    out.push_str(
        "\n  press allowlist [--json]   the rule each agent harness needs to allow press\n\nNever here: ",
    );
    let kept: Vec<String> = KEPT.iter().map(|(w, _)| format!("press {w}")).collect();
    out.push_str(&kept.join(", "));
    out.push_str(", `disk clean --allow-review`, and anything that pushes, merges, closes, publishes or deploys.\n");
    out
}

/// A JSON string.
fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn allowlist(json: bool, me: &Path) -> String {
    let path = me.display().to_string();
    let claude = [
        format!("Bash({path})"),
        format!("Bash({path} *)"),
        "Bash(press)".to_string(),
        "Bash(press *)".to_string(),
    ];
    let codex = [
        format!(
            "prefix_rule(pattern=[{}], decision=\"allow\")",
            quote(&path)
        ),
        "prefix_rule(pattern=[\"press\"], decision=\"allow\")".to_string(),
    ];
    if json {
        let verbs: Vec<String> = TABLE
            .iter()
            .map(|t| {
                format!(
                    "{{\"words\":{},\"runs\":{},\"what\":{}}}",
                    quote(t.words),
                    quote(&format!("{} {}", t.program.file(), t.to)),
                    quote(t.what)
                )
            })
            .collect();
        let list = |items: &[String]| items.iter().map(|i| quote(i)).collect::<Vec<_>>().join(",");
        let kept: Vec<String> = KEPT.iter().map(|(w, _)| quote(w)).collect();
        return format!(
            "{{\"version\":\"press.allowlist/1\",\"press\":{},\"claudeCode\":[{}],\"codex\":[{}],\
             \"byPath\":[{}],\"verbs\":[{}],\"never\":[{}]}}\n",
            quote(&path),
            list(&claude),
            list(&codex),
            quote(&path),
            verbs.join(","),
            kept.join(",")
        );
    }
    format!(
        "Allow press, and only press, for this machine's tools:\n\n\
         Claude Code   permissions.allow: {}\n\
         Codex         {}\n\
         By path       {path}   (OpenClaw exec approvals, Antigravity, others that allow a program)\n\n\
         Do not allow `pressroom` or `devdisk` themselves: `pressroom run` runs any command.\n",
        claude.map(|c| quote(&c)).join(", "),
        codex.join("\n              ")
    )
}

/// The folder press is really in, links resolved (rule A2).
fn own_folder() -> Result<(PathBuf, PathBuf), String> {
    let me = std::env::current_exe().map_err(|e| format!("cannot tell where press is: {e}"))?;
    let me = me
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", me.display()))?;
    let dir = me
        .parent()
        .ok_or_else(|| format!("{} has no folder", me.display()))?
        .to_path_buf();
    Ok((me, dir))
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct Passwd {
    name: *const i8,
    passwd: *const i8,
    uid: u32,
    gid: u32,
    gecos: *const i8,
    dir: *const i8,
    shell: *const i8,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct Passwd {
    name: *const i8,
    passwd: *const i8,
    uid: u32,
    gid: u32,
    change: i64,
    class: *const i8,
    gecos: *const i8,
    dir: *const i8,
    shell: *const i8,
    expire: i64,
}

extern "C" {
    fn getuid() -> u32;
    fn getpwuid(uid: u32) -> *const Passwd;
}

/// This user's home folder from the user database, never from `$HOME` (rule A13).
fn home() -> Option<OsString> {
    // SAFETY: getpwuid returns null or a pointer to a static record, read at once and not kept;
    // press is single-threaded.
    unsafe {
        let record = getpwuid(getuid());
        if record.is_null() || (*record).dir.is_null() {
            return None;
        }
        let dir = CStr::from_ptr((*record).dir.cast());
        Some(OsString::from(dir.to_str().ok()?))
    }
}

/// The environment the program gets (rule A13): what PASSED names, `*_CHECKOUT` (which only
/// adds devdisk protections), press's own PATH and the user's real HOME.
fn environment(
    caller: impl Iterator<Item = (OsString, OsString)>,
    dir: &Path,
    home: Option<OsString>,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = caller
        .filter(|(k, _)| {
            let k = k.to_string_lossy();
            PASSED.contains(&k.as_ref()) || k.starts_with("LC_") || k.ends_with("_CHECKOUT")
                // Tests point press at a scratch home; a release build never does (rule A13).
                || (cfg!(debug_assertions) && k == "PRESSROOM_HOME")
        })
        .collect();
    out.push((
        "PATH".into(),
        format!("{}:{SYSTEM_PATH}", dir.display()).into(),
    ));
    if let Some(home) = home {
        out.push(("HOME".into(), home));
    }
    out
}

fn say(text: &str) {
    // A closed pipe (`press status | head`) is not press's error.
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// A reader that stops early (`pressroom status | head -1`) closes the pipe: the command ends
/// quietly, as a shell tool would, instead of reporting a panic.
fn quiet_on_closed_stdout() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if message.starts_with("failed printing to stdout") && message.contains("Broken pipe") {
            std::process::exit(141);
        }
        previous(info);
    }));
}

fn main() {
    quiet_on_closed_stdout();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (me, dir) = match own_folder() {
        Ok(found) => found,
        Err(why) => {
            eprintln!("press: {why}");
            exit(UNAVAILABLE);
        }
    };
    match decide(&args) {
        Decision::Help => say(&help()),
        Decision::Allowlist { json } => say(&allowlist(json, &me)),
        Decision::Refuse(why) => {
            eprintln!("press: {why}");
            exit(USAGE);
        }
        Decision::Run(program, argv) => {
            let file = dir.join(program.file());
            // devdisk then runs only the pressroom beside it, so both must be there (A17).
            let partner = dir.join("pressroom");
            let runnable = std::fs::metadata(&partner)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if !runnable {
                eprintln!(
                    "press: no pressroom beside press (looked for {}); install the Pressroom release, which carries both",
                    partner.display()
                );
                exit(UNAVAILABLE);
            }
            if !file.is_file() {
                eprintln!(
                    "press: no {} beside press (looked for {}); install the Pressroom release, which carries both",
                    program.file(),
                    file.display()
                );
                exit(UNAVAILABLE);
            }
            let error = Command::new(&file)
                .args(&argv)
                .env_clear()
                .envs(environment(std::env::vars_os(), &dir, home()))
                .exec();
            eprintln!("press: cannot run {}: {error}", file.display());
            exit(UNAVAILABLE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(line: &str) -> Decision {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        decide(&args)
    }

    fn runs(line: &str) -> (Program, String) {
        match d(line) {
            Decision::Run(p, a) => (p, a.join(" ")),
            other => panic!("{line}: {other:?}"),
        }
    }

    fn refused(line: &str) -> bool {
        matches!(d(line), Decision::Refuse(_))
    }

    #[test]
    fn passes_allowed_verbs_on_unchanged() {
        assert_eq!(runs("status --json"), (P, "status --json".into()));
        assert_eq!(runs("job recipes"), (P, "job recipes".into()));
    }

    #[test]
    fn maps_disk_and_sim_onto_devdisk() {
        assert_eq!(
            runs("disk clean --need 4G --json"),
            (D, "clean --need 4G --json".into())
        );
        assert_eq!(
            runs("disk status --need 4G"),
            (D, "status --need 4G".into())
        );
        assert_eq!(
            runs("sim acquire --owner s --boot"),
            (D, "sim acquire --owner s --boot".into())
        );
        assert_eq!(runs("sim help"), (D, "sim help".into()));
        assert_eq!(runs("disk finish --all"), (D, "finish --all".into()));
        assert_eq!(
            runs("sim release --owner s --all"),
            (D, "sim release --owner s --all".into())
        );
    }

    #[test]
    fn deleting_verbs_pass_with_apply() {
        assert_eq!(
            runs("disk finish --all --apply"),
            (D, "finish --all --apply".into())
        );
        assert_eq!(runs("sim reap --apply"), (D, "sim reap --apply".into()));
        assert_eq!(runs("disk release /tmp/x"), (D, "release /tmp/x".into()));
    }

    #[test]
    fn refuses_what_runs_code_or_belongs_to_the_person() {
        for line in [
            "run -- rm -rf /",
            "run --threads 2 -- cargo test",
            "person hold",
            "place --repo r --kind k",
            "do test",
            "service restart",
            "job run",
            "job exec abc",
            "job ssh",
            "sim",
            "disk",
            "disk rm /",
            "lease",
            "push",
            "devdisk clean",
            "lease add --kind build --holder devdisk:x /etc",
            "lease release abc",
            "prune --apply",
            "delete-begin /x",
            "disk claim /x --kind cache --keep-days 0",
            "disk claim /x --kind=cache",
            "disk clean --all-safe --older-than 0 --apply",
            "disk clean --all-safe --tmp-older-than=0 --apply",
            "sim reap --idle 0 --apply",
            "sim run -- xcodebuild test",
            "sim acquire --pool-max 50",
            "measure",
            "daemon",
            "job probe",
        ] {
            assert!(refused(line), "{line} should be refused");
        }
    }

    #[test]
    fn clean_takes_no_review_roots_or_exclusions() {
        assert!(refused("disk clean --path /tmp/x --allow-review --apply"));
        assert!(refused("disk clean --all-safe --allow-review --apply"));
        assert!(refused("disk clean --all-safe --root /tmp --apply"));
        assert!(refused("disk clean --all-safe --exclude !/x --apply"));
        assert!(refused("disk clean --all-safe --exclude=!/x --apply"));
        assert_eq!(
            runs("disk clean --all-safe"),
            (D, "clean --all-safe".into())
        );
        assert_eq!(
            runs("disk scan --root /tmp"),
            (D, "scan --root /tmp".into())
        );
    }

    #[test]
    fn words_are_matched_as_words() {
        let one = |words: &[&str]| decide(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert!(matches!(one(&["disk status"]), Decision::Refuse(_)));
        assert!(matches!(
            one(&["disk clean", "--allow-review"]),
            Decision::Refuse(_)
        ));
        assert!(matches!(one(&["disk", "status"]), Decision::Run(..)));
    }

    #[test]
    fn the_table_never_holds_what_is_kept() {
        for t in TABLE {
            let first = t.words.split(' ').next().unwrap();
            for (kept, _) in KEPT {
                assert_ne!(t.words, *kept);
                assert_ne!(first, *kept, "{} sits under a refused word", t.words);
            }
            assert!(
                t.program == D
                    || !["run", "person", "place", "service"]
                        .iter()
                        .any(|k| t.to.starts_with(k)),
                "{}",
                t.words
            );
            // A one-word entry allows everything after it; it must not shadow a pair.
            if !t.words.contains(' ') {
                assert!(
                    !TABLE
                        .iter()
                        .any(|o| o.words.starts_with(&format!("{first} "))),
                    "{first} is both a word and a pair"
                );
            }
        }
    }

    #[test]
    fn the_program_gets_a_clean_environment() {
        let caller = [
            ("PRESSROOM_HOLDER", "agent:a"),
            ("DEVDISK_ROOTS", "/tmp/elsewhere"),
            ("DEVDISK_STATE_DIR", "/tmp/fake"),
            ("HOME", "/tmp/fake-home"),
            ("PATH", "/tmp/planted:/usr/bin"),
            ("COLOPHON_CHECKOUT", "/x/colophon"),
            ("LC_ALL", "C"),
            ("TMPDIR", "/Users/someone/projects"),
            ("AWS_SECRET", "s"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let env = environment(
            caller.into_iter(),
            Path::new("/kit"),
            Some("/real/home".into()),
        );
        let get = |k: &str| {
            env.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_string_lossy().to_string())
        };
        assert_eq!(get("PRESSROOM_HOLDER").as_deref(), Some("agent:a"));
        assert_eq!(get("COLOPHON_CHECKOUT").as_deref(), Some("/x/colophon"));
        assert_eq!(get("LC_ALL").as_deref(), Some("C"));
        assert_eq!(get("HOME").as_deref(), Some("/real/home"));
        assert_eq!(get("PATH"), Some(format!("/kit:{SYSTEM_PATH}")));
        for gone in ["DEVDISK_ROOTS", "DEVDISK_STATE_DIR", "AWS_SECRET", "TMPDIR"] {
            assert_eq!(get(gone), None, "{gone}");
        }
        assert_eq!(env.iter().filter(|(n, _)| n == "HOME").count(), 1);
        assert_eq!(env.iter().filter(|(n, _)| n == "PATH").count(), 1);
    }

    #[test]
    fn home_comes_from_the_user_database() {
        assert!(home().is_some_and(|h| h.to_string_lossy().starts_with('/')));
    }

    #[test]
    fn help_and_allowlist_come_from_the_table() {
        let text = help();
        for t in TABLE {
            assert!(text.contains(&format!("press {}", t.words)), "{}", t.words);
        }
        let json = allowlist(true, Path::new("/opt/x/press"));
        assert!(json.contains("\"Bash(/opt/x/press *)\""));
        assert!(json.contains("\"byPath\":[\"/opt/x/press\"]"));
        assert!(json.contains("\"never\":[\"run\""));
        assert_eq!(quote("a\nb"), "\"a\\u000ab\"");
    }
}
