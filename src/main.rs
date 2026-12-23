//! Pressroom: one gatekeeper per machine. See README.md and contracts/local-v1.md.

mod admit;
mod cap;
mod cleaner;
mod client;
mod daemon;
mod job;
mod json;
mod lane;
mod lease;
mod machine;
mod place;
mod prune;
mod recipe;
mod run_line;

use machine::Layout;
use std::process::exit;

const HELP: &str = "\
pressroom: the gatekeeper for work on this machine

  pressroom daemon [--if-not-running]
      Run the gatekeeper. One per machine, as the user that runs the work. A second one
      refuses and exits 1; with --if-not-running it exits 0 instead (for login agents).

  pressroom run [options] -- COMMAND [ARGS...]
      Wait to be admitted, then run COMMAND within what was granted.
        --threads N        threads the work will use (default 2)
        --memory-gb N      memory it will use (default 2)
        --disk-gb N        disk it will write above the floor (default 0)
        --class CLASS      waiting (someone is waiting on it), gate, or batch (default)
        --lane REPO        give it a cache lane of its own for REPO; sets CARGO_TARGET_DIR.
                           Inside a git repository the lane is that repository's, whatever
                           is given; a cargo command gets it without --lane.
        --toolchain NAME   the lane's toolchain: rust-1.99.1, 1.99.1 and
                           1.99.1-aarch64-apple-darwin are one lane, rust-1.99.1. Default:
                           RUSTUP_TOOLCHAIN, else rust-toolchain(.toml), else rustup's
        --lease PATH       something it depends on that must not be removed; repeatable
        --lease-kind KIND  cache (default), registry, toolchain, worktree, result, scratch, build
        --holder WHO       who is asking (default $PRESSROOM_HOLDER, else user:$USER)
        --label TEXT       what to call it in `status` (default: the command)
        --line KEY --commit SHA   a repository line and commit, supplied together
                           (default: EDITION_RUN_LINE and EDITION_RUN_COMMIT)
        --no-nice          do not lower the priority of batch work
        --device           it runs an emulator or simulator: take the device slot
      The command sees PRESSROOM_THREADS, CARGO_BUILD_JOBS, RUST_TEST_THREADS, MAKEFLAGS.
      It is held to the threads it is given: a command that starts more runs slower.
      Inside a running job (PRESSROOM_JOB is set) it is part of that job and does not wait.

  pressroom stop --line KEY [--commit SHA]   end jobs on a line, optionally at one commit
  pressroom idle [--for WHAT] [--job ID]
      Inside a job: give its threads back now while it waits on something that is not this
      machine (review, instructions, a phone). Until a run inside it takes them back, waiting
      for them to be free, it is charged only what it uses. Default job: PRESSROOM_JOB; not
      from a run inside it. A job quiet for a minute (under half a thread, nothing inside
      it running) gives them back on its own.
  pressroom status [--json]       what is running, what waits and why, what is leased
  pressroom version               this program's version (status --json gives the daemon's)
  pressroom service restart [--wait-minutes N]
      Restart the daemon through the system's service manager (launchd label
      works.luff.pressroom, or the systemd user unit pressroom), once nothing runs; waiting
      work rejoins the new daemon's line in its place.
      Refuses while work runs, unless it ends within N minutes.
  pressroom lanes [--json] [--no-size]   every lane folder, its size and budget, and which look like
      duplicates (pruned whole on need); --no-size skips measuring
  pressroom measure               this machine, measured now, as JSON
  pressroom prune [--lane REPO[/TOOLCHAIN]] [--origin PATH]... [--budget-gb N] [--need-gb N] [--apply] [--json]
      Remove builds a lane no longer needs (rules 32 to 35): those of work trees that are
      gone or given up with --origin; and, over the budget (lane_budget_gb, or --budget-gb),
      older builds, then the builds of the least recently used work trees. Only free slots,
      each held while it is pruned. A dry run, reading only, unless --apply.
      With --need-gb N: prune until N GB come free, lowering every lane's budget in turn
      (10, 5, 2, then 0 GB) once the configured one frees too little; free slots only.

  pressroom lease add [--kind K] [--mode in-use|warm] [--ttl-hours N] [--pid P]
                      [--holder WHO] [--json] PATH...
      Declare something you depend on. Prints the lease id (and expiry with --json).
  pressroom lease release ID
  pressroom leases [--json]       live leases, read from the files (no daemon needed)

  pressroom person hold|give|auto [--minutes N] [--holder WHO]
      The person says: hold (I need the whole machine: nothing new starts), give (take
      it all, I am away: every thread is offered) or auto (back to what is measured).
      hold and give last N minutes (default 60, at most a week).

  pressroom may-delete PATH       exit 0 if a cleanup tool may remove PATH, else 1 and why
  pressroom delete-begin [--ttl-minutes N] [--holder WHO] PATH
      Take a delete lease before removing PATH. Prints its id, or exits 1 and says why.
  pressroom delete-end ID

  pressroom place --repo REPO --kind KIND [options]
      Choose a machine from machines.conf, run a recipe there on a snapshot of this
      folder, and bring its results back. A request names a recipe; it never carries a
      command. contracts/job-v1.md.
        --param NAME=VALUE  a recipe parameter; repeat for each value of a list
        --env NAME=VALUE    passed to the job if the recipe lets it through
        --needs TOOL=VER    only machines that report TOOL at VER (e.g. xcode=27.2)
        --tree HASH         run this tree (default: everything here now, less ignored)
        --source DIR        the git folder to take source from (default .)
        --machine NAME      only this machine
        --results DIR       where results go (default pressroom-results/ID)
        --class CLASS       waiting, gate or batch (default batch)
        --id ID             the job's id (default made up)
        --holder WHO        who is asking
        --dry-run           show the choice and the request; run nothing

  pressroom job probe | run | show ID | fetch ID | ssh
      The machine's half of placed work. `run` reads a request and a git pack on
      standard input. `ssh` is for a forced command in authorized_keys.
  pressroom job recipes             the recipes this machine has, and any it cannot read

Files live in $PRESSROOM_HOME, else ~/.pressroom. Limits are in machine.conf there.

Agents use `press`, which offers only what they may run without asking (no `run`, `person`,
`place` or `service`) plus devdisk's disk and simulator commands; `press help` lists it and `press
allowlist` gives each agent harness its rule. contracts/agent-v1.md.
";

fn usage(why: &str) -> ! {
    eprintln!("pressroom: {why}\n\n{HELP}");
    exit(client::USAGE);
}

/// Options before the positional arguments. Returns `(options, positionals)`.
fn split(args: &[String], flags: &[&str], valued: &[&str]) -> (Vec<(String, String)>, Vec<String>) {
    let mut options = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            i += 1;
            break;
        }
        if flags.contains(&arg) {
            options.push((arg.to_string(), String::new()));
            i += 1;
        } else if valued.contains(&arg) {
            let Some(value) = args.get(i + 1) else {
                usage(&format!("{arg} needs a value"))
            };
            options.push((arg.to_string(), value.clone()));
            i += 2;
        } else if arg.starts_with("--") {
            usage(&format!("unknown option {arg}"));
        } else {
            break;
        }
    }
    (options, args[i..].to_vec())
}

fn number(name: &str, value: &str) -> f64 {
    match value.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => n,
        _ => usage(&format!("{name} needs a number, not {value:?}")),
    }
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
    let layout = Layout {
        home: machine::home(),
    };
    let Some(command) = args.first() else {
        usage("no command")
    };
    let rest = &args[1..];
    let code = match command.as_str() {
        "daemon" => {
            let (options, _) = split(rest, &["--if-not-running"], &[]);
            match daemon::serve(layout.home) {
                Ok(()) => 0,
                // Started at login beside a daemon that already runs: nothing to do, and
                // nothing for launchd to restart.
                Err(daemon::ServeError::AlreadyRunning(why)) if !options.is_empty() => {
                    eprintln!("pressroom: {why}; leaving it be");
                    0
                }
                Err(daemon::ServeError::AlreadyRunning(why) | daemon::ServeError::Failed(why)) => {
                    eprintln!("pressroom: {why}");
                    1
                }
            }
        }
        "run" => {
            let valued = [
                "--threads",
                "--memory-gb",
                "--disk-gb",
                "--class",
                "--lane",
                "--toolchain",
                "--lease",
                "--lease-kind",
                "--holder",
                "--label",
                "--line",
                "--commit",
            ];
            let (options, command) = split(rest, &["--no-nice", "--device"], &valued);
            if command.is_empty() {
                usage("run needs a command after --");
            }
            let mut a = client::RunArgs {
                threads: 2,
                memory_gb: 2.0,
                disk_gb: 0.0,
                class: "batch".into(),
                lane: None,
                toolchain: None,
                leases: Vec::new(),
                lease_kind: "cache".into(),
                holder: client::default_holder(),
                label: None,
                nice: true,
                device: false,
                revision: None,
                command,
            };
            let (mut line, mut commit) = (None, None);
            for (name, value) in options {
                match name.as_str() {
                    "--threads" => a.threads = (number(&name, &value) as u32).max(1),
                    "--memory-gb" => a.memory_gb = number(&name, &value),
                    "--disk-gb" => a.disk_gb = number(&name, &value),
                    "--class" => a.class = value,
                    "--lane" => a.lane = Some(value),
                    "--toolchain" => a.toolchain = Some(value),
                    "--lease" => a.leases.push(value),
                    "--lease-kind" => a.lease_kind = value,
                    "--holder" => a.holder = value,
                    "--label" => a.label = Some(value),
                    "--line" => line = Some(value),
                    "--commit" => commit = Some(value),
                    "--device" => a.device = true,
                    _ => a.nice = false,
                }
            }
            if !["waiting", "gate", "batch"].contains(&a.class.as_str()) {
                usage("--class is waiting, gate or batch");
            }
            if ![
                "cache",
                "registry",
                "toolchain",
                "worktree",
                "result",
                "scratch",
                "build",
            ]
            .contains(&a.lease_kind.as_str())
            {
                usage("--lease-kind is cache, registry, toolchain, worktree, result, scratch or build");
            }
            if line.is_none() && commit.is_none() {
                let from_env = |name| match std::env::var(name) {
                    Ok(value) => Some(value),
                    Err(std::env::VarError::NotPresent) => None,
                    Err(_) => usage(&format!("{name} must be UTF-8")),
                };
                line = from_env("EDITION_RUN_LINE");
                commit = from_env("EDITION_RUN_COMMIT");
            }
            a.revision = run_line::Revision::parse(line, commit).unwrap_or_else(|why| usage(&why));
            client::run(&layout, a)
        }
        "stop" => {
            let (options, extra) = split(rest, &[], &["--line", "--commit"]);
            if !extra.is_empty() {
                usage("stop takes --line KEY [--commit SHA]");
            }
            let (mut line, mut commit) = (None, None);
            for (name, value) in options {
                match name.as_str() {
                    "--line" => line = Some(value),
                    "--commit" => commit = Some(value),
                    _ => unreachable!(),
                }
            }
            let line = line.unwrap_or_else(|| usage("stop needs --line KEY"));
            run_line::validate_line(&line).unwrap_or_else(|why| usage(why));
            if let Some(commit) = &commit {
                run_line::validate_commit(commit).unwrap_or_else(|why| usage(why));
            }
            client::stop(&layout, &line, commit.as_deref())
        }
        "idle" => {
            let (options, extra) = split(rest, &[], &["--for", "--job"]);
            if !extra.is_empty() {
                usage("idle takes [--for WHAT] [--job ID]");
            }
            let mut why = "waiting".to_string();
            let mut job = std::env::var("PRESSROOM_JOB").unwrap_or_default();
            for (name, value) in options {
                match name.as_str() {
                    "--for" => why = value,
                    "--job" => job = value,
                    _ => unreachable!(),
                }
            }
            if job.is_empty() {
                usage("idle runs inside a job (PRESSROOM_JOB), or names one with --job");
            }
            client::idle(&layout, &job, &why)
        }
        "status" => {
            let (options, _) = split(rest, &["--json"], &[]);
            client::status(&layout, !options.is_empty())
        }
        "lanes" => {
            let (options, _) = split(rest, &["--json", "--no-size"], &[]);
            let has = |flag: &str| options.iter().any(|(name, _)| name == flag);
            client::lanes(&layout, has("--json"), !has("--no-size"))
        }
        "measure" => client::measure(&layout),
        "leases" => {
            let (options, _) = split(rest, &["--json"], &[]);
            client::leases(&layout, !options.is_empty())
        }
        "lease" => match rest.first().map(String::as_str) {
            Some("add") => {
                let valued = ["--kind", "--mode", "--ttl-hours", "--pid", "--holder"];
                let (options, paths) = split(&rest[1..], &["--json"], &valued);
                if paths.is_empty() {
                    usage("lease add needs at least one path");
                }
                let (mut kind, mut mode, mut ttl, mut pid, mut holder) = (
                    "cache".to_string(),
                    "in-use".to_string(),
                    24.0,
                    None,
                    client::default_holder(),
                );
                let mut as_json = false;
                for (name, value) in options {
                    match name.as_str() {
                        "--json" => as_json = true,
                        "--kind" => kind = value,
                        "--mode" => mode = value,
                        "--ttl-hours" => ttl = number(&name, &value),
                        "--pid" => pid = Some(number(&name, &value) as u32),
                        _ => holder = value,
                    }
                }
                client::lease_add(&layout, &holder, &kind, &mode, ttl, pid, &paths, as_json)
            }
            Some("release") => match rest.get(1) {
                Some(id) => client::release(&layout, "release", id),
                None => usage("lease release needs an id"),
            },
            _ => usage("lease add or lease release"),
        },
        "person" => {
            let Some(mode) = rest.first() else {
                usage("person needs hold, give or auto")
            };
            let (options, extra) = split(&rest[1..], &[], &["--minutes", "--holder"]);
            if !extra.is_empty() {
                usage("person takes hold, give or auto, then options");
            }
            if !["hold", "give", "auto"].contains(&mode.as_str()) {
                usage("person needs hold, give or auto");
            }
            let (mut minutes, mut holder) = (60.0, client::default_holder());
            for (name, value) in options {
                match name.as_str() {
                    "--minutes" => minutes = number(&name, &value),
                    _ => holder = value,
                }
            }
            client::person_says(&layout, &holder, mode, minutes)
        }
        "may-delete" => match rest.first() {
            Some(path) => client::may_delete(&layout, path),
            None => usage("may-delete needs a path"),
        },
        "delete-begin" => {
            let (options, paths) = split(rest, &[], &["--ttl-minutes", "--holder"]);
            let [path] = paths.as_slice() else {
                usage("delete-begin needs one path")
            };
            let (mut ttl, mut holder) = (10.0, client::default_holder());
            for (name, value) in options {
                match name.as_str() {
                    "--ttl-minutes" => ttl = number(&name, &value),
                    _ => holder = value,
                }
            }
            client::delete_begin(&layout, &holder, ttl, path)
        }
        "prune" => {
            let (options, extra) = split(
                rest,
                &["--apply", "--json"],
                &["--lane", "--origin", "--budget-gb", "--need-gb", "--holder"],
            );
            if !extra.is_empty() {
                usage("prune takes only options");
            }
            let (mut only, mut origins, mut budget, mut apply, mut as_json) =
                (None, Vec::new(), None, false, false);
            let mut need = None;
            let mut holder = client::default_holder();
            for (name, value) in options {
                match name.as_str() {
                    "--apply" => apply = true,
                    "--json" => as_json = true,
                    "--lane" => only = Some(value),
                    "--origin" => origins.push(lease::normalise(
                        std::path::Path::new(&value),
                        &std::env::current_dir().unwrap_or_else(|_| "/".into()),
                    )),
                    "--budget-gb" => budget = Some(number(&name, &value)),
                    "--need-gb" => need = Some(number(&name, &value)),
                    _ => holder = value,
                }
            }
            client::prune(
                &layout,
                client::Prune { only: only.as_deref(), apply, as_json, holder: &holder, inside: false, need: None },
                &origins,
                budget,
                need,
            )
        }
        "delete-end" => match rest.first() {
            Some(id) => client::release(&layout, "delete-end", id),
            None => usage("delete-end needs an id"),
        },
        "place" => {
            let valued = [
                "--repo",
                "--kind",
                "--param",
                "--env",
                "--needs",
                "--tree",
                "--source",
                "--machine",
                "--results",
                "--class",
                "--id",
                "--holder",
            ];
            let (options, extra) = split(rest, &["--dry-run"], &valued);
            if !extra.is_empty() {
                usage("place takes options only; a request never carries a command");
            }
            let mut a = place::PlaceArgs {
                repo: String::new(),
                kind: String::new(),
                tree: None,
                source: ".".into(),
                params: Vec::new(),
                env: Vec::new(),
                needs: Vec::new(),
                class: "batch".into(),
                holder: client::default_holder(),
                machine: None,
                results: None,
                id: None,
                dry_run: false,
            };
            let pair = |name: &str, value: &str| -> (String, String) {
                match value.split_once('=') {
                    Some((k, v)) if !k.is_empty() => (k.to_string(), v.to_string()),
                    _ => usage(&format!("{name} needs NAME=VALUE, not {value:?}")),
                }
            };
            for (name, value) in options {
                match name.as_str() {
                    "--repo" => a.repo = value,
                    "--kind" => a.kind = value,
                    "--param" => a.params.push(pair(&name, &value)),
                    "--env" => a.env.push(pair(&name, &value)),
                    "--needs" => a.needs.push(pair(&name, &value)),
                    "--tree" => a.tree = Some(value),
                    "--source" => a.source = value.into(),
                    "--machine" => a.machine = Some(value),
                    "--results" => a.results = Some(value.into()),
                    "--class" => a.class = value,
                    "--id" => a.id = Some(value),
                    "--holder" => a.holder = value,
                    _ => a.dry_run = true,
                }
            }
            // The id names a folder here and travels to other machines: check it before both.
            if let Some(id) = &a.id {
                if !recipe::valid_id(id) {
                    usage("--id is letters, digits, - and _, at most 100");
                }
            }
            if a.repo.is_empty() || a.kind.is_empty() {
                usage("place needs --repo and --kind");
            }
            if !["waiting", "gate", "batch"].contains(&a.class.as_str()) {
                usage("--class is waiting, gate or batch");
            }
            place::place(&layout, a)
        }
        "job" => match (rest.first().map(String::as_str), rest.get(1)) {
            (Some("probe"), None) => job::probe(&layout),
            (Some("run"), None) => job::run(&layout),
            (Some("exec"), Some(id)) => job::exec(&layout, id),
            (Some("show"), Some(id)) => job::show(&layout, id),
            (Some("fetch"), Some(id)) => job::fetch(&layout, id),
            (Some("ssh"), None) => job::ssh(&layout),
            (Some("recipes"), None) => job::recipes(&layout),
            _ => usage("job probe | run | show ID | fetch ID | ssh | recipes"),
        },
        "version" | "--version" => {
            println!("pressroom {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "service" => match rest.first().map(String::as_str) {
            Some("restart") => {
                let (options, extra) = split(&rest[1..], &[], &["--wait-minutes"]);
                if !extra.is_empty() {
                    usage("service restart takes only --wait-minutes");
                }
                let mut wait = 0.0;
                for (name, value) in options {
                    wait = number(&name, &value);
                }
                client::service_restart(&layout, wait)
            }
            _ => usage("service restart [--wait-minutes N]"),
        },
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            0
        }
        other => usage(&format!("unknown command {other}")),
    };
    exit(code);
}
