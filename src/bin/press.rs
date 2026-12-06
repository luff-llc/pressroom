//! press: what an agent may run on this machine without asking anyone. The table below is
//! the allowlist; a harness allows `press` whole. contracts/agent-v1.md.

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

/// The allowlist (rules A6 to A9). Change contracts/agent-v1.md first.
const TABLE: &[Entry] = &[
    e(
        "status",
        P,
        "status",
        "what runs, what waits and why, what is leased",
    ),
    e("version", P, "version", "pressroom's version"),
    e("lanes", P, "lanes", "build lanes, their sizes and budgets"),
    e("measure", P, "measure", "this machine, measured now"),
    e("leases", P, "leases", "live leases"),
    e(
        "lease add",
        P,
        "lease add",
        "declare something you depend on",
    ),
    e("lease release", P, "lease release", "give a lease up"),
    e(
        "may-delete",
        P,
        "may-delete",
        "may a cleanup tool remove this path?",
    ),
    e(
        "delete-begin",
        P,
        "delete-begin",
        "take a delete lease before removing a path",
    ),
    e("delete-end", P, "delete-end", "end a delete lease"),
    e(
        "prune",
        P,
        "prune",
        "remove builds a lane no longer needs (dry run unless --apply)",
    ),
    e(
        "place",
        P,
        "place",
        "run an owner's recipe on a chosen machine",
    ),
    e(
        "job probe",
        P,
        "job probe",
        "what this machine offers placed work",
    ),
    e("job show", P, "job show", "a placed job's state"),
    e("job fetch", P, "job fetch", "a placed job's results"),
    e(
        "job recipes",
        P,
        "job recipes",
        "the recipes this machine has",
    ),
    e(
        "service restart",
        P,
        "service restart",
        "restart the daemon once the machine is idle",
    ),
    e("daemon", P, "daemon", "run the gatekeeper"),
    e(
        "do",
        P,
        "place --here --kind",
        "run this repository's recipe KIND here",
    ),
    e(
        "disk status",
        D,
        "status",
        "free space and pressure; --need SIZE: is there room?",
    ),
    e(
        "disk scan",
        D,
        "scan",
        "what is using space, by category and tier",
    ),
    e(
        "disk where",
        D,
        "where",
        "size tree of a folder; --growth: what grew",
    ),
    e("disk hidden", D, "hidden", "space no scan can see"),
    e(
        "disk guide",
        D,
        "guide",
        "disk and simulator conventions for agents",
    ),
    e(
        "disk clean",
        D,
        "clean",
        "remove findings (dry run unless --apply)",
    ),
    e("disk claim", D, "claim", "mark what this session created"),
    e("disk claims", D, "claims", "what is claimed"),
    e("disk release", D, "release", "give up claimed paths now"),
    e(
        "disk finish",
        D,
        "finish",
        "remove what this session claimed (dry run unless --apply)",
    ),
    e("disk version", D, "version", "devdisk's version"),
    e("sim status", D, "sim status", "the shared simulator pool"),
    e("sim acquire", D, "sim acquire", "lease a pool simulator"),
    e("sim renew", D, "sim renew", "extend simulator leases"),
    e("sim release", D, "sim release", "end a simulator lease"),
    e(
        "sim reap",
        D,
        "sim reap",
        "free idle simulators (dry run unless --apply)",
    ),
];

/// Never in the table, and why (rule A11). Named so a refusal says what to do instead.
const KEPT: &[(&str, &str)] = &[
    ("run", "`pressroom run` runs any command, so it is not on the allowlist. Ask for it, or have the machine's owner add a recipe and use `press do KIND`"),
    ("person", "`pressroom person` is the person's own say over their machine"),
    ("job run", "the machine-to-machine half of placed work is not for agents; use `press place` or `press do`"),
    ("job exec", "the machine-to-machine half of placed work is not for agents; use `press place` or `press do`"),
    ("job ssh", "the machine-to-machine half of placed work is not for agents; use `press place` or `press do`"),
];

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
    let one = TABLE.iter().find(|t| t.words == first);
    let two = pair
        .as_deref()
        .and_then(|p| TABLE.iter().find(|t| t.words == p));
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
    if entry.words == "do" {
        match rest.first() {
            Some(kind) if !kind.starts_with('-') => {}
            _ => {
                return Decision::Refuse(
                    "press do needs a recipe kind first: press do KIND [--param NAME=VALUE]..."
                        .into(),
                )
            }
        }
    }
    if (entry.words == "place" || entry.words == "do") && rest.iter().any(|a| a == "--results") {
        return Decision::Refuse(
            "`--results` is not on the allowlist: results come back to pressroom-results/ID in this folder".into(),
        );
    }
    if entry.words == "disk clean" {
        if let Some(why) = review_clean(rest) {
            return Decision::Refuse(why);
        }
    }
    let mut out: Vec<String> = entry.to.split(' ').map(String::from).collect();
    out.extend(rest.iter().cloned());
    Decision::Run(entry.program, out)
}

/// Rule A8: review-tier findings only one named path at a time.
fn review_clean(args: &[String]) -> Option<String> {
    if !args.iter().any(|a| a == "--allow-review") {
        return None;
    }
    let broad = ["--all-safe", "--category", "--need"];
    if let Some(b) = args.iter().find(|a| broad.contains(&a.as_str())) {
        return Some(format!(
            "`press disk clean --allow-review` with {b} is refused: review findings need a decision. \
             Name each one you made in this task with --path, or ask the person"
        ));
    }
    if !args.iter().any(|a| a == "--path") {
        return Some("`press disk clean --allow-review` needs --path for each finding".into());
    }
    None
}

fn help() -> String {
    let mut out = String::from(HELP_HEAD);
    for t in TABLE {
        let words = if t.words == "do" { "do KIND" } else { t.words };
        out.push_str(&format!("  press {words:<18} {}\n", t.what));
    }
    out.push_str("\n  press allowlist [--json]   the rule each agent harness needs to allow press\n\nNever here: ");
    let kept: Vec<String> = KEPT.iter().map(|(w, _)| format!("press {w}")).collect();
    out.push_str(&kept.join(", "));
    out.push_str(", and anything that pushes, merges, closes, publishes or deploys.\n");
    out
}

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn allowlist(json: bool, me: &Path) -> String {
    let path = me.display().to_string();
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
        let kept: Vec<String> = KEPT.iter().map(|(w, _)| quote(w)).collect();
        return format!(
            "{{\"version\":\"press.allowlist/1\",\"press\":{},\
             \"claudeCode\":[\"Bash(press)\",\"Bash(press *)\"],\
             \"codex\":[\"prefix_rule(pattern=[\\\"press\\\"], decision=\\\"allow\\\")\"],\
             \"byPath\":[{}],\"verbs\":[{}],\"never\":[{}]}}\n",
            quote(&path),
            quote(&path),
            verbs.join(","),
            kept.join(",")
        );
    }
    format!(
        "Allow press, and only press, for this machine's tools:\n\n\
         Claude Code   permissions.allow: \"Bash(press)\", \"Bash(press *)\"\n\
         Codex         prefix_rule(pattern=[\"press\"], decision=\"allow\")\n\
         By path       {path}   (OpenClaw exec approvals, Antigravity, others that allow a program)\n\n\
         Do not allow `pressroom` or `devdisk` themselves: `pressroom run` runs any command.\n"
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (me, dir) = match own_folder() {
        Ok(found) => found,
        Err(why) => {
            eprintln!("press: {why}");
            exit(UNAVAILABLE);
        }
    };
    match decide(&args) {
        Decision::Help => print!("{}", help()),
        Decision::Allowlist { json } => print!("{}", allowlist(json, &me)),
        Decision::Refuse(why) => {
            eprintln!("press: {why}");
            exit(USAGE);
        }
        Decision::Run(program, argv) => {
            let file = dir.join(program.file());
            if !file.is_file() {
                eprintln!(
                    "press: no {} beside press (looked for {}); install the Pressroom release, which carries both",
                    program.file(),
                    file.display()
                );
                exit(UNAVAILABLE);
            }
            let mut command = Command::new(&file);
            command.args(&argv);
            if program == Program::Devdisk {
                // Rule A13: devdisk finds the pressroom that shipped with it.
                let path = std::env::var_os("PATH").unwrap_or_default();
                let mut parts = vec![dir.clone()];
                parts.extend(std::env::split_paths(&path));
                if let Ok(joined) = std::env::join_paths(parts) {
                    command.env("PATH", joined);
                }
            }
            let error = command.exec();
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
        assert_eq!(
            runs("lease add --kind build /x"),
            (P, "lease add --kind build /x".into())
        );
        assert_eq!(runs("prune --apply"), (P, "prune --apply".into()));
        assert_eq!(
            runs("place --repo r --kind k"),
            (P, "place --repo r --kind k".into())
        );
        assert_eq!(runs("job recipes"), (P, "job recipes".into()));
        assert_eq!(
            runs("service restart --wait-minutes 5"),
            (P, "service restart --wait-minutes 5".into())
        );
    }

    #[test]
    fn maps_disk_and_sim_onto_devdisk() {
        assert_eq!(
            runs("disk clean --need 4G --apply --json"),
            (D, "clean --need 4G --apply --json".into())
        );
        assert_eq!(
            runs("disk status --need 4G"),
            (D, "status --need 4G".into())
        );
        assert_eq!(
            runs("sim acquire --owner s --boot"),
            (D, "sim acquire --owner s --boot".into())
        );
        assert_eq!(
            runs("disk finish --all --apply"),
            (D, "finish --all --apply".into())
        );
    }

    #[test]
    fn do_is_a_local_placement() {
        assert_eq!(
            runs("do test --param suite=unit"),
            (P, "place --here --kind test --param suite=unit".into())
        );
        assert!(refused("do"));
        assert!(refused("do --kind test"));
        assert!(refused("do test --results /home/someone/.codex/rules"));
        assert!(refused("place --repo r --kind k --results /etc"));
    }

    #[test]
    fn refuses_what_runs_anything_or_belongs_to_the_person() {
        for line in [
            "run -- rm -rf /",
            "run --threads 2 -- cargo test",
            "person hold",
            "job run",
            "job exec abc",
            "job ssh",
            "sim",
            "disk",
            "disk rm /",
            "lease",
            "service stop",
            "push",
            "devdisk clean",
        ] {
            assert!(refused(line), "{line} should be refused");
        }
    }

    #[test]
    fn review_findings_only_by_named_path() {
        assert_eq!(
            runs("disk clean --path /tmp/x --allow-review --apply"),
            (D, "clean --path /tmp/x --allow-review --apply".into())
        );
        assert!(refused("disk clean --all-safe --allow-review --apply"));
        assert!(refused("disk clean --category tmp --allow-review"));
        assert!(refused("disk clean --need 4G --allow-review --apply"));
        assert!(refused("disk clean --path /tmp/x --need 4G --allow-review"));
        assert!(refused("disk clean --allow-review --apply"));
        assert_eq!(
            runs("disk clean --all-safe --apply"),
            (D, "clean --all-safe --apply".into())
        );
    }

    #[test]
    fn the_table_never_holds_what_is_kept() {
        for t in TABLE {
            for (kept, _) in KEPT {
                assert_ne!(t.words, *kept);
                assert!(
                    !t.to.starts_with("run") && !t.to.starts_with("person"),
                    "{}",
                    t.words
                );
            }
            let first = t.words.split(' ').next().unwrap();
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
    fn help_and_allowlist_come_from_the_table() {
        let text = help();
        for t in TABLE {
            assert!(
                text.contains(&format!("press {}", t.words.replace("do", "do KIND")))
                    || t.words == "do"
            );
        }
        let json = allowlist(true, Path::new("/opt/x/press"));
        assert!(json.contains("\"Bash(press *)\""));
        assert!(json.contains("\"byPath\":[\"/opt/x/press\"]"));
        assert!(json.contains("\"never\":[\"run\""));
    }
}
