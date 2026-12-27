//! The commands people, agents and cleanup tools run. Each talks to the daemon on this
//! machine. Lease listing and `may-delete` read lease files, and manual leases fall
//! back to the same files when the daemon is away.

use crate::admit::GB;
use crate::cap::{self, Means, Notice, Watch};
use crate::json::{self, n, n64, obj, s, strs, Value};
use crate::lane;
use crate::lease::{self, DeleteRules, Store, Verdict};
use crate::machine::{self, now, Layout};
use crate::prune;
use crate::run_line::{Revision, STOPPED};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Exit codes, from sysexits: the daemon could not be reached or refused.
pub const UNAVAILABLE: i32 = 69;
/// The machine failed the job, not the code: try again.
pub const TEMPFAIL: i32 = 75;
pub const USAGE: i32 = 64;

fn connect(layout: &Layout) -> Result<UnixStream, String> {
    // A busy daemon can turn a connection away for a moment. Only a socket that is
    // missing, or still refuses after a few tries, means there is no daemon.
    let mut tries = 0;
    loop {
        match UnixStream::connect(layout.socket()) {
            Ok(stream) => return Ok(stream),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50 * tries));
            }
            Err(_) => {
                return Err(format!(
                    "no pressroom daemon on this machine (looked for {}). Start one with: pressroom daemon",
                    layout.socket().display()
                ))
            }
        }
    }
}

/// How long waiting work goes on looking for a daemon that went away.
const REJOIN_FOR: std::time::Duration = std::time::Duration::from_secs(120);

/// Connect and send a `run` request; the replies are read from the second half.
fn join(layout: &Layout, line: &str) -> Result<(UnixStream, BufReader<UnixStream>), String> {
    let mut stream = connect(layout)?;
    stream
        .write_all(line.as_bytes())
        .map_err(|_| "the daemon closed the connection".to_string())?;
    let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    Ok((stream, reader))
}

pub fn ask(layout: &Layout, request: &Value) -> Result<Value, String> {
    ask_connected(connect(layout)?, request)
}

fn ask_connected(mut stream: UnixStream, request: &Value) -> Result<Value, String> {
    let mut line = json::write(request);
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|e| e.to_string())?;
    let reply = json::parse(reply.trim()).map_err(|e| format!("bad reply from the daemon: {e}"))?;
    if reply.get("ok") == Some(&Value::Bool(false)) {
        return Err(reply.str("reason").unwrap_or("refused").to_string());
    }
    Ok(reply)
}

pub fn default_holder() -> String {
    std::env::var("PRESSROOM_HOLDER")
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| {
            format!(
                "user:{}",
                std::env::var("USER").unwrap_or_else(|_| "unknown".into())
            )
        })
}

fn absolute(path: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    lease::normalise(Path::new(path), &cwd)
        .to_string_lossy()
        .to_string()
}

pub struct RunArgs {
    pub threads: u32,
    pub memory_gb: f64,
    /// None when the caller did not say (rule 37).
    pub disk_gb: Option<f64>,
    pub class: String,
    pub lane: Option<String>,
    /// As given; None to tell it from where the work runs (rule 29).
    pub toolchain: Option<String>,
    pub leases: Vec<String>,
    pub lease_kind: String,
    pub holder: String,
    pub label: Option<String>,
    pub nice: bool,
    /// It runs an emulator or simulator (rule 27).
    pub device: bool,
    pub revision: Option<Revision>,
    pub command: Vec<String>,
}

/// Ask to run a command, wait to be admitted, run it within what was granted, and
/// report how it ended. Returns the exit code for this process.
pub fn run(layout: &Layout, args: RunArgs) -> i32 {
    let label = args.label.clone().unwrap_or_else(|| {
        // A script given on the command line may run over several lines.
        let mut text: String = args
            .command
            .join(" ")
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if text.trim().is_empty() {
            text = "work".into();
        }
        text.truncate(text.char_indices().nth(160).map_or(text.len(), |(i, _)| i));
        text
    });
    let leases: Vec<String> = args.leases.iter().map(|p| absolute(p)).collect();
    let mut request = vec![
        ("op", s("run")),
        ("holder", s(&args.holder)),
        ("label", s(label)),
        ("class", s(&args.class)),
        ("threads", n(args.threads)),
        ("memoryGb", n(args.memory_gb)),
        ("pid", n(std::process::id())),
        ("leases", strs(&leases)),
        ("leaseKind", s(&args.lease_kind)),
    ];
    if let Some(gb) = args.disk_gb {
        request.push(("diskGb", n(gb)));
    }
    // The lane follows the repository and its toolchain, not how they were spelled
    // (rules 29 and 30).
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let choice = lane::choose(lane::Ask {
        lane: args.lane.as_deref(),
        toolchain: args.toolchain.as_deref(),
        command: &args.command,
        cwd: &cwd,
        rustup_env: std::env::var("RUSTUP_TOOLCHAIN").ok(),
        target_set: std::env::var_os("CARGO_TARGET_DIR").is_some_and(|v| !v.is_empty()),
        lanes: Some(&layout.lanes()),
    });
    if let Some(choice) = &choice {
        if let Some(note) = &choice.note {
            eprintln!("pressroom: {note}");
        }
        // The work tree it builds from, so the daemon can trim the slot while it runs
        // without touching that tree's builds (rule 42).
        let tree = lease::normalise(&lane::work_tree(&cwd), Path::new("/"));
        request.push((
            "lane",
            obj(vec![
                ("repo", s(&choice.repo)),
                ("toolchain", s(&choice.toolchain)),
                ("tree", s(tree.to_string_lossy())),
            ]),
        ));
    }
    if args.device {
        request.push(("device", Value::Bool(true)));
    }
    if let Some(revision) = &args.revision {
        request.push(("line", s(&revision.line)));
        request.push(("commit", s(&revision.commit)));
    }
    // Started inside a running job: part of it (rule 26). Only where that job's `run`
    // saw a daemon that knows rule 26 (it then sets PRESSROOM_JOB_PID): an older daemon
    // would queue this behind the job it is part of.
    let outer_run: Option<u32> = std::env::var("PRESSROOM_JOB_PID")
        .ok()
        .and_then(|p| p.parse().ok())
        .filter(|&p| p > 1);
    if let (Ok(outer), Some(_)) = (std::env::var("PRESSROOM_JOB"), outer_run) {
        if !outer.is_empty() && outer.len() <= 64 {
            request.push(("within", s(outer)));
        }
    }
    let mut line = json::write(&obj(request));
    line.push('\n');
    let (mut stream, mut reader) = match join(layout, &line) {
        Ok(joined) => joined,
        Err(why) => {
            eprintln!("pressroom: {why}");
            return UNAVAILABLE;
        }
    };

    let mut last_reason = String::new();
    // When a daemon was last lost without any answer since.
    let mut unanswered_since: Option<std::time::Instant> = None;
    let admitted = loop {
        let mut reply = String::new();
        match reader.read_line(&mut reply) {
            Ok(0) | Err(_) => {
                // The daemon stopped, most often to be replaced by a newer one. Work that
                // was only waiting has lost nothing: join the new daemon's line (rule 22).
                //
                // The two minutes run from when a daemon last answered, not from each lost
                // connection: one that accepts and hangs up, over and over, is no daemon.
                eprintln!("pressroom: the daemon went away while this was waiting; rejoining");
                let until =
                    *unanswered_since.get_or_insert_with(std::time::Instant::now) + REJOIN_FOR;
                let rejoined = loop {
                    if std::time::Instant::now() >= until {
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if let Ok(joined) = join(layout, &line) {
                        break Some(joined);
                    }
                };
                let Some(joined) = rejoined else {
                    eprintln!(
                        "pressroom: no daemon answered within {} seconds",
                        REJOIN_FOR.as_secs()
                    );
                    return UNAVAILABLE;
                };
                (stream, reader) = joined;
                last_reason.clear();
                continue;
            }
            Ok(_) => unanswered_since = None,
        }
        let Ok(reply) = json::parse(reply.trim()) else {
            eprintln!("pressroom: bad reply from the daemon");
            return UNAVAILABLE;
        };
        match reply.str("state") {
            Some("admitted") => break reply,
            Some("waiting") => {
                let reason = reply.str("reason").unwrap_or("").to_string();
                if reason != last_reason {
                    eprintln!("pressroom: waiting: {reason}");
                    last_reason = reason;
                }
            }
            _ => {
                eprintln!(
                    "pressroom: refused: {}",
                    reply.str("reason").unwrap_or("no reason given")
                );
                return if reply.u64("exit") == Some(STOPPED as u64) { STOPPED } else { UNAVAILABLE };
            }
        }
    };

    let (tell_stop, stop) = mpsc::channel();
    if let Some(revision) = &args.revision {
        if admitted.str("line") != Some(&revision.line) || admitted.str("commit") != Some(&revision.commit) {
            eprintln!("pressroom: the daemon did not confirm this line and commit; update it before running");
            return finish_job(&mut stream, UNAVAILABLE, &[], 0.0, None);
        }
        std::thread::spawn(move || {
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                if let Ok(reply) = json::parse(line.trim()) {
                    if let (Some("stopped"), Some(reason)) = (reply.str("state"), reply.str("reason")) {
                        let _ = tell_stop.send(reason.to_string());
                    }
                }
            }
        });
    }

    let threads = admitted.u64("threads").unwrap_or(1).to_string();
    let job = admitted.str("job").unwrap_or("").to_string();
    let lane = admitted.str("lanePath").map(str::to_string);
    if threads != args.threads.to_string() {
        eprintln!(
            "pressroom: admitted on {threads} threads (asked for {})",
            args.threads
        );
    }

    // Inside another job (rule 26): that job's hold holds this one too, until it ends.
    let inside = admitted.str("within").is_some();
    // A daemon that knows rules 23 to 28 says how it holds work.
    let knows_rule_26 = admitted.str("cap").is_some();
    let granted: u32 = threads.parse().unwrap_or(1);
    let cap_memory = admitted
        .num("capMemoryGb")
        .filter(|g| g.is_finite() && *g > 0.0)
        .map(|g| (g * GB as f64) as u64);
    let means = match admitted.str("cap") {
        _ if inside => Means::Within,
        Some("measure") => Means::Measure,
        Some("stop") => Means::Stop,
        // `hold`, and a daemon too old to say: the best means here.
        _ if cap::scope_works() => Means::Scope(std::path::PathBuf::new()),
        _ => Means::Stop,
    };

    let mut argv: Vec<String> = Vec::new();
    if args.nice && args.class == "batch" {
        argv.extend(["nice", "-n", "10"].map(String::from));
    }
    argv.extend(args.command.iter().cloned());
    let unit = cap::scope_unit(&job);
    let mut bus_env = None;
    if let Means::Scope(_) = means {
        // A program that cannot be found gives 127, not systemd-run's own failure.
        if cap::find_program(&args.command[0]).is_none() {
            eprintln!("pressroom: cannot start {}: not found", args.command[0]);
            return finish_job(&mut stream, 127, &[], 0.0, None);
        }
        let mut scoped: Vec<String> = [
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            // Otherwise systemd-run reads `$NAME` and `$$` in the command's own arguments.
            "--expand-environment=no",
        ]
        .map(String::from)
        .to_vec();
        scoped.push(format!("--unit={unit}"));
        scoped.extend(["-p".into(), format!("CPUQuota={}%", granted * 100)]);
        if let Some(bytes) = cap_memory {
            scoped.extend(["-p".into(), format!("MemoryMax={bytes}")]);
        }
        scoped.push("--".into());
        scoped.extend(argv);
        argv = scoped;
        bus_env = cap::user_bus_env();
    }

    // Rules 32 and 35: say which work tree used the slot, and keep the lane in budget
    // before the build adds to it. The job holds the slot, so nothing else is in it.
    let budget = admitted
        .num("laneBudgetGb")
        .filter(|g| g.is_finite() && *g > 0.0)
        .map(|g| (g * GB as f64) as u64);
    let tree = lease::normalise(&lane::work_tree(&cwd), Path::new("/"));
    if let Some(slot) = lane.as_deref().map(Path::new) {
        prune::record_use(slot, &tree, now());
        if let Some(budget) = budget {
            if let Some(line) = prune_for_job(slot, budget, &tree) {
                eprintln!("pressroom: {line}");
            }
        }
    }

    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some((k, v)) = bus_env {
        command.env(k, v);
    }
    // Its own process group, so all of it can be held, and passed a signal, at once.
    command.process_group(0);
    if knows_rule_26 {
        command.env("PRESSROOM_JOB_PID", std::process::id().to_string());
    } else {
        command.env_remove("PRESSROOM_JOB_PID");
    }
    command
        .env("PRESSROOM_JOB", &job)
        .env("PRESSROOM_THREADS", &threads)
        // The job counts the common build tools read. Xcode takes `-jobs` as an
        // argument: pass `-jobs "$PRESSROOM_THREADS"`.
        .env("CARGO_BUILD_JOBS", &threads)
        .env("RUST_TEST_THREADS", &threads)
        .env("MAKEFLAGS", format!("-j{threads}"))
        .env("CMAKE_BUILD_PARALLEL_LEVEL", &threads);
    if let Some(lane) = &lane {
        command
            .env("PRESSROOM_LANE", lane)
            .env("CARGO_TARGET_DIR", Path::new(lane).join("target"));
    }
    // Only what was there when the job started can have been removed under it.
    let present: Vec<&String> = leases.iter().filter(|p| Path::new(p).exists()).collect();
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(1)));
    if let Ok(reason) = stop.try_recv() {
        eprintln!("pressroom: {reason}");
        return finish_job(&mut stream, STOPPED, &[], 0.0, None);
    }
    let mut stop_reason = None;
    let (exit, started, held_secs, held_by) = match command.spawn() {
        Ok(child) => {
            let outer = if inside { outer_run } else { None };
            let (status, held_secs, held_by) =
                watch(&mut stream, child, means, granted, cap_memory, &unit, outer, &stop, &mut stop_reason);
            // A command ended by a signal reports 128 plus the signal, as a shell does.
            let code = status
                .and_then(|status| {
                    status
                        .code()
                        .or_else(|| status.signal().map(|sig| 128 + sig))
                })
                .unwrap_or(1);
            (code, true, held_secs, held_by)
        }
        Err(e) => {
            eprintln!("pressroom: cannot start {}: {e}", args.command[0]);
            (127, false, 0.0, None)
        }
    };
    if let Some(reason) = stop_reason.or_else(|| stop.try_recv().ok()) {
        eprintln!("pressroom: {reason}");
        return finish_job(&mut stream, STOPPED, &[], held_secs, held_by);
    }

    // Did anything this job leased vanish while it ran? That is the machine's fault.
    let missing: Vec<String> = present
        .into_iter()
        .filter(|p| started && !Path::new(p).exists())
        .cloned()
        .collect();
    if let (Some(slot), Some(_)) = (lane.as_deref().map(Path::new), budget) {
        // For the next job in another slot of this lane (rule 35).
        prune::write_size(slot, prune::size_on_disk(slot));
    }
    finish_job(&mut stream, exit, &missing, held_secs, held_by);
    if !missing.is_empty() {
        eprintln!(
            "pressroom: removed while this job held a lease on it: {}",
            missing.join(", ")
        );
        if exit != 0 {
            eprintln!(
                "pressroom: the job failed (exit {exit}) and that is the likely cause: \
                 a fault of the machine, not of the code. Restore it and run again."
            );
            return TEMPFAIL;
        }
    }
    exit
}

pub fn stop(layout: &Layout, line: &str, commit: Option<&str>) -> i32 {
    let mut request = vec![("op", s("stop")), ("line", s(line))];
    if let Some(commit) = commit {
        request.push(("commit", s(commit)));
    }
    match ask(layout, &obj(request)) {
        Ok(reply) => {
            println!("{}", json::write(&reply));
            0
        }
        Err(why) => {
            eprintln!("pressroom: {why}");
            UNAVAILABLE
        }
    }
}

fn gb(bytes: u64) -> f64 {
    (bytes as f64 / GB as f64 * 10.0).round() / 10.0
}

/// Rule 35: a job given a slot of a lane over its budget prunes that slot first. Returns
/// the one line to tell the job, if anything was done or could not be.
fn prune_for_job(slot: &Path, budget: u64, tree: &Path) -> Option<String> {
    let own_size = prune::size_on_disk(slot);
    let others: Vec<prune::Slot> = slot
        .parent()
        .map(prune::slots)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p != slot)
        .map(|p| prune::Slot {
            bytes: prune::known_size(&p),
            path: p,
            ..prune::Slot::default()
        })
        .collect();
    let total = own_size + others.iter().map(|s| s.bytes).sum::<u64>();
    if total <= budget {
        prune::write_size(slot, own_size);
        return None;
    }
    let own = prune::scan(slot, &prune::read_known(slot));
    let mut all = vec![own];
    all.extend(others);
    let mut prunable = vec![false; all.len()];
    prunable[0] = true;
    let ask = prune::Ask {
        budget: Some(budget),
        protect: Some(tree),
        given_up: &[],
        gone: &prune::is_gone,
        short: false,
    };
    let picks = prune::plan(&all, &prunable, &ask);
    let mut freed = 0;
    let mut removed = std::collections::HashSet::new();
    for pick in &picks {
        if prune::remove(&pick.set, &|| true).is_ok() {
            freed += pick.set.bytes;
            removed.insert(pick.set.name.clone());
        }
    }
    let kept: Vec<prune::Set> = all[0]
        .sets
        .iter()
        .filter(|s| !removed.contains(&s.name))
        .cloned()
        .collect();
    prune::write_known(slot, &kept);
    let now_total = total.saturating_sub(freed);
    prune::write_size(slot, own_size.saturating_sub(freed));
    let name = slot_name(slot);
    Some(if now_total > budget {
        format!(
            "lane {name}: pruned {} GB of builds from other work trees; the lane still holds {} GB \
             of its {} GB budget, the rest in slots in use",
            gb(freed),
            gb(now_total),
            gb(budget)
        )
    } else {
        format!(
            "lane {name}: pruned {} GB of older builds and builds of other work trees (budget {} GB)",
            gb(freed),
            gb(budget)
        )
    })
}

/// `colophon/rust-1.99.1/0` for a slot.
fn slot_name(slot: &Path) -> String {
    let parts: Vec<String> = slot
        .components()
        .rev()
        .take(3)
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

/// The daemon alone can trim around a running job (rule 42).
#[derive(Clone, Copy)]
pub struct Prune<'a> {
    pub only: Option<&'a str>,
    pub apply: bool,
    pub as_json: bool,
    pub holder: &'a str,
    pub inside: bool,
    /// Bytes still needed: a lane loses no more than this, whatever its budget. None: down to
    /// the budget.
    pub need: Option<u64>,
}

impl<'a> Prune<'a> {
    pub fn daemon(holder: &'a str) -> Self {
        Self { only: None, apply: true, as_json: false, holder, inside: true, need: None }
    }
}

/// `pressroom prune`: rules 33 and 34. A dry run unless `apply`.
pub fn prune(
    layout: &Layout,
    options: Prune<'_>,
    given_up: &[PathBuf],
    budget_gb: Option<f64>,
    need_gb: Option<f64>,
) -> i32 {
    let Prune { only, apply, as_json, .. } = options;
    let config = match machine::load_config(layout, 0) {
        Ok(config) => config,
        Err(why) => {
            eprintln!("pressroom: {why}");
            return 1;
        }
    };
    let budget = budget_gb
        .map(|g| (g * GB as f64) as u64)
        .or(config.lane_budget);
    let ask_daemon = |request: &Value| ask(layout, request);
    match need_gb {
        Some(need) => {
            let need = (need * GB as f64) as u64;
            // Applied, the daemon prunes (agent contract A17): this only asks it for the room.
            let freed = if apply && only.is_none() {
                match ask(layout, &obj(vec![("op", s("room")), ("needBytes", n64(need))])) {
                    Ok(reply) => reply.u64("freedBytes").unwrap_or(0),
                    Err(why) => {
                        eprintln!("pressroom: room: {why}");
                        return 1;
                    }
                }
            } else {
                prune_for_need(layout, options, need, budget, &ask_daemon)
            };
            if as_json {
                println!("{}", json::write(&obj(vec![("needBytes", n64(need)), ("freedBytes", n64(freed)), ("applied", Value::Bool(apply))])));
            } else {
                let verb = if apply { "freed" } else { "would free" };
                println!("for a need of {}: {verb} {}", crate::admit::bytes(need), crate::admit::bytes(freed));
            }
        }
        None => {
            prune_with(layout, options, None, given_up, budget, false, &ask_daemon);
        }
    }
    0
}

/// Lane budgets tried, in turn, when disk is short and the configured one frees too little:
/// each lane down to this many GB, the least recently used builds first (rules 33 and 40).
const NEED_STEPS_GB: [u64; 4] = [10, 5, 2, 0];

/// Prune free lane slots until `need` bytes come free, or every slot not in use is pruned:
/// the configured budget first, then lower budgets in turn. Leased and running slots are
/// never touched (each slot is held while it is pruned). A dry run reports the first step
/// that would free enough, or the last. Returns the bytes freed (or that would be).
pub fn prune_for_need(
    layout: &Layout,
    options: Prune<'_>,
    need: u64,
    configured: Option<u64>,
    ask_daemon: &dyn Fn(&Value) -> Result<Value, String>,
) -> u64 {
    let steps = std::iter::once((configured, false)).chain(NEED_STEPS_GB.iter().map(|gb| (Some(gb * GB), true)));
    let mut freed = 0;
    for (budget, lowered) in steps {
        // Below its budget a lane gives only what is needed: the rest is builds in use.
        let left = if options.apply { need.saturating_sub(freed) } else { need };
        let options = Prune { need: lowered.then_some(left), ..options };
        let this = prune_with(layout, options, None, &[], budget, true, ask_daemon);
        // Applied, the steps add up; dry, each is measured from the same lanes.
        freed = if options.apply { freed + this } else { freed.max(this) };
        if freed >= need {
            break;
        }
    }
    freed
}

/// Prune lane slots (rules 33 and 34), asking for each slot's `prune` lease through
/// `ask_daemon`: over the socket from the command line, directly inside the daemon.
/// For a shortfall, consider older builds regardless of budget (rule 40).
/// On release, inspect just the selected slot but count the whole lane (rule 41).
pub fn prune_with(
    layout: &Layout,
    options: Prune<'_>,
    slot: Option<&Path>,
    given_up: &[PathBuf],
    budget: Option<u64>,
    short: bool,
    ask_daemon: &dyn Fn(&Value) -> Result<Value, String>,
) -> u64 {
    let Prune { only, apply, as_json, holder, inside, need } = options;
    let quiet = short || inside;
    let store = Store::new(layout.leases());
    let live = store.live(now());
    let mut rows = Vec::new();
    let mut freed_all = 0;
    let total_disk = machine::disk_total(&layout.home);
    let all_folders = lane::folders(&layout.lanes());
    let copies = lane::duplicates(&all_folders);
    // A slot's size once what was planned in it has gone, for the slots planned after it.
    let mut after: std::collections::HashMap<PathBuf, u64> = std::collections::HashMap::new();
    for folder in lane::folders(&layout.lanes()) {
        let name = format!("{}/{}", folder.repo, folder.toolchain);
        if only.is_some_and(|o| o != name && o != folder.repo) {
            continue;
        }
        // The least recently used slot loses builds first: a job takes the lowest free slot, so
        // the others served only work that ran side by side.
        let mut paths = prune::slots(&folder.path);
        paths.sort_by_cached_key(|p| prune::read_uses(p).into_values().max().unwrap_or(0));
        let duplicate = lane::is_copy(&copies, &folder.path);
        let lane_budget = lane::budget(budget, &folder.path, total_disk, duplicate);
        for (k, path) in paths.iter().enumerate() {
            if need.is_some_and(|need| freed_all >= need) {
                break;
            }
            let normal = lease::normalise(path, Path::new("/"));
            // Rule 41 visits one slot at a time. All slots still count towards the budget.
            if slot.is_some_and(|s| s != normal.as_path()) {
                continue;
            }
            let held_by = live
                .iter()
                .find(|l| l.covers(&normal))
                .map(|l| format!("{} ({})", l.holder, l.kind));
            let mut hold = None;
            // Set when the slot is held by a running job: its work tree, and when it started.
            let mut job: Option<(PathBuf, u64)> = None;
            if apply {
                let request = obj(vec![
                    ("op", s("prune-begin")),
                    ("holder", s(holder)),
                    ("pid", n(std::process::id())),
                    ("paths", strs(&[normal.to_string_lossy().to_string()])),
                    ("inside", Value::Bool(inside)),
                ]);
                match ask_daemon(&request) {
                    Ok(reply) => {
                        hold = reply.str("id").map(str::to_string);
                        job = reply.get("inside").and_then(|i| {
                            Some((PathBuf::from(i.str("tree")?), i.u64("since")?))
                        });
                    }
                    Err(why) => {
                        if !as_json && !quiet {
                            println!("{}  skipped: {why}", slot_name(path));
                        }
                        continue;
                    }
                }
            }
            // The slot being pruned is read in full; the others only by size.
            let scanned = prune::scan(path, &prune::read_known(path));
            let mut own = scanned.clone();
            if let Some((tree, since)) = &job {
                // Rule 42: inside a running job's slot only builds of other work trees can
                // go, and nothing written since the job started. Unread origins stay.
                own.sets.retain(|set| {
                    set.origin
                        .as_deref()
                        .is_some_and(|o| !prune::related(o, tree))
                        && set.newest < *since
                });
            }
            let mut all = vec![own];
            all.extend(
                paths
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != k)
                    .map(|(_, p)| prune::Slot {
                        bytes: after.get(p).copied().unwrap_or_else(|| prune::known_size(p)),
                        path: p.clone(),
                        ..prune::Slot::default()
                    }),
            );
            let mut prunable = vec![false; all.len()];
            prunable[0] = true;
            let total: u64 = all.iter().map(|s| s.bytes).sum();
            let floor = need.map_or(0, |need| total.saturating_sub(need.saturating_sub(freed_all)));
            let ask_plan = prune::Ask {
                budget: Some(lane_budget.max(floor)),
                protect: job.as_ref().map(|(tree, _)| tree.as_path()),
                given_up,
                gone: &prune::is_gone,
                short,
            };
            // A free slot of a lane that copies another goes whole (rule 31).
            let whole = duplicate && job.is_none() && !(held_by.is_some() && !apply);
            let picks = if whole && all[0].bytes > 0 {
                vec![prune::Pick { slot: 0, set: prune::whole(&all[0]), why: prune::Why::Copy }]
            } else {
                prune::plan(&all, &prunable, &ask_plan)
            };
            let mut freed = 0;
            let mut failed = None;
            if let Some(id) = &hold {
                let held = || store.get(id).is_some_and(|l| l.live(now(), &lease::pid_alive));
                let mut removed = std::collections::HashSet::new();
                for pick in &picks {
                    match prune::remove(&pick.set, &held) {
                        Ok(()) => {
                            freed += pick.set.bytes;
                            removed.insert(pick.set.name.clone());
                        }
                        Err(why) => {
                            failed = Some(why);
                            break;
                        }
                    }
                }
                // Another job may own this slot now. Even a stale size is
                // safer than overwriting the new holder's records.
                if !held() {
                    failed = Some("prune lease ended".into());
                } else if whole && failed.is_none() && !picks.is_empty() {
                    // Its records went with it; an empty slot folder and lane go too.
                    let _ = std::fs::remove_dir(path);
                    let _ = std::fs::remove_dir(&folder.path);
                } else {
                    let kept: Vec<prune::Set> = scanned
                        .sets
                        .iter()
                        .filter(|s| !removed.contains(&s.name))
                        .cloned()
                        .collect();
                    prune::write_known(path, &kept);
                    prune::write_size(path, scanned.bytes.saturating_sub(freed));
                }
                let _ = ask_daemon(&obj(vec![("op", s("prune-end")), ("id", s(id))]));
            } else {
                freed = picks.iter().map(|p| p.set.bytes).sum();
            }
            freed_all += freed;
            after.insert(path.clone(), all[0].bytes.saturating_sub(freed));
            if quiet {
                continue;
            }
            // By reason and origin, largest first.
            let mut groups: Vec<(&'static str, String, u64, usize)> = Vec::new();
            for pick in &picks {
                let origin = pick
                    .set
                    .origin
                    .as_ref()
                    .map(|o| o.to_string_lossy().to_string())
                    .unwrap_or_default();
                match groups
                    .iter_mut()
                    .find(|g| g.0 == pick.why.name() && g.1 == origin)
                {
                    Some(g) => {
                        g.2 += pick.set.bytes;
                        g.3 += 1;
                    }
                    None => groups.push((pick.why.name(), origin, pick.set.bytes, 1)),
                }
            }
            groups.sort_by_key(|g| std::cmp::Reverse(g.2));
            let unread: u64 = all[0]
                .sets
                .iter()
                .filter(|s| s.origin.is_none())
                .map(|s| s.bytes)
                .sum();
            if as_json {
                rows.push(obj(vec![
                    ("slot", s(path.to_string_lossy())),
                    ("lane", s(&name)),
                    ("sizeGb", n(gb(all[0].bytes))),
                    ("heldBy", held_by.clone().map_or(Value::Null, s)),
                    ("noOriginGb", n(gb(unread))),
                    (
                        if hold.is_some() {
                            "freedGb"
                        } else {
                            "wouldFreeGb"
                        },
                        n(gb(freed)),
                    ),
                    ("error", failed.clone().map_or(Value::Null, s)),
                    (
                        "picks",
                        Value::Arr(
                            groups
                                .iter()
                                .map(|(why, origin, bytes, sets)| {
                                    obj(vec![
                                        ("why", s(*why)),
                                        ("origin", s(origin)),
                                        ("gb", n(gb(*bytes))),
                                        ("sets", n(*sets as f64)),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ]));
            } else {
                let held = held_by
                    .as_ref()
                    .filter(|_| !apply)
                    .map(|h| format!("; held now by {h}"))
                    .unwrap_or_default();
                println!(
                    "{}  {} GB: {} {} GB{held}",
                    slot_name(path),
                    gb(all[0].bytes),
                    if hold.is_some() {
                        "freed"
                    } else {
                        "would free"
                    },
                    gb(freed)
                );
                for (why, origin, bytes, sets) in &groups {
                    let origin = if origin.is_empty() {
                        "(no origin)"
                    } else {
                        origin
                    };
                    println!(
                        "  {:>6.1} GB  {why:<6}  {sets:>4} sets  {origin}",
                        gb(*bytes)
                    );
                }
                if let Some(why) = &failed {
                    println!("  stopped: {why}");
                }
            }
        }
    }
    if quiet {
    } else if as_json {
        println!("{}", json::write(&Value::Arr(rows)));
    } else {
        let budget = budget.map_or(
            "default budgets: 15 GB a slot, at most a tenth of the disk; lanes that copy another, none".to_string(),
            |b| format!("budget {} GB a lane", gb(b)),
        );
        println!(
            "{} {} GB in all ({budget})",
            if apply { "freed" } else { "would free" },
            gb(freed_all)
        );
    }
    freed_all
}

/// Tell the daemon how the job ended. Returns the exit code, for the early returns.
fn finish_job(
    stream: &mut UnixStream,
    exit: i32,
    missing: &[String],
    held_secs: f64,
    held_by: Option<&str>,
) -> i32 {
    let done = obj(vec![
        ("op", s("done")),
        ("exit", n(exit)),
        ("missing", strs(missing)),
        ("heldSecs", n((held_secs * 10.0).round() / 10.0)),
        ("means", held_by.map_or(Value::Null, s)),
    ]);
    let mut line = json::write(&done);
    line.push('\n');
    let _ = stream.write_all(line.as_bytes());
    exit
}

fn send_line(stream: &mut UnixStream, value: &Value) {
    let mut line = json::write(value);
    line.push('\n');
    // The daemon may be gone (rule 22); the job goes on, and so does its hold.
    let _ = stream.write_all(line.as_bytes());
}

/// Tell the job, and the daemon's log, what its hold did (rule 25).
fn tell(stream: &mut UnixStream, notices: Vec<Notice>) {
    for notice in notices {
        eprintln!("pressroom: {}", notice.text);
        send_line(
            stream,
            &obj(vec![
                ("op", s("event")),
                ("event", s(notice.event)),
                ("text", s(&notice.text)),
            ]),
        );
    }
}

/// Tell the daemon how the job is held and what it may be stopped by (rules 24 and 28),
/// with what it used when that is known.
fn send_use(stream: &mut UnixStream, w: &Watch, pid: i32, used: Option<&cap::Use>) {
    send_targets(stream, w.means.name(), pid, w.targets(), used);
}

fn send_targets(
    stream: &mut UnixStream,
    means: &str,
    pid: i32,
    targets: &cap::Targets,
    used: Option<&cap::Use>,
) {
    let mut fields = vec![
        ("op", s("use")),
        ("means", s(means)),
        ("pgid", n(pid)),
        (
            "groups",
            Value::Arr(
                targets
                    .groups
                    .iter()
                    .take(cap::MAX_REPORTED)
                    .map(|&g| n(g))
                    .collect(),
            ),
        ),
        (
            "pids",
            Value::Arr(
                targets
                    .pids
                    .iter()
                    .take(cap::MAX_REPORTED)
                    .map(|&p| n(p))
                    .collect(),
            ),
        ),
    ];
    if let Some(used) = used {
        fields.push(("held", Value::Bool(used.held)));
        fields.push(("heldSecs", n((used.held_secs * 10.0).round() / 10.0)));
        if let (Some(threads), Some(memory)) = (used.threads, used.memory) {
            fields.push(("threads", n((threads * 100.0).round() / 100.0)));
            fields.push((
                "memoryGb",
                n((memory as f64 / GB as f64 * 100.0).round() / 100.0),
            ));
        }
        if let Some(wrote) = used.wrote {
            fields.push(("wroteBytes", n64(wrote)));
        }
    }
    send_line(stream, &obj(fields));
}

/// Wait for the job, holding it to its grant and saying what it uses (rules 23 to 25).
/// `outer` is the `run` of the job this one is part of (rule 26): once it is gone, this
/// one holds itself. Returns how it ended, for how many seconds it was held back, and by
/// what means.
#[allow(clippy::too_many_arguments)]
fn watch(
    stream: &mut UnixStream,
    mut child: std::process::Child,
    mut means: Means,
    granted: u32,
    cap_memory: Option<u64>,
    unit: &str,
    outer: Option<u32>,
    stop: &Receiver<String>,
    stop_reason: &mut Option<String>,
) -> (Option<std::process::ExitStatus>, f64, Option<&'static str>) {
    let pid = child.id() as i32;
    if let Means::Scope(_) = means {
        // systemd-run makes the scope, then becomes the command. Should no scope appear,
        // hold it by stopping instead.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        means = loop {
            if let Some(dir) = cap::scope_of(pid, unit) {
                break Means::Scope(dir);
            }
            if std::time::Instant::now() >= until || matches!(child.try_wait(), Ok(Some(_))) {
                break Means::Stop;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
    }
    cap::sys::catch_endings();
    let gave_terminal = cap::sys::give_terminal(pid);
    let mut w = Watch::new(means, pid, pid, granted, cap_memory.unwrap_or(0));
    // Before anything can be stopped, the daemon knows how and what (rule 28).
    send_use(stream, &w, pid, None);
    if w.means == Means::Measure {
        tell(
            stream,
            vec![Notice {
                event: "not_held",
                text: "this machine measures jobs but does not hold them to their grant \
                       (cap = measure)"
                    .into(),
            }],
        );
    }
    let mut last_report = std::time::Instant::now();
    let mut kill_at = None;
    let status = loop {
        if kill_at.is_none() {
            if let Ok(reason) = stop.try_recv() {
                *stop_reason = Some(reason);
                w.let_go();
                w.signal_ending(cap::sys::SIGTERM);
                kill_at = Some(Instant::now() + Duration::from_secs(10));
            }
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(_) => break None,
        };
        if let Some(deadline) = kill_at {
            if status.is_some() && !w.has_processes() {
                break status;
            }
            if Instant::now() >= deadline {
                w.signal_ending(cap::sys::SIGKILL);
                break child.wait().ok();
            }
            std::thread::sleep(cap::TICK);
            continue;
        }
        if status.is_some() {
            break status;
        }
        if w.means == Means::Within && outer.is_some_and(|run| !cap::sys::running(run as i32)) {
            // The job this was part of has ended; the daemon now charges this one.
            let notice = w.on_its_own();
            tell(stream, vec![notice]);
            send_use(stream, &w, pid, None);
        }
        // Told before they are stopped, so a `run` killed meanwhile leaves none unknown.
        let notices = w.tick(&mut |targets| send_targets(stream, "stop", pid, targets, None));
        tell(stream, notices);
        if let Some(sig) = cap::sys::take_caught() {
            // Asked to end: pass it on, and hold the job no more so it can end promptly.
            w.let_go();
            cap::sys::kill(-pid, sig);
        }
        if last_report.elapsed() >= cap::REPORT_EVERY {
            last_report = std::time::Instant::now();
            let (used, notices) = w.report();
            tell(stream, notices);
            send_use(stream, &w, pid, Some(&used));
        }
        std::thread::sleep(cap::TICK);
    };
    let (held_secs, notices) = w.finish();
    tell(stream, notices);
    if gave_terminal {
        cap::sys::take_terminal();
    }
    let held_by = (w.means != Means::Within).then(|| w.means.name());
    (status, held_secs, held_by)
}

fn print_revision(job: &Value) {
    if let (Some(line), Some(commit)) = (job.str("line"), job.str("commit")) {
        println!("      line {line} at {commit}");
    }
}

/// How long `pressroom status` waits for the daemon before it shows the last snapshot.
const STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// The daemon's answer, or, when it gives none within `STATUS_WAIT`, its last snapshot with
/// `stale` true and how old it is.
fn status_reply(layout: &Layout) -> Result<Value, String> {
    let stream = connect(layout)?;
    let _ = stream.set_read_timeout(Some(STATUS_WAIT));
    let _ = stream.set_write_timeout(Some(STATUS_WAIT));
    let why = match ask_connected(stream, &obj(vec![("op", s("status"))])) {
        Ok(reply) => return Ok(reply),
        Err(why) => why,
    };
    let path = layout.snapshot();
    let age = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs());
    let snapshot = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| json::parse(&t).ok());
    match (snapshot, age) {
        (Some(Value::Obj(mut fields)), Some(age)) => {
            fields.push(("stale".to_string(), Value::Bool(true)));
            fields.push(("snapshotAgeSecs".to_string(), n64(age)));
            Ok(Value::Obj(fields))
        }
        _ => Err(format!(
            "the daemon gave no answer in {}s ({why}) and left no snapshot",
            STATUS_WAIT.as_secs()
        )),
    }
}

pub fn status(layout: &Layout, as_json: bool) -> i32 {
    let reply = match status_reply(layout) {
        Ok(reply) => reply,
        Err(why) => {
            eprintln!("pressroom: {why}");
            return UNAVAILABLE;
        }
    };
    if as_json {
        println!("{}", json::write(&reply));
        return 0;
    }
    if let Some(age) = reply.u64("snapshotAgeSecs") {
        println!(
            "stale: the daemon gave no answer in {}s; this is its snapshot from {} ago",
            STATUS_WAIT.as_secs(),
            lease::span(age)
        );
    }
    let num = |key: &str| reply.num(key).unwrap_or(0.0);
    let present = match (reply.str("kind"), reply.get("personPresent")) {
        (Some("workstation"), Some(Value::Bool(true))) => ", its person is using it",
        (Some("workstation"), _) => ", its person is away",
        _ => "",
    };
    println!(
        "{} ({}, {} {}{present})",
        reply.str("name").unwrap_or("?"),
        reply.str("kind").unwrap_or("?"),
        reply.str("os").unwrap_or("?"),
        reply.str("arch").unwrap_or("?"),
    );
    if let Some(says) = reply.get("personSays").filter(|v| **v != Value::Null) {
        let left = lease::span(says.u64("until").unwrap_or(0).saturating_sub(now()));
        match says.str("mode") {
            Some("hold") => {
                println!("  its person has asked for the whole machine, for {left} more")
            }
            Some("give") => println!("  its person has given the whole machine, for {left} more"),
            _ => {}
        }
    }
    let busy = match reply.num("busyThreads") {
        Some(busy) => format!("{busy:.1} busy; load {:.1}", num("load1")),
        None => format!("load {:.1}", num("load1")),
    };
    println!(
        "  threads  {} of {} offered in use ({} on the machine, {busy})",
        num("usedThreads"),
        num("offeredThreads"),
        num("threads"),
    );
    if num("outsideLoad") >= 1.0 {
        println!(
            "           about {} busy threads were not started through pressroom",
            num("outsideLoad")
        );
        for line in busiest() {
            println!("             {line}");
        }
    }
    println!(
        "  memory   {:.1} of {:.1} GB offered in use ({:.0} GB on the machine)",
        num("usedMemoryGb"),
        num("offeredMemoryGb"),
        num("memoryGb")
    );
    let low = if num("diskFreeGb") < num("diskFloorGb") {
        "  BELOW THE FLOOR: nothing new starts"
    } else {
        ""
    };
    println!(
        "  disk     {:.0} GB free, floor {:.0} GB{low}",
        num("diskFreeGb"),
        num("diskFloorGb")
    );
    if matches!(reply.get("diskRead"), Some(Value::Bool(false))) {
        println!("           NOT READ IN FULL: `df` or `devdisk free` fails; nothing is cleaned until it answers");
    }
    let real = num("diskRealFreeGb");
    if num("diskFreeGb") - real >= 1.0 && reply.get("diskRealFreeGb").is_some() {
        println!("           {real:.0} GB free now; the rest is data macOS says it can evict");
    }
    if num("diskReservedGb") > 0.0 {
        println!(
            "           {:.1} GB of that is kept for what running work said it will still write",
            num("diskReservedGb")
        );
    }
    for (k, w) in reply.arr("diskWriters").iter().take(3).enumerate() {
        println!(
            "           {} {} {}",
            if k == 0 { "written in the last hour:" } else { "                         " },
            crate::admit::bytes(w.u64("wroteBytes").unwrap_or(0)),
            match (w.str("job"), w.str("program")) {
                (Some(job), _) => format!("by job {job} ({})", w.str("label").unwrap_or("")),
                (None, Some(program)) => format!("by {program} in {}", w.str("folder").unwrap_or("?")),
                _ => "by small or short-lived programs".into(),
            }
        );
    }
    if let Some(cleaner) = reply.get("cleaner").filter(|v| **v != Value::Null) {
        println!(
            "           freeing {} with devdisk, for {} s",
            crate::admit::bytes(cleaner.u64("needBytes").unwrap_or(0)),
            cleaner.u64("forSecs").unwrap_or(0)
        );
    }
    for tool in reply.arr("toolchains") {
        println!(
            "  has      {}: {}",
            tool.str("name").unwrap_or(""),
            tool.str("version").unwrap_or("")
        );
    }
    let running = reply.arr("running");
    println!(
        "running: {}",
        if running.is_empty() { "nothing" } else { "" }
    );
    for job in running {
        println!(
            "  {}  {} threads, {}  for {}  {}",
            job.str("job").unwrap_or(""),
            job.u64("threads").unwrap_or(0),
            job.str("class").unwrap_or(""),
            lease::span(job.u64("forSecs").unwrap_or(0)),
            job.str("holder").unwrap_or(""),
        );
        println!("      {}", job.str("label").unwrap_or(""));
        if let Some(lane) = job.str("lane") {
            println!("      lane {lane}");
        }
        let took = job.num("diskTookGb").unwrap_or(0.0);
        match job.num("diskGb") {
            Some(said) if said > 0.0 || took >= 0.1 => println!(
                "      disk: said {said:.1} GB, took {took:.1} GB{}",
                if took > said { "  OVER what it said" } else { "" }
            ),
            None if took >= 0.1 => println!("      disk: took {took:.1} GB and did not say it would"),
            _ => {}
        }
        print_revision(job);
    }
    let waiting = reply.arr("waiting");
    println!(
        "waiting: {}",
        if waiting.is_empty() { "nothing" } else { "" }
    );
    for w in waiting {
        println!(
            "  {} threads, {}  for {}  {}",
            w.u64("threads").unwrap_or(0),
            w.str("class").unwrap_or(""),
            lease::span(w.u64("forSecs").unwrap_or(0)),
            w.str("holder").unwrap_or(""),
        );
        println!("      {}", w.str("label").unwrap_or(""));
        println!("      because: {}", w.str("reason").unwrap_or(""));
        print_revision(w);
    }
    let leases = reply.arr("leases");
    println!("leases: {}", if leases.is_empty() { "none" } else { "" });
    print_leases(leases);
    for name in reply.strings("unreadableLeases") {
        println!("  UNREADABLE lease file {name}: cleanup is refused until it is fixed or removed");
    }
    // Read from the folders here, not asked of the daemon: names only, no sizes.
    let doubles = lane::duplicates(&lane::folders(&layout.lanes()));
    if !doubles.is_empty() {
        println!("lanes that look like duplicates (`pressroom lanes` shows their sizes):");
        for (copy, of, why) in doubles {
            println!(
                "  {}/{} beside {}/{}: {why}",
                copy.repo, copy.toolchain, of.repo, of.toolchain
            );
        }
    }
    0
}

/// Every lane folder with its size on disk, its budget, and which look like duplicates of
/// another (rule 31). Reads the folders; needs no daemon. Removes nothing. `sized` false
/// skips measuring, which walks every file.
pub fn lanes(layout: &Layout, as_json: bool, sized: bool) -> i32 {
    let config = machine::load_config(layout, 0).ok();
    let explicit = config.and_then(|c| c.lane_budget);
    let total_disk = machine::disk_total(&layout.home);
    let folders = lane::folders(&layout.lanes());
    let doubles = lane::duplicates(&folders);
    let gb = |bytes: u64| (bytes as f64 / GB as f64 * 10.0).round() / 10.0;
    let mut rows = Vec::new();
    for f in &folders {
        let size = if sized { lane::size_on_disk(&f.path) } else { 0 };
        let double = doubles.iter().find(|(copy, _, _)| copy == f);
        let budget = lane::budget(explicit, &f.path, total_disk, lane::is_copy(&doubles, &f.path));
        if as_json {
            rows.push(obj(vec![
                ("repo", s(&f.repo)),
                ("toolchain", s(&f.toolchain)),
                ("path", s(f.path.to_string_lossy())),
                ("sizeGb", if sized { n(gb(size)) } else { Value::Null }),
                ("budgetGb", n(gb(budget))),
                (
                    "pruneOnNeedGb",
                    if sized { n(gb(size.saturating_sub(budget))) } else { Value::Null },
                ),
                (
                    "duplicateOf",
                    match double {
                        Some((_, of, _)) => s(format!("{}/{}", of.repo, of.toolchain)),
                        None => Value::Null,
                    },
                ),
                (
                    "why",
                    match double {
                        Some((_, _, why)) => s(*why),
                        None => Value::Null,
                    },
                ),
            ]));
        } else {
            let note = match double {
                Some((_, of, why)) => format!("  looks like {}/{}: {why}", of.repo, of.toolchain),
                None => String::new(),
            };
            let over = size.saturating_sub(budget);
            let prune = if sized && over > 0 {
                format!("  (budget {} GB: {} GB pruned on need)", gb(budget), gb(over))
            } else {
                format!("  (budget {} GB)", gb(budget))
            };
            let prune = if lane::is_copy(&doubles, &f.path) { "; pruned whole on need".to_string() } else { prune };
            println!("{:>7.1} GB  {}/{}{note}{prune}", gb(size), f.repo, f.toolchain);
        }
    }
    if as_json {
        println!("{}", json::write(&Value::Arr(rows)));
    } else if folders.is_empty() {
        println!("no lanes");
    }
    0
}

fn print_leases(leases: &[Value]) {
    let at = now();
    for l in leases {
        let left = l.u64("expires").unwrap_or(0).saturating_sub(at);
        let until = match l.u64("pid") {
            Some(pid) => format!("while process {pid} lives"),
            None => format!("for {} more", lease::span(left)),
        };
        println!(
            "  {}  {} ({})  {}  {until}",
            l.str("id").unwrap_or(""),
            l.str("kind").unwrap_or(""),
            l.str("mode").unwrap_or(""),
            l.str("holder").unwrap_or(""),
        );
        for path in l.strings("paths") {
            println!("      {path}");
        }
    }
}

/// List live leases from the files. Needs no daemon.
pub fn leases(layout: &Layout, as_json: bool) -> i32 {
    let store = Store::new(layout.leases());
    let live: Vec<Value> = store
        .live(now())
        .iter()
        .map(lease::Lease::to_json)
        .collect();
    if as_json {
        println!("{}", json::write(&Value::Arr(live)));
    } else if live.is_empty() {
        println!("no live leases");
    } else {
        print_leases(&live);
    }
    0
}

/// Fall back only when there is no listener. An error from a running daemon stands.
fn with_lease_store(
    layout: &Layout,
    request: &Value,
    offline: impl FnOnce(&Store) -> Result<Value, String>,
) -> Result<Value, String> {
    let startup = layout
        .lock_startup()
        .map_err(|e| format!("cannot lock daemon home: {e}"))?;
    match UnixStream::connect(layout.socket()) {
        Ok(stream) => {
            drop(startup);
            ask_connected(stream, request)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            // A busy daemon can briefly turn a connection away. If its process is
            // still alive, retry the socket and never write around it.
            let daemon_alive = std::fs::read_to_string(layout.home.join("daemon.pid"))
                .ok()
                .and_then(|pid| pid.trim().parse().ok())
                .is_some_and(lease::pid_alive);
            if daemon_alive {
                drop(startup);
                ask(layout, request)
            } else {
                offline(&Store::new(layout.leases()))
            }
        }
        Err(e) => Err(format!("cannot reach the pressroom daemon: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn lease_add(
    layout: &Layout,
    holder: &str,
    kind: &str,
    mode: &str,
    ttl_hours: f64,
    pid: Option<u32>,
    paths: &[String],
    as_json: bool,
) -> i32 {
    let paths: Vec<String> = paths.iter().map(|p| absolute(p)).collect();
    let mut request = vec![
        ("op", s("lease")),
        ("holder", s(holder)),
        ("kind", s(kind)),
        ("mode", s(mode)),
        ("ttlSecs", n64((ttl_hours * 3600.0).max(1.0) as u64)),
        ("paths", strs(&paths)),
    ];
    if let Some(pid) = pid {
        request.push(("pid", n(pid)));
    }
    let request = obj(request);
    let reply = with_lease_store(layout, &request, |store| {
        crate::daemon::add_lease(store, &request)
    });
    finish(reply, |reply| {
        let id = reply.str("id").unwrap_or("");
        if as_json {
            println!("{}", json::write(&obj(vec![
                ("id", s(id)),
                ("expires", n64(reply.u64("expires").unwrap_or(0))),
            ])));
        } else {
            println!("{id}");
        }
    })
}

/// Say "I need the whole machine" (`hold`), "take it all" (`give`) or go back to what is
/// measured (`auto`).
pub fn person_says(layout: &Layout, holder: &str, mode: &str, minutes: f64) -> i32 {
    let mut request = vec![
        ("op", s("person-says")),
        ("holder", s(holder)),
        ("mode", s(mode)),
    ];
    if mode != "auto" {
        request.push(("forSecs", n64((minutes * 60.0).round() as u64)));
    }
    finish(ask(layout, &obj(request)), |reply| {
        match reply.u64("until") {
            Some(until) => println!("{mode} for {}", lease::span(until.saturating_sub(now()))),
            None => println!("auto: back to what is measured"),
        }
    })
}

pub fn release(layout: &Layout, op: &str, id: &str) -> i32 {
    let request = obj(vec![("op", s(op)), ("id", s(id))]);
    let reply = if op == "release" {
        with_lease_store(layout, &request, |store| store.release(id).map(Value::Bool))
    } else {
        ask(layout, &request)
    };
    finish(reply, |_| {})
}

/// Take a delete lease on one path. Prints its id; end it with `delete-end`.
pub fn delete_begin(layout: &Layout, holder: &str, ttl_minutes: f64, path: &str) -> i32 {
    let request = obj(vec![
        ("op", s("delete-begin")),
        ("holder", s(holder)),
        ("ttlSecs", n64((ttl_minutes * 60.0).max(1.0) as u64)),
        ("paths", strs(&[absolute(path)])),
    ]);
    match ask(layout, &request) {
        Ok(reply) => {
            println!("{}", reply.str("id").unwrap_or(""));
            0
        }
        Err(why) => {
            eprintln!("pressroom: keep {}: {why}", absolute(path));
            1
        }
    }
}

fn finish(reply: Result<Value, String>, on_ok: impl Fn(&Value)) -> i32 {
    match reply {
        Ok(reply) => {
            on_ok(&reply);
            0
        }
        Err(why) => {
            eprintln!("pressroom: {why}");
            1
        }
    }
}

/// May this path be removed? Exit 0 for yes, 1 for no with the reason. Reads the lease
/// files and `machine.conf` only, so it answers even when the daemon is down. A tool
/// that is about to remove something should use `delete-begin`, which also stops a job
/// from starting on the path in the meantime.
pub fn may_delete(layout: &Layout, path: &str) -> i32 {
    let config = match machine::load_config(layout, machine::total_memory()) {
        Ok(config) => config,
        Err(why) => {
            eprintln!("pressroom: keep: {why}");
            return 1;
        }
    };
    let store = Store::new(layout.leases());
    let rules = DeleteRules {
        managed: &config.managed,
        grace_secs: config.grace_secs,
    };
    let path = absolute(path);
    match lease::may_delete(&store, &rules, Path::new(&path), now(), None) {
        Verdict::Yes => {
            println!("may delete {path}");
            0
        }
        Verdict::No(why) => {
            println!("keep {path}: {why}");
            1
        }
    }
}

/// What this machine is, measured now. Needs no daemon.
pub fn measure(layout: &Layout) -> i32 {
    let m = machine::measure(&layout.home);
    let tools = machine::toolchains()
        .iter()
        .map(|(name, version)| obj(vec![("name", s(name)), ("version", s(version))]))
        .collect();
    let value = obj(vec![
        ("name", s(machine::hostname())),
        ("os", s(machine::os())),
        ("arch", s(std::env::consts::ARCH)),
        ("threads", n(m.threads)),
        ("memoryGb", n(m.memory as f64 / GB as f64)),
        ("diskFreeGb", n(m.disk_free as f64 / GB as f64)),
        ("load1", n(m.load1)),
        ("busyThreads", m.busy.map_or(Value::Null, n)),
        ("idleSecs", m.idle_secs.map_or(Value::Null, n64)),
        ("toolchains", Value::Arr(tools)),
    ]);
    println!("{}", json::write(&value));
    0
}

/// The programs using the most processor right now, as `ps` reports them: at most four,
/// each using a tenth of a thread or more. Shown beside outside load so a person can see
/// whether it is the desktop or a stray build. Empty if `ps` cannot be run.
fn busiest() -> Vec<String> {
    let sort: &[&str] = if cfg!(target_os = "macos") {
        &["-Ao", "pcpu=,comm=", "-r"]
    } else {
        &["-eo", "pcpu=,comm=", "--sort=-pcpu"]
    };
    let Ok(out) = std::process::Command::new("ps").args(sort).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let (percent, program) = line.trim().split_once(char::is_whitespace)?;
            let percent: f64 = percent.parse().ok()?;
            let name = program.trim().rsplit('/').next().unwrap_or("").trim();
            (percent >= 10.0 && !name.is_empty() && name != "ps")
                .then(|| format!("{:.1} threads  {name}", percent / 100.0))
        })
        .take(4)
        .collect()
}

/// Restart the daemon through the service manager, only while nothing runs or waits.
/// launchd: `bootout` then `bootstrap` of `~/Library/LaunchAgents/works.luff.pressroom.plist`
/// (`kickstart -k` can be refused for a re-signed binary). systemd: the user unit `pressroom`.
pub fn service_restart(layout: &Layout, wait_minutes: f64) -> i32 {
    const LABEL: &str = "works.luff.pressroom";
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs_f64((wait_minutes.max(0.0) * 60.0).min(7.0 * 86400.0));
    let old_pid = loop {
        let reply = match ask(layout, &obj(vec![("op", s("status"))])) {
            Ok(reply) => reply,
            // No daemon answers: nothing can be running through it.
            Err(_) => break None,
        };
        // Only running work holds a restart: waiting work rejoins the new daemon's line in
        // its place (rule 22).
        let busy: Vec<String> = ["running"]
            .iter()
            .flat_map(|key| reply.arr(key).iter().map(move |j| {
                format!("{key}: {} ({})", j.str("label").unwrap_or("?"), j.str("holder").unwrap_or("?"))
            }))
            .collect();
        if busy.is_empty() {
            break std::fs::read_to_string(layout.home.join("daemon.pid"))
                .ok()
                .and_then(|t| t.trim().parse::<u32>().ok());
        }
        if std::time::Instant::now() >= deadline {
            eprintln!("pressroom: not restarted: work runs. Try again later or pass --wait-minutes.");
            for line in busy {
                eprintln!("  {line}");
            }
            return 1;
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    };
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
    };
    if cfg!(target_os = "macos") {
        let home = std::env::var("HOME").unwrap_or_default();
        let plist = format!("{home}/Library/LaunchAgents/{LABEL}.plist");
        if !Path::new(&plist).exists() {
            eprintln!("pressroom: no LaunchAgent at {plist}; this daemon is not run by launchd as {LABEL}");
            return 1;
        }
        let uid = std::fs::metadata(&home).map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(0);
        let domain = format!("gui/{uid}");
        // Not loaded is fine; anything else is reported by the bootstrap that follows.
        let _ = run("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
        if let Some(pid) = old_pid {
            for _ in 0..100 {
                if !lease::pid_alive(pid) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        match run("launchctl", &["bootstrap", &domain, &plist]) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!("pressroom: launchctl bootstrap failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                return 1;
            }
            Err(e) => {
                eprintln!("pressroom: cannot run launchctl: {e}");
                return 1;
            }
        }
    } else {
        match run("systemctl", &["--user", "restart", "pressroom"]) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!("pressroom: systemctl --user restart pressroom failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                return 1;
            }
            Err(e) => {
                eprintln!("pressroom: cannot run systemctl: {e}");
                return 1;
            }
        }
    }
    for _ in 0..200 {
        if let Ok(reply) = ask(layout, &obj(vec![("op", s("status"))])) {
            let pid = std::fs::read_to_string(layout.home.join("daemon.pid")).unwrap_or_default();
            if Some(pid.trim().parse::<u32>().unwrap_or(0)) != old_pid {
                println!(
                    "pressroom: daemon restarted: version {}, process {}",
                    reply.str("version").unwrap_or("?"),
                    pid.trim()
                );
                return 0;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    eprintln!("pressroom: the service manager started it, but no new daemon answered within 20 s");
    1
}
