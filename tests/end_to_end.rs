//! The real binary, a real daemon on a scratch home, real child processes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_pressroom");

struct Machine {
    home: PathBuf,
    daemon: Child,
}

impl Machine {
    /// A daemon on its own home in /tmp (a socket path must be short).
    fn start(name: &str, conf: &str) -> Machine {
        Machine::start_with(name, |_| conf.to_string())
    }
    /// The configuration is made from the home, for settings that name files in it.
    fn start_with(name: &str, conf: impl Fn(&Path) -> String) -> Machine {
        let home = PathBuf::from(format!("/tmp/pr-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("machine.conf"), conf(&home)).unwrap();
        let daemon = Machine::daemon(&home);
        let machine = Machine { home, daemon };
        machine.wait_until_up();
        machine
    }
    fn daemon(home: &Path) -> Child {
        let path = std::env::join_paths(
            std::iter::once(home.join("bin")).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ),
        ).unwrap();
        Command::new(BIN)
            .arg("daemon")
            .env("PATH", path)
            .env("PRESSROOM_TEST_CLEANER_SECS", "2")
            .env("PRESSROOM_TEST_ROOM", home.join("room"))
            .env("PRESSROOM_TEST_STEP", home.join("step"))
            .env("PRESSROOM_TEST_WRITERS", home.join("writers"))
            .env("PRESSROOM_HOME", home)
            .env("PRESSROOM_TEST_LOAD", "0")
            .env("PRESSROOM_TEST_REPORT_SECS", "1")
            .env("PRESSROOM_TEST_SENDER_SECS", "2")
            .env("SECRET_IN_THE_DAEMONS_ENV", "must-not-reach-the-sender")
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn wait_until_up(&self) {
        let until = Instant::now() + Duration::from_secs(10);
        while !self.cmd(&["status", "--json"]).status.success() {
            assert!(Instant::now() < until, "daemon did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// Kill the daemon as an upgrade does, and start another on the same home.
    fn restart(&mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        self.daemon = Machine::daemon(&self.home);
        self.wait_until_up();
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("PRESSROOM_HOME", &self.home)
            .env("PRESSROOM_HOLDER", "agent:test")
            // These tests may themselves run as a pressroom job; theirs are not part of it.
            .env_remove("PRESSROOM_JOB")
            // Outside any repository and toolchain, unless a test puts it in one (rule 29).
            .current_dir(&self.home)
            .env_remove("RUSTUP_TOOLCHAIN")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("PRESSROOM_LANE");
        c
    }
    fn cmd(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn status(&self) -> String {
        text(&self.cmd(&["status", "--json"]).stdout)
    }
    fn wait_for(&self, what: &str, test: impl Fn(&str) -> bool) {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let status = self.status();
            if test(&status) {
                return;
            }
            assert!(Instant::now() < until, "never saw: {what}\n{status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// Kills the processes listed in a file when dropped, whatever the file holds by then.
struct SpinnersIn(PathBuf);

impl Drop for SpinnersIn {
    fn drop(&mut self) {
        let listed = fs::read_to_string(&self.0).unwrap_or_default();
        drop(Spinners(listed.split_whitespace().map(str::to_string).collect()));
    }
}

/// Kills the listed processes when dropped, so a failed assertion leaves no spinner behind.
struct Spinners(Vec<String>);

impl Drop for Spinners {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = Command::new("kill").args(["-9", pid]).status();
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

const WORKER: &str =
    "kind = worker\nshare_away = 1\nmemory_reserve_gb = 0\ndisk_floor_gb = 0\ngrace_hours = 0\n";
/// A machine that offers one thread, whatever it has.
const ONE_THREAD: &str =
    "kind = worker\nshare_away = 0.001\nmemory_reserve_gb = 0\ndisk_floor_gb = 0\n";

#[test]
fn a_new_commit_supersedes_running_and_waiting_jobs_on_its_line() {
    let machine = Machine::start("supersede", ONE_THREAD);
    let line = "demo:trial";
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let c = "cccccccccccccccccccccccccccccccccccccccc";
    let start = |label, commit| {
        machine.command(&["run", "--threads", "1", "--label", label, "--line", line,
            "--commit", commit, "--", "sh", "-c", "touch \"$1\"; exec sleep 30", "sh", label])
            .stderr(Stdio::piped()).spawn().unwrap()
    };
    let first = start("first", a);
    machine.wait_for("first is running", |status| {
        status.contains(a) && machine.home.join("first").exists()
    });
    let waiting = start("waiting-for-a", a);
    machine.wait_for("same commit is queued", |status| {
        status.split_once("\"waiting\":").is_some_and(|(_, jobs)| {
            jobs.contains("waiting-for-a") && jobs.contains(a)
        })
    });
    let newest = start("newest", c);
    for job in [first, waiting] {
        let output = job.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(76), "{}", text(&output.stderr));
        assert!(text(&output.stderr).contains("superseded by cccccccc on demo:trial"));
    }
    assert!(!machine.home.join("waiting-for-a").exists());
    machine.wait_for("new commit is running", |status| {
        status.contains(c) && machine.home.join("newest").exists()
    });
    let replay = start("replayed-a", a).wait_with_output().unwrap();
    let stderr = text(&replay.stderr);
    assert!(
        replay.status.code() == Some(76) && stderr.contains("aaaaaaaa was replaced by cccccccc on demo:trial"),
        "replayed A exited {:?}: {stderr}", replay.status.code()
    );
    let stopped = machine.cmd(&["stop", "--line", line]);
    assert!(stopped.status.success(), "{}", text(&stopped.stderr));
    assert!(text(&stopped.stdout).contains("\"stopped\":[\"j-"), "{}", text(&stopped.stdout));
    let output = newest.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(76), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("stopped on demo:trial"));
    let events = fs::read_to_string(machine.home.join("events.log")).unwrap();
    assert_eq!(events.matches("\"event\":\"superseded\"").count(), 2, "{events}");
}

#[test]
fn a_job_runs_within_what_it_was_given() {
    let m = Machine::start("env", WORKER);
    let out = m.cmd(&[
        "run", "--threads", "2", "--lane", "demo", "--toolchain", "rust-1.99.1", "--",
        "sh", "-c", "echo $PRESSROOM_THREADS $CARGO_BUILD_JOBS $RUST_TEST_THREADS $MAKEFLAGS; echo $CARGO_TARGET_DIR",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some("2 2 2 -j2"));
    let target = lines.next().unwrap();
    assert!(
        target.ends_with("/lanes/demo/rust-1.99.1/0/target"),
        "{target}"
    );
    assert!(Path::new(target).parent().unwrap().is_dir());
    // Nothing is left behind. `run` can be gone a moment before the daemon reads its last line.
    m.wait_for("the job ended", |s| s.contains("\"running\":[]"));
    assert_eq!(text(&m.cmd(&["leases"]).stdout), "no live leases");
}

#[test]
fn exit_codes_pass_through() {
    let m = Machine::start("exit", WORKER);
    assert_eq!(
        m.cmd(&["run", "--", "sh", "-c", "exit 7"]).status.code(),
        Some(7)
    );
    assert_eq!(
        m.cmd(&["run", "--", "/no/such/program"]).status.code(),
        Some(127)
    );
    // A request the machine can never meet is refused, not queued.
    let out = m.cmd(&["run", "--memory-gb", "100000", "--", "true"]);
    assert_eq!(out.status.code(), Some(69));
    assert!(text(&out.stderr).contains("refused"));
    // Bad names never become paths.
    let out = m.cmd(&["run", "--lane", "../../etc", "--", "true"]);
    assert_eq!(out.status.code(), Some(69));
}

#[test]
fn no_daemon_means_no_run() {
    let home = format!("/tmp/pr-{}-none", std::process::id());
    let out = Command::new(BIN)
        .args(["run", "--", "true"])
        .env("PRESSROOM_HOME", &home)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(69));
    assert!(text(&out.stderr).contains("no pressroom daemon"));
}

#[test]
fn the_second_job_waits_for_the_first() {
    let m = Machine::start("queue", ONE_THREAD);
    let log = m.home.join("order.log");
    let script = format!(
        "echo start-$0 >> {0}; sleep 1; echo end-$0 >> {0}",
        log.display()
    );
    let first = m
        .command(&[
            "run",
            "--threads",
            "8",
            "--label",
            "first",
            "--",
            "sh",
            "-c",
            &script,
            "a",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("first running", |s| {
        s.contains("\"label\":\"first\"") && s.contains("\"usedThreads\":1")
    });
    let second = m
        .command(&[
            "run",
            "--threads",
            "8",
            "--label",
            "second",
            "--",
            "sh",
            "-c",
            &script,
            "b",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("second waiting with a reason", |s| {
        s.contains("\"waiting\":[{") && s.contains("1 of 1 offered threads in use")
    });
    let first = first.wait_with_output().unwrap();
    let second = second.wait_with_output().unwrap();
    assert!(first.status.success() && second.status.success());
    assert!(text(&first.stderr).contains("admitted on 1 threads (asked for 8)"));
    assert!(text(&second.stderr).contains("waiting: 1 of 1 offered threads in use"));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "start-a\nend-a\nstart-b\nend-b\n"
    );
}

#[test]
fn someone_waiting_goes_before_batch_work() {
    let m = Machine::start("class", ONE_THREAD);
    let log = m.home.join("order.log");
    let script = format!("echo $0 >> {}; sleep 0.5", log.display());
    let run = |label: &str, class: &str| {
        m.command(&[
            "run", "--class", class, "--label", label, "--", "sh", "-c", &script, label,
        ])
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
    };
    let a = run("holding", "batch");
    m.wait_for("holding running", |s| s.contains("\"usedThreads\":1"));
    let b = run("batch", "batch");
    m.wait_for("batch queued", |s| s.contains("\"label\":\"batch\""));
    let c = run("urgent", "waiting");
    m.wait_for("urgent queued", |s| s.contains("\"label\":\"urgent\""));
    for mut child in [a, b, c] {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "holding\nurgent\nbatch\n"
    );
}

#[test]
fn two_builds_at_once_get_two_lanes() {
    let m = Machine::start("lanes", WORKER);
    let spawn = || {
        m.command(&[
            "run",
            "--threads",
            "1",
            "--lane",
            "colophon",
            "--",
            "sh",
            "-c",
            "echo $PRESSROOM_LANE; sleep 1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
    };
    let (a, b) = (spawn(), spawn());
    let a = text(&a.wait_with_output().unwrap().stdout);
    let b = text(&b.wait_with_output().unwrap().stdout);
    assert_ne!(a, b);
    let mut ends: Vec<&str> = vec![a.rsplit('/').next().unwrap(), b.rsplit('/').next().unwrap()];
    ends.sort();
    assert_eq!(ends, ["0", "1"]);
    // Afterwards the first lane is free again and still warm.
    let again = m.cmd(&[
        "run",
        "--lane",
        "colophon",
        "--",
        "sh",
        "-c",
        "echo $PRESSROOM_LANE",
    ]);
    assert!(text(&again.stdout).ends_with("/colophon/default/0"));
}

#[test]
fn a_cleanup_tool_cannot_take_what_a_job_holds() {
    let m = Machine::start("clean", WORKER);
    let registry = m.home.join("outside/registry");
    fs::create_dir_all(&registry).unwrap();
    let registry = fs::canonicalize(&registry).unwrap();
    let lane0 = fs::canonicalize(&m.home)
        .unwrap()
        .join("lanes/colophon/default/0");

    let job = m
        .command(&[
            "run",
            "--lane",
            "colophon",
            "--lease",
            registry.to_str().unwrap(),
            "--lease-kind",
            "registry",
            "--label",
            "offline build",
            "--",
            "sleep",
            "30",
        ])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("job running", |s| {
        s.contains("offline build") && s.contains("\"usedThreads\":2")
    });

    // The lease files are there for a tool that only reads files.
    let files: Vec<_> = fs::read_dir(m.home.join("leases"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(files.len(), 2);
    let listed = text(&m.cmd(&["leases"]).stdout);
    assert!(
        listed.contains("registry (in-use)") && listed.contains(registry.to_str().unwrap()),
        "{listed}"
    );

    // The lane: leased. Its parent: holds something leased. The registry: outside the
    // managed folders, so never.
    for (path, why) in [
        (lane0.clone(), "leased by agent:test"),
        (
            lane0.parent().unwrap().to_path_buf(),
            "leased by agent:test",
        ),
        (registry.clone(), "outside the managed folders"),
    ] {
        let out = m.cmd(&["may-delete", path.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stdout).contains(why), "{}", text(&out.stdout));
        let out = m.cmd(&["delete-begin", path.to_str().unwrap()]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "delete-begin must refuse {path:?}"
        );
    }
    // A job's leases cannot be released from outside the job.
    let id = files[0]
        .file_name()
        .to_string_lossy()
        .trim_end_matches(".json")
        .to_string();
    assert_eq!(m.cmd(&["lease", "release", &id]).status.code(), Some(1));

    // The job's process dies without a word: its leases die with it.
    let mut job = job;
    job.kill().unwrap();
    job.wait().unwrap();
    m.wait_for("job gone", |s| {
        s.contains("\"running\":[]") && s.contains("\"leases\":[]")
    });
    assert_eq!(
        m.cmd(&["may-delete", lane0.to_str().unwrap()])
            .status
            .code(),
        Some(0)
    );

    // While a tool is removing lane 0, a new build is given lane 1, not lane 0.
    let begin = m.cmd(&[
        "delete-begin",
        "--holder",
        "tool:cleanup",
        lane0.to_str().unwrap(),
    ]);
    assert!(begin.status.success(), "{}", text(&begin.stderr));
    let delete_id = text(&begin.stdout);
    let out = m.cmd(&[
        "run",
        "--lane",
        "colophon",
        "--",
        "sh",
        "-c",
        "echo $PRESSROOM_LANE",
    ]);
    assert!(
        text(&out.stdout).ends_with("/colophon/default/1"),
        "{}",
        text(&out.stdout)
    );
    // And nobody can lease what is being removed.
    let out = m.cmd(&["lease", "add", lane0.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("being removed by tool:cleanup"));
    assert!(m.cmd(&["delete-end", &delete_id]).status.success());
    assert!(m
        .cmd(&["lease", "add", lane0.to_str().unwrap()])
        .status
        .success());
}

#[test]
fn a_declared_lease_holds_until_released() {
    let m = Machine::start("declare", WORKER);
    let tree = fs::canonicalize(&m.home)
        .unwrap()
        .join("scratch/worktree-a");
    fs::create_dir_all(&tree).unwrap();
    assert_eq!(
        m.cmd(&["may-delete", tree.to_str().unwrap()]).status.code(),
        Some(0)
    );
    let add = m.cmd(&[
        "lease",
        "add",
        "--kind",
        "worktree",
        "--ttl-hours",
        "1",
        tree.to_str().unwrap(),
    ]);
    assert!(add.status.success());
    let id = text(&add.stdout);
    assert_eq!(
        m.cmd(&["may-delete", tree.to_str().unwrap()]).status.code(),
        Some(1)
    );
    assert!(m.cmd(&["lease", "release", &id]).status.success());
    assert_eq!(
        m.cmd(&["may-delete", tree.to_str().unwrap()]).status.code(),
        Some(0)
    );
    // Kinds and paths are checked.
    assert_eq!(
        m.cmd(&["lease", "add", "--kind", "delete", tree.to_str().unwrap()])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(m.cmd(&["lease", "add", "/"]).status.code(), Some(1));
}

#[test]
fn a_leased_path_that_vanishes_is_the_machines_fault() {
    let m = Machine::start("vanish", WORKER);
    let registry = m.home.join("registry");
    fs::create_dir_all(&registry).unwrap();
    let script = format!("rm -rf {}; exit 101", registry.display());
    let out = m.cmd(&[
        "run",
        "--lease",
        registry.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        &script,
    ]);
    assert_eq!(out.status.code(), Some(75));
    let err = text(&out.stderr);
    assert!(
        err.contains("removed while this job held a lease") && err.contains("not of the code"),
        "{err}"
    );
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let events = fs::read_to_string(m.home.join("events.log")).unwrap_or_default();
        if events.contains("\"event\":\"leased_path_removed\"") {
            break;
        }
        assert!(Instant::now() < until, "{events}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Speak to the socket directly, one JSON line, and keep the connection.
fn raw(m: &Machine, line: &str) -> std::os::unix::net::UnixStream {
    use std::io::Write;
    // A burst of connections can be turned away for a moment; try again.
    let mut tries = 0;
    let mut stream = loop {
        match std::os::unix::net::UnixStream::connect(m.home.join("sock")) {
            Ok(stream) => break stream,
            Err(e) => {
                tries += 1;
                assert!(tries < 200, "cannot connect: {e}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    stream.write_all(line.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    stream
}

fn first_line(stream: std::os::unix::net::UnixStream) -> String {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut line)
        .unwrap();
    line
}

#[test]
fn a_client_that_stops_reading_does_not_hold_the_queue() {
    let m = Machine::start("stall", ONE_THREAD);
    let mut holding = m
        .command(&["run", "--label", "holding", "--", "sleep", "60"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("holding running", |s| s.contains("\"usedThreads\":1"));
    // Next in line: connected, never reads, never leaves.
    let stalled = raw(
        &m,
        r#"{"op":"run","holder":"agent:stalled","label":"stalled","threads":1}"#,
    );
    m.wait_for("stalled queued", |s| s.contains("\"label\":\"stalled\""));
    let behind = m
        .command(&["run", "--label", "behind", "--", "true"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("behind queued", |s| s.contains("\"label\":\"behind\""));
    // Every change makes the daemon write to the stalled client. Keep making changes
    // until its buffer is full and the daemon, unable to tell it anything, drops it from
    // the line while it is still connected. How many changes that takes depends on the
    // system's socket buffers and on how many changes one write covers, so count on
    // neither: go on until it has happened.
    let until = Instant::now() + Duration::from_secs(40);
    while m.status().contains("\"label\":\"stalled\"") {
        assert!(
            Instant::now() < until,
            "a client that stopped reading is still in the line:\n{}",
            m.status()
        );
        for _ in 0..200 {
            drop(raw(&m, r#"{"op":"release","id":"zz"}"#));
        }
    }
    // The place frees: the one behind runs, not the stalled one.
    holding.kill().unwrap();
    holding.wait().unwrap();
    let mut behind = behind;
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = behind.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < until,
            "still queued behind a stalled client:\n{}",
            m.status()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(stalled);
}

#[test]
fn waiting_work_rejoins_the_line_when_the_daemon_is_replaced() {
    let mut m = Machine::start("rejoin", ONE_THREAD);
    let mut holding = m
        .command(&["run", "--label", "holding", "--", "sleep", "5"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("holding running", |s| s.contains("\"usedThreads\":1"));
    let behind = m
        .command(&["run", "--label", "behind", "--", "echo", "ran"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("behind queued", |s| s.contains("\"label\":\"behind\""));
    m.restart();
    // The one that was waiting did not fail: it joined the new daemon's line and ran.
    let out = behind.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ran");
    assert!(
        text(&out.stderr).contains("rejoining"),
        "{}",
        text(&out.stderr)
    );
    // The one that was running was not disturbed.
    assert!(holding.wait().unwrap().success());
}

#[test]
fn a_restart_keeps_the_line_and_every_job_completes() {
    let mut m = Machine::start("keepline", ONE_THREAD);
    let log = m.home.join("order.log");
    let script = format!("echo $0 >> {}; sleep 0.3", log.display());
    let mut holding = m
        .command(&["run", "--label", "holding", "--", "sh", "-c", "sleep 3; echo holding >> $0", log.to_str().unwrap()])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("holding running", |s| s.contains("\"usedThreads\":1"));
    let mut waiting = Vec::new();
    for label in ["w1", "w2", "w3", "w4"] {
        waiting.push(
            m.command(&["run", "--label", label, "--", "sh", "-c", &script, label])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        m.wait_for("queued", |s| s.contains(&format!("\"label\":\"{label}\"")));
    }
    // What `pressroom service restart` does once nothing runs, done here with work running.
    m.restart();
    for child in waiting {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(text(&out.stderr).contains("rejoining"), "{}", text(&out.stderr));
    }
    assert!(holding.wait().unwrap().success());
    // The four kept their order across the restart; the running one was not disturbed.
    let order = fs::read_to_string(&log).unwrap();
    let waited: Vec<&str> = order.lines().filter(|l| l.starts_with('w')).collect();
    assert_eq!(waited, ["w1", "w2", "w3", "w4"], "{order}");
    assert!(order.lines().any(|l| l == "holding"), "{order}");
}

#[test]
fn dot_dot_through_a_link_is_not_a_way_out() {
    let m = Machine::start("dotdot", WORKER);
    let home = fs::canonicalize(&m.home).unwrap();
    fs::create_dir_all(home.join("outside/deep")).unwrap();
    fs::create_dir_all(home.join("outside/victim")).unwrap();
    std::os::unix::fs::symlink(home.join("outside/deep"), home.join("scratch/link")).unwrap();
    let sneaky = home.join("scratch/link/../victim");
    let out = m.cmd(&["may-delete", sneaky.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(text(&out.stdout).contains("outside the managed folders"));
    assert_eq!(
        m.cmd(&["delete-begin", sneaky.to_str().unwrap()])
            .status
            .code(),
        Some(1)
    );
    // And a lease taken that way protects the real place.
    assert!(m
        .cmd(&["lease", "add", sneaky.to_str().unwrap()])
        .status
        .success());
    assert!(
        text(&m.cmd(&["leases"]).stdout).contains(home.join("outside/victim").to_str().unwrap())
    );
}

#[test]
fn a_build_waits_while_its_lanes_are_being_removed() {
    let m = Machine::start("lanewait", WORKER);
    let base = fs::canonicalize(&m.home).unwrap().join("lanes/del/T");
    fs::create_dir_all(base.join("0")).unwrap();
    // Leases held by live processes used to make this take most of a minute.
    for i in 0..10 {
        let dir = fs::canonicalize(&m.home)
            .unwrap()
            .join(format!("scratch/held-{i}"));
        let pid = std::process::id().to_string();
        assert!(m
            .cmd(&["lease", "add", "--pid", &pid, dir.to_str().unwrap()])
            .status
            .success());
    }
    let begin = m.cmd(&["delete-begin", base.to_str().unwrap()]);
    assert!(begin.status.success(), "{}", text(&begin.stderr));
    let started = Instant::now();
    let job = m
        .command(&[
            "run",
            "--lane",
            "del",
            "--toolchain",
            "T",
            "--label",
            "lane job",
            "--",
            "true",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("waiting on the removal", |s| {
        s.contains("is being removed by")
    });
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the daemon stalled"
    );
    assert!(m
        .cmd(&["delete-end", &text(&begin.stdout)])
        .status
        .success());
    let out = job.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn only_a_removal_is_blamed_on_the_machine() {
    let m = Machine::start("blame", WORKER);
    // A leased path that was never there is not a removal.
    let out = m.cmd(&[
        "run",
        "--lease",
        "/nonexistent-pressroom-test",
        "--",
        "sh",
        "-c",
        "exit 3",
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert!(!text(&out.stderr).contains("removed while"));
    // A command that could not be started is 127, whatever it leased.
    let out = m.cmd(&[
        "run",
        "--lease",
        "/nonexistent-pressroom-test",
        "--",
        "/no/such/program",
    ]);
    assert_eq!(out.status.code(), Some(127));
    // A script over several lines needs no label.
    let out = m.cmd(&["run", "--", "sh", "-c", "true\n\ttrue"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // A command ended by a signal reports it.
    let out = m.cmd(&["run", "--", "sh", "-c", "kill -9 $$"]);
    assert_eq!(out.status.code(), Some(137));
    // Wrong arguments are 64, not a refusal.
    assert_eq!(
        m.cmd(&["run", "--class", "bogus", "--", "true"])
            .status
            .code(),
        Some(64)
    );
}

#[test]
fn bad_requests_are_refused_in_words() {
    let m = Machine::start("strict", WORKER);
    for bad in [
        r#"{"op":"run","threads":-1}"#,
        r#"{"op":"run","threads":"8"}"#,
        r#"{"op":"run","threads":1.5}"#,
        r#"{"op":"run","threads":0}"#,
        r#"{"op":"run","memoryGb":"lots"}"#,
        r#"{"op":"run","diskGb":"lots"}"#,
        r#"{"op":"run","class":7}"#,
        r#"{"op":"run","lane":"colophon"}"#,
        r#"{"op":"run","leases":"/x"}"#,
        r#"{"op":"run","pid":999999999}"#,
        r#"{"op":"run","threads":1,"threads":2}"#,
        r#"{"op":"run","holder":["agent:a"]}"#,
        r#"{"op":"nonsense"}"#,
        "not json",
    ] {
        let reply = first_line(raw(&m, bad));
        assert!(
            reply.contains("\"state\":\"refused\"") && reply.contains("\"reason\""),
            "{bad} -> {reply}"
        );
    }
    assert!(m.status().contains("\"running\":[]"));
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert!(
        events.matches("\"event\":\"refused\"").count() >= 9,
        "{events}"
    );
}

#[test]
fn a_long_lease_keeps_its_length_and_a_longer_one_is_refused() {
    let m = Machine::start("long-lease", WORKER);
    let tree = fs::canonicalize(&m.home).unwrap().join("scratch/kept");
    fs::create_dir_all(&tree).unwrap();
    let path = tree.to_str().unwrap();
    // Ten years, as a claim on a CI cache asks: never shortened.
    let add = m.cmd(&["lease", "add", "--kind", "build", "--ttl-hours", "87600", "--json", path]);
    assert!(add.status.success(), "{}", text(&add.stderr));
    let reply = text(&add.stdout);
    let expires: u64 = reply.split("\"expires\":").nth(1).unwrap()
        .trim_end_matches('}').trim().parse().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert!(expires >= now + 3649 * 86400, "{reply}");
    // Longer than ten years is refused in words, not quietly cut.
    let longer = m.cmd(&["lease", "add", "--kind", "build", "--ttl-hours", "90000", path]);
    assert_eq!(longer.status.code(), Some(1));
    assert!(text(&longer.stderr).contains("3650 days"), "{}", text(&longer.stderr));
    // The daemon says which version it is, so tools can tell an old one from a new one.
    assert!(m.status().contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))));
}

#[test]
fn one_daemon_per_home() {
    let m = Machine::start("twice", WORKER);
    let second = Command::new(BIN)
        .arg("daemon")
        .env("PRESSROOM_HOME", &m.home)
        .output()
        .unwrap();
    assert!(!second.status.success());
    assert!(text(&second.stderr).contains("already running"));
    // A login agent asks it to leave a running daemon be, and gets success, not a retry.
    let polite = Command::new(BIN)
        .args(["daemon", "--if-not-running"])
        .env("PRESSROOM_HOME", &m.home)
        .output()
        .unwrap();
    assert!(polite.status.success(), "{}", text(&polite.stderr));
    assert!(text(&polite.stderr).contains("already running"));
    assert!(
        m.cmd(&["status"]).status.success(),
        "the first daemon still answers"
    );
}

#[test]
fn a_live_daemon_is_never_replaced() {
    let m = Machine::start("unreachable", WORKER);
    let pid = fs::read_to_string(m.home.join("daemon.pid")).unwrap();
    // The newcomer cannot reach the socket, as from inside a sandbox, and the pid file is old.
    fs::remove_file(m.home.join("sock")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(6));
    let newcomer = Command::new(BIN)
        .args(["daemon", "--if-not-running"])
        .env("PRESSROOM_HOME", &m.home)
        .output()
        .unwrap();
    assert!(newcomer.status.success(), "{}", text(&newcomer.stderr));
    assert!(text(&newcomer.stderr).contains("already running"));
    assert_eq!(fs::read_to_string(m.home.join("daemon.pid")).unwrap(), pid, "the pid file is kept");
    assert!(!m.home.join("sock").exists(), "the newcomer did not open a socket of its own");
}

/// A stand-in for Galley's sender: it keeps its arguments, its environment and the report it was
/// given, and exits as told by the file `exit` beside it (0 when absent).
fn fake_sender(dir: &Path) -> PathBuf {
    let script = dir.join("sender.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nd={d}\necho \"$@\" > $d/args\nenv > $d/env\ncat > $d/report.tmp && mv $d/report.tmp $d/report\n\
             n=$(cat $d/count 2>/dev/null || echo 0); echo $((n+1)) > $d/count\n\
             if [ -f $d/slow ]; then sleep $(cat $d/slow); fi\n\
             if [ -f $d/exit ]; then echo authorization_denied >&2; exit $(cat $d/exit); fi\n",
            d = dir.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn galley_conf(home: &Path) -> String {
    let out = home.join("out");
    fs::create_dir_all(&out).unwrap();
    format!(
        "{WORKER}galley = https://galley.example.test\ngalley_credential = {}\ngalley_sender = {}\n",
        home.join("identity.json").display(),
        fake_sender(&out).display()
    )
}

fn wait_file(path: &Path, test: impl Fn(&str) -> bool) -> String {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let found = fs::read_to_string(path).unwrap_or_default();
        if test(&found) {
            return found;
        }
        assert!(
            Instant::now() < until,
            "never saw what was wanted in {}:\n{found}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_report_goes_out_through_the_sender_on_a_timer() {
    let m = Machine::start_with("report", galley_conf);
    let out = m.home.join("out");
    // A job is running and a lease is held while a report is made.
    let mut job = m
        .command(&[
            "run",
            "--threads",
            "1",
            "--lane",
            "demo",
            "--label",
            "cargo test",
            "--",
            "sleep",
            "5",
        ])
        .spawn()
        .unwrap();
    let report = wait_file(&out.join("report"), |r| r.contains("cargo test"));
    let _ = job.wait();

    assert!(
        report.starts_with("{\"v\":\"pressroom.report/1\""),
        "{report}"
    );
    for field in [
        "\"measuredAt\":",
        "\"name\":",
        "\"kind\":\"worker\"",
        "\"os\":",
        "\"arch\":",
        "\"threads\":",
        "\"memoryBytes\":",
        "\"offeredThreads\":",
        "\"offeredMemoryBytes\":",
        "\"usedThreads\":1",
        "\"usedMemoryBytes\":",
        "\"personPresent\":false",
        "\"loadHundredths\":0",
        "\"outsideThreads\":0",
        "\"diskFreeBytes\":",
        "\"diskFloorBytes\":0",
        "\"toolchains\":[",
        "\"holder\":\"agent:test\"",
        "\"class\":\"batch\"",
        "\"forSecs\":",
        "\"waiting\":[]",
        "\"kind\":\"cache\"",
        "\"mode\":\"in-use\"",
        "\"unreadableLeases\":0",
    ] {
        assert!(report.contains(field), "{field} missing from {report}");
    }
    // Whole numbers only, and nothing the contract leaves out.
    for absent in [
        "\"pid\"",
        "\"lane\"",
        "\"managed\"",
        "\"lanePath\"",
        "\"load1\"",
        "Gb\"",
    ] {
        assert!(!report.contains(absent), "{absent} in {report}");
    }
    assert!(
        !report.split([',', ':']).any(|part| {
            let p = part.trim_end_matches(['}', ']']);
            p.parse::<f64>().is_ok() && p.contains('.')
        }),
        "a fractional number in {report}"
    );

    // The sender is told where and as whom, by paths only, with nothing else in its environment.
    let args = fs::read_to_string(out.join("args")).unwrap();
    assert_eq!(
        args.trim(),
        format!(
            "--origin https://galley.example.test --identity {}",
            m.home.join("identity.json").display()
        )
    );
    let env = fs::read_to_string(out.join("env")).unwrap();
    assert!(!env.contains("must-not-reach-the-sender"), "{env}");
    assert!(!env.contains("PRESSROOM_HOME"), "{env}");
    for line in env.lines() {
        let key = line.split('=').next().unwrap();
        assert!(
            ["PATH", "HOME", "PWD", "SHLVL", "_", "OLDPWD"].contains(&key),
            "{line}"
        );
    }

    // On a timer: more reports follow without anything asking.
    let count = |m: &Machine| -> u32 {
        fs::read_to_string(m.home.join("out/count"))
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0)
    };
    let seen = count(&m);
    wait_file(&out.join("count"), |c| {
        c.trim().parse::<u32>().unwrap_or(0) >= seen + 2
    });
}

#[test]
fn a_refused_report_is_written_once_and_the_machine_carries_on() {
    let m = Machine::start_with("refused", galley_conf);
    let out = m.home.join("out");
    wait_file(&out.join("count"), |c| !c.trim().is_empty());
    fs::write(out.join("exit"), "1").unwrap();
    let start = fs::read_to_string(out.join("count"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    wait_file(&out.join("count"), |c| {
        c.trim().parse::<u32>().unwrap_or(0) >= start + 3
    });
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    let failed: Vec<&str> = events
        .lines()
        .filter(|l| l.contains("report_failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{events}");
    assert!(
        failed[0].contains("\"exit\":1") && failed[0].contains("authorization_denied"),
        "{events}"
    );
    // Work is still admitted while reports fail.
    assert!(m.cmd(&["run", "--", "true"]).status.success());
    // Back to accepted: one line says so.
    fs::remove_file(out.join("exit")).unwrap();
    wait_file(&m.home.join("events.log"), |e| e.contains("report_sent"));
}

#[test]
fn without_galley_settings_nothing_is_sent_and_half_set_ones_stop_the_daemon() {
    // None of the three: the daemon works and runs no sender.
    let m = Machine::start("quiet", WORKER);
    assert!(m.cmd(&["run", "--", "true"]).status.success());
    std::thread::sleep(Duration::from_millis(1500));
    let events = fs::read_to_string(m.home.join("events.log")).unwrap_or_default();
    assert!(!events.contains("report_"), "{events}");

    // One or two of the three: the daemon refuses to start.
    let home = PathBuf::from(format!("/tmp/pr-{}-half", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("machine.conf"),
        "galley = https://galley.example.test\n",
    )
    .unwrap();
    let out = Command::new(BIN)
        .arg("daemon")
        .env("PRESSROOM_HOME", &home)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("set all three or none"),
        "{}",
        text(&out.stderr)
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_slow_or_stuck_sender_neither_holds_the_daemon_nor_moves_the_timetable() {
    let m = Machine::start_with("slow", galley_conf);
    let out = m.home.join("out");
    let count = || -> u32 {
        fs::read_to_string(out.join("count"))
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0)
    };
    wait_file(&out.join("count"), |c| !c.trim().is_empty());
    // A send that takes 0.6 s of each 1 s tick: still one report a tick, not one every 1.6 s.
    fs::write(out.join("slow"), "0.6").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let before = count();
    std::thread::sleep(Duration::from_millis(6200));
    let sent = count() - before;
    assert!(sent >= 6, "only {sent} reports in 6.2 s");

    // A sender that never finishes is killed at its deadline and recorded once; work goes on.
    fs::write(out.join("slow"), "30").unwrap();
    let events = wait_file(&m.home.join("events.log"), |e| {
        e.contains("did not finish in time")
    });
    assert_eq!(events.matches("report_failed").count(), 1, "{events}");
    assert!(m.cmd(&["run", "--", "true"]).status.success());
    fs::remove_file(out.join("slow")).unwrap();
    wait_file(&m.home.join("events.log"), |e| e.contains("report_sent"));
}

#[test]
fn the_person_can_hold_the_machine_and_give_it_back() {
    let m = Machine::start("person", ONE_THREAD);
    let threads = |status: &str| -> String {
        let at = status.find("\"offeredThreads\":").unwrap() + 17;
        status[at..].split(',').next().unwrap().to_string()
    };
    assert_eq!(threads(&m.status()), "1");
    assert!(m.status().contains("\"personSays\":null"));

    // Hold: nothing new starts, and the wait says why.
    let out = m.cmd(&["person", "hold", "--minutes", "30", "--holder", "user:test"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let status = m.status();
    assert!(
        status.contains("\"personSays\":{\"mode\":\"hold\",\"holder\":\"user:test\""),
        "{status}"
    );
    assert_eq!(threads(&status), "0");
    let job = m
        .command(&[
            "run",
            "--threads",
            "1",
            "--memory-gb",
            "0",
            "--class",
            "waiting",
            "--",
            "true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("the job held", |s| {
        s.contains("asked for the whole machine")
    });
    assert!(m.status().contains("\"running\":[]"));

    // Auto: back to what is measured, and the held job runs.
    let out = m.cmd(&["person", "auto"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let done = job.wait_with_output().unwrap();
    assert!(done.status.success(), "{}", text(&done.stderr));
    assert!(
        text(&done.stderr).contains("whole machine"),
        "it was told why it waited"
    );
    assert!(m.status().contains("\"personSays\":null"));

    // Give: every thread on the machine, more than the owner's away share.
    let out = m.cmd(&["person", "give", "--minutes", "60"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let status = m.status();
    let all = status
        .split("\"threads\":")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(threads(&status), all, "{status}");
    assert!(status.contains("\"personPresent\":false"));

    // What the person says is checked like everything else.
    for bad in [
        r#"{"op":"person-says","mode":"sleep","forSecs":600}"#,
        r#"{"op":"person-says","mode":"hold"}"#,
        r#"{"op":"person-says","mode":"hold","forSecs":10}"#,
        r#"{"op":"person-says","mode":"hold","forSecs":"600"}"#,
        r#"{"op":"person-says","mode":"give","forSecs":99999999}"#,
        r#"{"op":"person-says","mode":"auto","forSecs":600}"#,
        r#"{"op":"person-says","mode":"hold","forSecs":600,"holder":7}"#,
    ] {
        let reply = first_line(raw(&m, bad));
        assert!(reply.contains("\"state\":\"refused\""), "{bad} -> {reply}");
    }
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert_eq!(
        events.matches("\"event\":\"person_says\"").count(),
        3,
        "{events}"
    );
}

/// A shell script that runs `n` busy loops for about `secs` seconds of wall time, then
/// prints the processor seconds its children used, from the shell's `times`.
fn spinner(n: u32, secs: u32) -> String {
    format!(
        "pids=; i=0; while [ $i -lt {n} ]; do (while :; do :; done) & pids=\"$pids $!\"; i=$((i+1)); done; \
         sleep {secs}; kill $pids; wait 2>/dev/null; times"
    )
}

/// Processor seconds of the children, from the second line of `times`: `0m31.52s 0m0.10s`.
fn children_cpu(stdout: &str) -> f64 {
    let line = stdout.lines().last().unwrap_or("");
    line.split_whitespace()
        .map(|part| {
            let (m, s) = part
                .trim_end_matches('s')
                .split_once('m')
                .unwrap_or(("0", "0"));
            m.parse::<f64>().unwrap_or(0.0) * 60.0 + s.parse::<f64>().unwrap_or(0.0)
        })
        .sum()
}

/// Run a job asking for one thread that spins eight, and say how many threads' worth of
/// processor it used over its life, what it was told, and what the log says.
fn spin_eight_on_one(m: &Machine) -> (f64, String, String) {
    let started = Instant::now();
    let out = m.cmd(&[
        "run",
        "--threads",
        "1",
        "--class",
        "waiting",
        "--",
        "sh",
        "-c",
        &spinner(8, 4),
    ]);
    let wall = started.elapsed().as_secs_f64();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let cpu = children_cpu(&text(&out.stdout));
    assert!(cpu > 0.5, "the spinner did not spin: {}", text(&out.stdout));
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    (cpu / wall, text(&out.stderr), events)
}

#[test]
fn a_job_asking_for_one_thread_and_spinning_eight_is_held_to_one() {
    // By the best means here: a systemd scope on Linux where the cpu controller is
    // delegated, else by stopping and continuing it.
    let m = Machine::start("hold", WORKER);
    let (threads, stderr, events) = spin_eight_on_one(&m);
    assert!(
        threads < 1.5,
        "used {threads:.2} threads on a grant of 1\n{stderr}"
    );
    assert!(stderr.contains("held to 1 and runs slower"), "{stderr}");
    assert!(events.contains("\"event\":\"held\""), "{events}");
    let ended = events
        .lines()
        .find(|l| l.contains("\"event\":\"ended\""))
        .unwrap();
    assert!(!ended.contains("\"heldSecs\":0"), "{ended}");
    // On Linux, by a scope wherever systemd will make one that holds; elsewhere by stopping.
    let means = if scope_here() { "scope" } else { "stop" };
    assert!(ended.contains(&format!("\"means\":\"{means}\"")), "{ended}");
}

/// Whether `systemd-run --user --scope` makes a scope here with the cpu controller.
fn scope_here() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let mut probe = Command::new("systemd-run");
    probe.args([
        "--user",
        "--scope",
        "--quiet",
        "--expand-environment=no",
        "-p",
        "CPUQuota=100%",
        "--",
        "/bin/sh",
        "-c",
        "cat \"/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/cpu.max\"",
    ]);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        let uid = text(&Command::new("id").arg("-u").output().unwrap().stdout);
        probe.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
    }
    probe
        .output()
        .is_ok_and(|out| text(&out.stdout).starts_with("100000 "))
}

#[test]
fn held_by_stopping_where_that_is_the_means() {
    // The means macOS has, forced here so it is tested on Linux too.
    let m = Machine::start("stop", &format!("{WORKER}cap = stop\n"));
    let (threads, stderr, _) = spin_eight_on_one(&m);
    assert!(
        threads < 1.5,
        "used {threads:.2} threads on a grant of 1\n{stderr}"
    );
}

#[test]
fn use_is_measured_and_shown_against_the_grant() {
    let m = Machine::start("measure", &format!("{WORKER}cap = measure\n"));
    let job = m
        .command(&[
            "run",
            "--threads",
            "1",
            "--label",
            "greedy",
            "--",
            "sh",
            "-c",
            &spinner(4, 6),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Measured, charged and flagged, not held (rule 24).
    m.wait_for("the job measured over its grant", |s| {
        s.contains("\"over\":true") && s.contains("\"means\":\"measure\"")
    });
    let status = m.status();
    let used: f64 = status
        .split("\"useThreads\":")
        .nth(1)
        .and_then(|rest| rest.split([',', '}']).next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    assert!(used > 2.0, "{status}");
    let charged: f64 = status
        .split("\"usedThreads\":")
        .nth(1)
        .and_then(|rest| rest.split([',', '}']).next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    assert!(
        charged >= used.round() - 0.01,
        "charged {charged} for {used}\n{status}"
    );
    let out = job.wait_with_output().unwrap();
    assert!(
        text(&out.stderr).contains("does not hold them"),
        "{}",
        text(&out.stderr)
    );
    let cpu = children_cpu(&text(&out.stdout));
    assert!(cpu > 8.0, "it was held although cap = measure: {cpu}");
}

#[test]
fn a_run_inside_a_job_is_part_of_it() {
    // The outer job takes every thread offered. A build it starts through pressroom does
    // not wait for the machine, and gets no more than the outer job has (rule 26).
    let m = Machine::start("within", ONE_THREAD);
    let inner = format!(
        "{BIN} run --threads 8 --label inner --lane demo -- sh -c 'echo inner $PRESSROOM_THREADS; echo $CARGO_TARGET_DIR'"
    );
    let out = m
        .command(&[
            "run",
            "--threads",
            "8",
            "--label",
            "outer",
            "--",
            "sh",
            "-c",
            &inner,
        ])
        .env("PRESSROOM_HOME", &m.home)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("inner 1"), "{stdout}");
    assert!(stdout.contains("/lanes/demo/"), "{stdout}");
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    let outer = events
        .lines()
        .find(|l| l.contains("\"label\":\"outer\""))
        .and_then(|l| l.split("\"job\":\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap()
        .to_string();
    assert!(
        events.contains(&format!("\"within\":\"{outer}\"")),
        "{events}"
    );
    // A PRESSROOM_JOB that names no running job is ignored.
    let out = m
        .command(&["run", "--", "sh", "-c", "echo $PRESSROOM_THREADS"])
        .env("PRESSROOM_JOB", "j-1-1")
        .env("PRESSROOM_JOB_PID", std::process::id().to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn one_emulator_or_simulator_at_a_time() {
    let m = Machine::start("device", WORKER);
    let first = m
        .command(&["run", "--device", "--label", "emulator", "--", "sleep", "3"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("the emulator running", |s| s.contains("\"devicesInUse\":1"));
    let second = m
        .command(&["run", "--device", "--label", "simulator", "--", "true"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("the simulator waiting for the slot", |s| {
        s.contains("device slot is taken") && s.contains("(emulator)")
    });
    // Work that needs no device does not wait behind it.
    let out = m.cmd(&["run", "--", "true"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(first.wait_with_output().unwrap().status.success());
    let out = second.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        text(&out.stderr).contains("device slot"),
        "{}",
        text(&out.stderr)
    );

    let none = Machine::start("nodevice", &format!("{WORKER}device_slots = 0\n"));
    let out = none.cmd(&["run", "--device", "--", "true"]);
    assert_eq!(out.status.code(), Some(69));
    assert!(text(&out.stderr).contains("device_slots = 0"));
}

#[test]
fn a_killed_run_leaves_nothing_stopped() {
    let m = Machine::start("killed", &format!("{WORKER}cap = stop\n"));
    let pids = m.home.join("pids");
    let script = format!(
        // They ignore the hang-up the system sends a stopped group left without its parent,
        // so they must be found running, not stopped.
        "trap '' HUP; echo $$ >> {0}; i=0; while [ $i -lt 4 ]; do (while :; do :; done) & echo $! >> {0}; i=$((i+1)); done; wait",
        pids.display()
    );
    // Armed before anything can fail: a panic (a slow machine missing "the job held") drops the
    // machine, which removes its home and this file, and would leave the spinners running.
    let _guard = SpinnersIn(pids.clone());
    let mut run = m
        .command(&["run", "--threads", "1", "--", "sh", "-c", &script])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("the job held", |s| s.contains("\"held\":true"));
    run.kill().unwrap();
    run.wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let spinners = fs::read_to_string(&pids).unwrap();
    let pids: Vec<&str> = spinners.split_whitespace().collect();
    // Look a few times: none is left stopped (rule 28).
    for _ in 0..5 {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pids.join(",")])
            .output()
            .unwrap();
        let states = text(&out.stdout);
        assert!(!states.is_empty() && !states.contains('T'), "{states}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Processor seconds from `ps -o time=`: `[[dd-]hh:]mm:ss[.xx]`.
fn ps_time(text: &str) -> f64 {
    text.split_whitespace()
        .map(|t| {
            let (days, rest) = t.split_once('-').unwrap_or(("0", t));
            let secs: f64 = rest.split(':').fold(0.0, |acc, part| {
                acc * 60.0 + part.parse::<f64>().unwrap_or(0.0)
            });
            days.parse::<f64>().unwrap_or(0.0) * 86400.0 + secs
        })
        .sum()
}

#[test]
fn a_tool_that_runs_commands_in_groups_of_their_own_is_still_held() {
    // As Codex does: each command in a process group of its own, and inside it, spinners
    // that fork twice so their parent is gone at once. They are the job's all the same.
    if Command::new("perl")
        .arg("-e1")
        .status()
        .map_or(true, |s| !s.success())
    {
        eprintln!("no perl here; skipped");
        return;
    }
    for cap in ["hold", "stop"] {
        let m = Machine::start(&format!("groups-{cap}"), &format!("{WORKER}cap = {cap}\n"));
        let pids = m.home.join("pids");
        let script = format!(
            r#"setpgrp(0,0); open(my $f, ">", "{0}"); my @p;
               for (1..4) {{ pipe(my $r, my $w); if (!fork) {{ if (my $k = fork) {{ print $w "$k\n"; exit }} 1 while 1 }}
                 close $w; my $k = <$r>; chomp $k; push @p, $k; waitpid(-1, 0) }}
               print $f join(" ", @p); close $f; sleep 5;
               print `ps -o time= -p @{{[join(",", @p)]}}`; kill "KILL", @p;"#,
            pids.display()
        );
        // The tool is the job's first process; the command runs one level down.
        let out = m.cmd(&[
            "run",
            "--threads",
            "1",
            "--",
            "sh",
            "-c",
            "perl -e \"$1\"; exit $?",
            "sh",
            &script,
        ]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let used = ps_time(&text(&out.stdout));
        // Four spinners for five seconds would be twenty seconds unheld.
        assert!(
            used > 0.5 && used < 9.0,
            "{cap}: the spinners used {used:.1}s in 5s\n{}",
            text(&out.stdout)
        );
        assert!(
            text(&out.stderr).contains("held to 1"),
            "{cap}: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn a_run_left_behind_by_its_job_becomes_a_job_of_its_own() {
    // The outer command starts a build through pressroom in the background and ends at
    // once. The build must not go on unheld and uncharged (rule 26).
    let m = Machine::start("orphan", &format!("{WORKER}cap = stop\n"));
    let timed = m.home.join("times");
    let inner = format!(
        "{BIN} run --threads 1 --label inner -- sh -c '{} > {}' &",
        spinner(4, 4),
        timed.display()
    );
    let started = Instant::now();
    let out = m
        .command(&[
            "run",
            "--threads",
            "8",
            "--label",
            "outer",
            "--",
            "sh",
            "-c",
            &inner,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    let times = wait_file(&timed, |t| t.lines().count() >= 2);
    let wall = started.elapsed().as_secs_f64();
    let threads = children_cpu(&times) / wall;
    assert!(stderr.contains("now a job of its own"), "{stderr}");
    assert!(
        threads < 1.6,
        "the left-behind build used {threads:.2} threads on 1\n{stderr}"
    );
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert!(events.contains("\"event\":\"on_its_own\""), "{events}");
}

#[test]
fn a_killed_run_leaves_no_group_of_its_job_stopped() {
    // A second process group whose parent lives is not hung up by the system when `run`
    // dies; only the daemon continues it (rule 28).
    if Command::new("perl")
        .arg("-e1")
        .status()
        .map_or(true, |s| !s.success())
    {
        eprintln!("no perl here; skipped");
        return;
    }
    let m = Machine::start("killed2", &format!("{WORKER}cap = stop\n"));
    let pids = m.home.join("pids");
    let script = format!(
        r#"$SIG{{HUP}} = "IGNORE"; setpgrp(0,0); open(my $f, ">", "{0}"); my @p;
           for (1..3) {{ my $k = fork; if (!$k) {{ 1 while 1 }} push @p, $k }}
           print $f join(" ", @p, $$); close $f; sleep 60;"#,
        pids.display()
    );
    let mut run = m
        .command(&[
            "run",
            "--threads",
            "1",
            "--",
            "sh",
            "-c",
            "trap '' HUP; perl -e \"$1\"",
            "sh",
            &script,
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for("the job held", |s| s.contains("\"held\":true"));
    run.kill().unwrap();
    run.wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let listed = fs::read_to_string(&pids).unwrap();
    let pids: Vec<&str> = listed.split_whitespace().collect();
    let guard = Spinners(pids.iter().map(|p| p.to_string()).collect());
    let mut states = String::new();
    for _ in 0..5 {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pids.join(",")])
            .output()
            .unwrap();
        states = text(&out.stdout);
        if !states.contains('T') {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(guard);
    assert!(
        !states.is_empty() && !states.contains('T'),
        "left stopped: {states}"
    );
}

/// A git repository at `dir` with an `origin` remote, if one is named.
fn git_repo(dir: &Path, origin: Option<&str>) {
    fs::create_dir_all(dir).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    if let Some(url) = origin {
        git(&["remote", "add", "origin", url]);
    }
}

/// A folder of stand-in programs to put first on PATH.
fn stand_ins(dir: &Path, programs: &[(&str, &str)]) -> String {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).unwrap();
    for (name, script) in programs {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    format!("{}:/usr/bin:/bin", dir.display())
}

#[test]
fn every_spelling_of_a_toolchain_is_one_lane() {
    let m = Machine::start("spell", WORKER);
    let lane_of = |toolchain: &str| {
        let out = m.cmd(&[
            "run",
            "--lane",
            "demo",
            "--toolchain",
            toolchain,
            "--",
            "sh",
            "-c",
            "echo $PRESSROOM_LANE",
        ]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };
    let (first, said) = lane_of("rust-1.99.1");
    assert!(first.ends_with("/lanes/demo/rust-1.99.1/0"), "{first}");
    assert!(
        !said.contains("using lane"),
        "the canonical name needs no note: {said}"
    );
    for spelling in [
        "1.99.1",
        "1.99.1-aarch64-apple-darwin",
        "rust-1.99.1-x86_64-unknown-linux-gnu",
    ] {
        let (lane, said) = lane_of(spelling);
        assert_eq!(lane, first, "{spelling}");
        assert!(said.contains("using lane demo/rust-1.99.1"), "{said}");
    }
    // The raw client reads just one reply and cannot handle a waiting notice.
    // The three command-line reuses above intentionally run back to back.
    m.wait_for("the last command returned its slot", |s| s.contains(r#""running":[]"#));
    // A client that skips the command and spells it its own way gets the same lane.
    let reply = first_line(raw(
        &m,
        r#"{"op":"run","holder":"raw","threads":1,"lane":{"repo":"demo","toolchain":"1.99.1-aarch64-apple-darwin"}}"#,
    ));
    assert!(reply.contains("/lanes/demo/rust-1.99.1/0"), "{reply}");
    let lanes: Vec<_> = fs::read_dir(m.home.join("lanes/demo"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(lanes, ["rust-1.99.1"]);
}

#[test]
fn an_omitted_toolchain_is_told_from_where_the_work_runs() {
    let m = Machine::start("told", WORKER);
    let work = m.home.join("work");
    let tools = m.home.join("tools");
    // No rustup on this PATH unless a test puts one there.
    let bare_path = stand_ins(&tools, &[]);
    let lane_in = |dir: &Path, env: &[(&str, &str)]| {
        let mut c = m.command(&[
            "run",
            "--lane",
            "demo",
            "--",
            "sh",
            "-c",
            "echo $PRESSROOM_LANE",
        ]);
        c.current_dir(dir).env("PATH", &bare_path);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };

    // Nothing to tell it from: `default`, and it says so.
    let plain = work.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let (lane, said) = lane_in(&plain, &[]);
    assert!(lane.ends_with("/lanes/demo/default/0"), "{lane}");
    assert!(said.contains("none could be told"), "{said}");

    // RUSTUP_TOOLCHAIN, as rustup sets it for everything cargo starts.
    let (lane, said) = lane_in(
        &plain,
        &[("RUSTUP_TOOLCHAIN", "1.99.1-aarch64-apple-darwin")],
    );
    assert!(lane.ends_with("/lanes/demo/rust-1.99.1/0"), "{lane}");
    assert!(said.contains("toolchain from RUSTUP_TOOLCHAIN"), "{said}");

    // The repository's rust-toolchain.toml, from a folder below it.
    let pinned = work.join("pinned");
    fs::create_dir_all(pinned.join("crates/inner")).unwrap();
    fs::write(
        pinned.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.98.0\"\n",
    )
    .unwrap();
    let (lane, said) = lane_in(&pinned.join("crates/inner"), &[]);
    assert!(lane.ends_with("/lanes/demo/rust-1.98.0/0"), "{lane}");
    assert!(said.contains("rust-toolchain.toml"), "{said}");

    // The older one-line rust-toolchain.
    let old = work.join("old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("rust-toolchain"), "nightly-2026-01-01\n").unwrap();
    let (lane, _) = lane_in(&old, &[]);
    assert!(
        lane.ends_with("/lanes/demo/rust-nightly-2026-01-01/0"),
        "{lane}"
    );

    // A Rust project with no file: rustup's active toolchain for the folder.
    let crate_dir = work.join("crate");
    fs::create_dir_all(&crate_dir).unwrap();
    fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    let with_rustup = stand_ins(
        &m.home.join("tools-rustup"),
        &[("rustup", "echo '1.97.0-x86_64-unknown-linux-gnu (default)'")],
    );
    let out = m
        .command(&[
            "run",
            "--lane",
            "demo",
            "--",
            "sh",
            "-c",
            "echo $PRESSROOM_LANE",
        ])
        .current_dir(&crate_dir)
        .env("PATH", &with_rustup)
        .output()
        .unwrap();
    assert!(
        text(&out.stdout).ends_with("/lanes/demo/rust-1.97.0/0"),
        "{}",
        text(&out.stderr)
    );
    // Not for work that is not Rust: an Xcode or Gradle lane stays `default`.
    let out = m
        .command(&[
            "run",
            "--lane",
            "demo",
            "--",
            "sh",
            "-c",
            "echo $PRESSROOM_LANE",
        ])
        .current_dir(&plain)
        .env("PATH", &with_rustup)
        .output()
        .unwrap();
    assert!(
        text(&out.stdout).ends_with("/lanes/demo/default/0"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn the_lane_follows_the_repository_not_the_task() {
    let m = Machine::start("repo", WORKER);
    let home = fs::canonicalize(&m.home).unwrap();
    let colophon = home.join("projects/colophon");
    git_repo(&colophon, None);
    // A worktree elsewhere, named for its task, as agents make them.
    let worktree = home.join("projects/colophon/.agy-worktrees/colophon-06-w1");
    let out = Command::new("git")
        .arg("-C")
        .arg(&colophon)
        .args(["worktree", "add", "-q", "-b", "task"])
        .arg(&worktree)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let run_in = |dir: &Path, args: &[&str]| {
        let mut all = vec!["run"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--", "sh", "-c", "echo $PRESSROOM_LANE"]);
        let out = m.command(&all).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };

    let (lane, said) = run_in(
        &worktree,
        &["--lane", "colophon-join", "--toolchain", "1.99.1"],
    );
    assert!(lane.ends_with("/lanes/colophon/rust-1.99.1/0"), "{lane}");
    assert!(
        said.contains(
            "using lane colophon/rust-1.99.1 (--lane colophon-join is not this repository"
        ),
        "{said}"
    );
    let (again, said) = run_in(
        &colophon,
        &["--lane", "colophon", "--toolchain", "rust-1.99.1"],
    );
    assert_eq!(again, lane);
    assert!(!said.contains("using lane"), "{said}");

    // A scratch clone named for its task: its remote names the repository.
    let clone = home.join("scratch/colophon-join-7");
    git_repo(&clone, Some("git@example.com:someone/colophon.git"));
    let (lane, _) = run_in(
        &clone,
        &["--lane", "colophon-join", "--toolchain", "rust-1.99.1"],
    );
    assert!(lane.ends_with("/lanes/colophon/rust-1.99.1/0"), "{lane}");

    // Outside a repository the name given stands.
    let (lane, said) = run_in(
        &home,
        &["--lane", "colophon-join", "--toolchain", "rust-1.99.1"],
    );
    assert!(
        lane.ends_with("/lanes/colophon-join/rust-1.99.1/0"),
        "{lane}"
    );
    assert!(!said.contains("using lane"), "{said}");

    // A cargo command with no --lane is given the repository's lane.
    let path = stand_ins(&home.join("tools"), &[("cargo", "echo $CARGO_TARGET_DIR")]);
    let cargo = |env: &[(&str, &str)]| {
        let mut c = m.command(&["run", "--toolchain", "rust-1.99.1", "--", "cargo", "build"]);
        c.current_dir(&worktree).env("PATH", &path);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };
    let (target, said) = cargo(&[]);
    assert!(
        target.ends_with("/lanes/colophon/rust-1.99.1/0/target"),
        "{target}"
    );
    assert!(said.contains("a cargo build with no --lane"), "{said}");
    // One that chose its own CARGO_TARGET_DIR keeps it.
    let (target, _) = cargo(&[("CARGO_TARGET_DIR", "/tmp/its-own")]);
    assert_eq!(target, "/tmp/its-own");
    // Work that is not cargo and asks for no lane gets none.
    let out = m
        .command(&["run", "--", "sh", "-c", "echo lane=$PRESSROOM_LANE"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout), "lane=");
}

#[test]
fn old_spellings_are_shown_as_duplicates_and_left_alone() {
    let m = Machine::start("dupes", WORKER);
    let lanes = m.home.join("lanes");
    for (dir, bytes) in [
        ("colophon/rust-1.99.1/0/target", 4096),
        ("colophon/1.99.1/0/target", 8192),
        ("colophon/default/0/target", 0),
        ("colophon-join/rust-1.99.1/0/target", 0),
        ("galley/rust-1.99.1/0/target", 0),
    ] {
        fs::create_dir_all(lanes.join(dir)).unwrap();
        fs::write(lanes.join(dir).join("blob"), vec![7u8; bytes]).unwrap();
    }
    let status = text(&m.cmd(&["status"]).stdout);
    for line in [
        "lanes that look like duplicates",
        "colophon/1.99.1 beside colophon/rust-1.99.1: the same toolchain spelled another way",
        "colophon/default beside colophon/rust-1.99.1: no --toolchain was given",
        "colophon-join/rust-1.99.1 beside colophon/rust-1.99.1: named for a task",
    ] {
        assert!(status.contains(line), "{line}\n{status}");
    }
    assert!(!status.contains("galley/rust-1.99.1 beside"), "{status}");
    // The JSON status, which the menu bar reads every few seconds, is unchanged.
    assert!(!m.status().contains("duplicate"));

    let listed = text(&m.cmd(&["lanes", "--json"]).stdout);
    assert!(
        listed.contains(r#""repo":"colophon","toolchain":"1.99.1""#),
        "{listed}"
    );
    assert!(
        listed.contains(r#""duplicateOf":"colophon/rust-1.99.1""#),
        "{listed}"
    );
    assert!(listed.contains(r#""sizeGb":"#), "{listed}");
    let plain = text(&m.cmd(&["lanes"]).stdout);
    assert!(
        plain.contains("colophon/1.99.1  looks like colophon/rust-1.99.1"),
        "{plain}"
    );

    // A new build in the old spelling goes to the canonical lane; nothing is moved.
    let out = m.cmd(&[
        "run",
        "--lane",
        "colophon",
        "--toolchain",
        "1.99.1",
        "--",
        "sh",
        "-c",
        "echo $PRESSROOM_LANE",
    ]);
    assert!(text(&out.stdout).ends_with("/lanes/colophon/rust-1.99.1/0"));
    for dir in [
        "colophon/1.99.1/0/target/blob",
        "colophon/default/0/target/blob",
        "colophon-join/rust-1.99.1/0/target/blob",
    ] {
        assert!(lanes.join(dir).exists(), "{dir} was touched");
    }
}

/// One build of a workspace crate from `origin`, laid out as Cargo does in a lane slot.
fn cargo_unit(slot: &Path, origin: &Path, hash: &str) {
    let d = slot.join("target/debug");
    let fp = d.join(format!(".fingerprint/forme-{hash}"));
    fs::create_dir_all(&fp).unwrap();
    fs::write(
        fp.join("lib-forme.json"),
        r#"{"rustc":1,"features":"","target":2,"profile":3}"#,
    )
    .unwrap();
    fs::create_dir_all(d.join("deps")).unwrap();
    fs::write(
        d.join(format!("deps/forme-{hash}.d")),
        format!(
            "{}/deps/forme-{hash}.d: crates/forme/src/lib.rs\n",
            d.display()
        ),
    )
    .unwrap();
    let mut rlib = vec![7u8; 20_000];
    rlib.extend_from_slice(
        format!("\x01{}/crates/forme/src/lib.rs\x00", origin.display()).as_bytes(),
    );
    fs::write(d.join(format!("deps/libforme-{hash}.rlib")), rlib).unwrap();
}

#[test]
fn prune_takes_the_builds_of_gone_worktrees_from_free_slots_only() {
    let m = Machine::start("prune", WORKER);
    let slot = m.home.join("lanes/forme/default/0");
    let (gone, here) = (m.home.join("wt/gone"), m.home.join("wt/here"));
    fs::create_dir_all(&here).unwrap();
    cargo_unit(&slot, &gone, "00000000000000a1");
    cargo_unit(&slot, &here, "00000000000000b1");
    let gone_rlib = slot.join("target/debug/deps/libforme-00000000000000a1.rlib");
    let here_rlib = slot.join("target/debug/deps/libforme-00000000000000b1.rlib");

    // A dry run reads only.
    let dry = text(&m.cmd(&["prune", "--lane", "forme", "--json"]).stdout);
    assert!(
        dry.contains(r#""why":"gone""#) && dry.contains("wt/gone"),
        "{dry}"
    );
    assert!(!dry.contains("wt/here"), "{dry}");
    assert!(gone_rlib.exists() && !slot.join("pressroom-origins.json").exists());

    // While a job holds the slot, prune leaves it be.
    let job = m
        .command(&["run", "--lane", "forme", "--", "sleep", "2"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    m.wait_for("the job", |s| s.contains("sleep 2"));
    let held = text(&m.cmd(&["prune", "--apply"]).stdout);
    assert!(held.contains("forme/default/0  skipped: in use"), "{held}");
    assert!(gone_rlib.exists());
    let mut job = job;
    job.wait().unwrap();

    // Free, it is held for pruning, and a job asking meanwhile is given the next slot.
    let pruned = text(&m.cmd(&["prune", "--apply"]).stdout);
    assert!(pruned.contains("freed"), "{pruned}");
    assert!(!gone_rlib.exists() && here_rlib.exists(), "{pruned}");
    assert!(!slot
        .join("target/debug/.fingerprint/forme-00000000000000a1")
        .exists());
    assert!(text(&m.cmd(&["leases", "--json"]).stdout) == "[]");

    // A worktree a tool gave up goes too, though its folder is still there.
    let out = m.cmd(&["prune", "--apply", "--origin", here.to_str().unwrap()]);
    assert!(out.status.success());
    assert!(!here_rlib.exists());
}

#[test]
fn a_job_in_a_lane_over_budget_prunes_its_slot_first() {
    let m = Machine::start("budget", &format!("{WORKER}lane_budget_gb = 0.00001\n"));
    let slot = m.home.join("lanes/forme/default/0");
    let (other, mine) = (m.home.join("wt/other"), m.home.join("wt/mine"));
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&mine).unwrap();
    cargo_unit(&slot, &other, "00000000000000c1");
    cargo_unit(&slot, &mine, "00000000000000d1");
    let out = m
        .command(&["run", "--lane", "forme", "--", "true"])
        .current_dir(&mine)
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("lane forme/default/0: pruned"), "{err}");
    // The other worktree's build went; the asking job's own stayed.
    assert!(!slot
        .join("target/debug/deps/libforme-00000000000000c1.rlib")
        .exists());
    assert!(slot
        .join("target/debug/deps/libforme-00000000000000d1.rlib")
        .exists());
    // The job said where it ran from, and how big the slot was when it ended.
    let uses = fs::read_to_string(slot.join("pressroom-uses.json")).unwrap();
    assert!(uses.contains("wt/mine"), "{uses}");
    assert!(slot.join("pressroom-size").exists());
}

#[test]
fn build_leases_are_shared_with_an_offline_client() {
    let mut m = Machine::start("offline-lease", WORKER);
    let path = m.home.join("scratch/folder");
    fs::create_dir(&path).unwrap();
    let path = path.to_str().unwrap();
    let job = raw(&m, &format!(r#"{{"op":"run","leases":["{path}"],"pid":{}}}"#, std::process::id()));
    let mut reader = std::io::BufReader::new(job);
    let mut admitted = String::new();
    std::io::BufRead::read_line(&mut reader, &mut admitted).unwrap();
    let job_lease = admitted.split("\"leases\":[\"").nth(1).unwrap().split('"').next().unwrap();

    m.daemon.kill().unwrap();
    m.daemon.wait().unwrap();
    assert!(!m.cmd(&["lease", "release", job_lease]).status.success());

    let add = || m.cmd(&["lease", "add", "--json", "--kind", "build", "--ttl-hours", "168", path]);
    let first = add();
    let second = add();
    for reply in [&first, &second] {
        assert!(reply.status.success(), "{}", text(&reply.stderr));
        assert!(text(&reply.stdout).contains("\"expires\":"));
    }
    let id = |reply: &Output| text(&reply.stdout).split("\"id\":\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    let (keep, release) = (id(&first), id(&second));
    assert_ne!(keep, release);
    let file = text(&fs::read(m.home.join(format!("leases/{keep}.json"))).unwrap());
    assert!(file.contains("\"kind\":\"build\"") && !file.contains("\"pid\""), "{file}");
    assert!(text(&m.cmd(&["leases", "--json"]).stdout).contains(&file));
    assert!(m.cmd(&["lease", "release", &release]).status.success());
    assert!(!m.home.join(format!("leases/{release}.json")).exists());

    m.daemon = Machine::daemon(&m.home);
    m.wait_until_up();
    assert!(!m.cmd(&["lease", "release", job_lease]).status.success());
    assert!(m.status().contains(&file));
    let begin = m.cmd(&["delete-begin", path]);
    assert!(!begin.status.success());
    assert!(text(&begin.stderr).contains(&keep) || text(&begin.stderr).contains("leased by"));
    assert!(m.cmd(&["lease", "release", &keep]).status.success());
}

fn executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn disk_machine(name: &str, free_gb: u64, script: Option<&str>) -> Machine {
    Machine::start_with(name, |home| {
        fs::create_dir(home.join("bin")).unwrap();
        executable(&home.join("bin/df"),
            "#!/bin/sh\necho header\nprintf 'disk 0 0 %s 0 /\\n' \"$(cat \"$PRESSROOM_HOME/free-kb\")\"\n");
        fs::write(home.join("free-kb"), (free_gb << 20).to_string()).unwrap();
        let mut conf = format!("{WORKER}disk_floor_gb = 20\n");
        if let Some(script) = script {
            let cleaner = home.join("cleaner program");
            executable(&cleaner, script);
            conf.push_str(&format!("cleaner = {}\n", cleaner.display()));
        }
        conf
    })
}

#[test]
fn disk_admission_keeps_the_floor_and_what_running_jobs_were_promised() {
    let m = disk_machine("disk-admit", 25, None);
    let free = m.cmd(&["run", "--disk-gb", "5", "--memory-gb", "0", "--", "true"]);
    assert!(free.status.success(), "{}", text(&free.stderr));
    let big = r#"{"op":"run","diskGb":6,"memoryGb":0}"#;
    let mut first = std::io::BufReader::new(raw(&m, big));
    let mut wait = String::new();
    std::io::BufRead::read_line(&mut first, &mut wait).unwrap();
    for part in ["waiting", "needs 6.0 GB above the 20.0 GB floor, 25.0 GB free"] {
        assert!(wait.contains(part), "{wait}");
    }
    // With no cleaner, only the lane prune runs (rule 40), and ends.
    m.wait_for("the lane prune ended", |s| s.contains("\"cleaner\":null"));
    assert!(fs::read_to_string(m.home.join("events.log")).unwrap().contains("\"lanes_pruned\""));
    assert!(!fs::read_to_string(m.home.join("events.log")).unwrap().contains("\"cleaner_ran\""));
    drop(first);
    // A running job's five GB are its own: another that writes waits and is told for whom,
    // and one that says it writes nothing starts.
    let mut one = std::io::BufReader::new(raw(&m, r#"{"op":"run","label":"one","diskGb":5,"memoryGb":0}"#));
    assert!(line_of(&mut one).contains("\"state\":\"admitted\""));
    let two = follow(raw(&m, r#"{"op":"run","label":"two","diskGb":5,"memoryGb":0}"#));
    let line = next_line(&two);
    for part in ["25.0 GB free, of which kept: 5.0 GB for j-", "(one)"] {
        assert!(line.contains(part), "{line}");
    }
    let none = m.cmd(&["run", "--disk-gb", "0", "--memory-gb", "0", "--", "true"]);
    assert!(none.status.success(), "{}", text(&none.stderr));
    assert!(m.status().contains("\"diskReservedGb\":5,\"diskWriters\""), "{}", m.status());
    drop(one);
    let line = until_not_waiting(&two);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
}

fn line_of(reader: &mut impl std::io::BufRead) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line
}

/// A machine whose ticks, free disk and other programs' writes are all this test's to say:
/// `free` and `room` in GB (free disk now, and counting what macOS may evict), floor 20.
struct Stepped {
    m: Machine,
    steps: u64,
}

impl Stepped {
    fn start(name: &str, free: u64, room: u64) -> Stepped {
        let m = Machine::start_with(name, |home| {
            fs::create_dir(home.join("bin")).unwrap();
            executable(&home.join("bin/df"),
                "#!/bin/sh\necho header\nprintf 'disk 0 0 %s 0 /\\n' \"$(cat \"$PRESSROOM_HOME/free-kb\")\"\n");
            fs::write(home.join("free-kb"), (free << 20).to_string()).unwrap();
            fs::write(home.join("room"), format!("{}\n", room << 30)).unwrap();
            fs::write(home.join("writers"), "").unwrap();
            fs::write(home.join("step"), "0").unwrap();
            let cleaner = home.join("cleaner");
            executable(&cleaner, "#!/bin/sh\necho '{\"freedBytes\":0}'\n");
            let alert = home.join("alert");
            executable(&alert, &format!("#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n", home.join("told").display()));
            format!("{WORKER}disk_floor_gb = 20\ncleaner = {}\ndisk_alert = {}\n", cleaner.display(), alert.display())
        });
        let mut m = Stepped { m, steps: 0 };
        // The first look at what is written is the daemon's own; one whole tick is past it.
        m.tick();
        m
    }
    fn put(&self, file: &str, text: &str) {
        let next = self.m.home.join("next");
        fs::write(&next, text).unwrap();
        fs::rename(next, self.m.home.join(file)).unwrap();
    }
    /// One tick, and all of it.
    fn tick(&mut self) {
        self.steps += 1;
        self.put("step", &self.steps.to_string());
        let done = self.m.home.join("stepped");
        let until = Instant::now() + Duration::from_secs(20);
        while fs::read_to_string(&done).ok().as_deref() != Some(&self.steps.to_string()) {
            assert!(Instant::now() < until, "the tick never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn disk(&mut self, free: u64, room: u64) {
        self.put("free-kb", &(free << 20).to_string());
        self.put("room", &format!("{}\n", room << 30));
        self.tick();
    }
    /// A job over a socket of the test's own, admitted.
    fn job(&self, request: &str) -> Raw {
        let stream = raw(&self.m, request);
        let mut lines = std::io::BufReader::new(stream.try_clone().unwrap());
        let line = line_of(&mut lines);
        assert!(line.contains("\"state\":\"admitted\""), "{line}");
        let id = line.split("\"job\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        Raw { stream, id }
    }
    /// The job says what it has written in all, and the daemon has heard it. The seconds
    /// it says it was held mark the message.
    fn wrote(&self, job: &mut Raw, gb: u64) {
        use std::io::Write;
        writeln!(job.stream, "{{\"op\":\"use\",\"heldSecs\":{gb},\"wroteBytes\":{}}}", gb << 30).unwrap();
        self.m.wait_for("the job was heard", |s| entry(s, &job.id).contains(&format!("\"heldSecs\":{gb},")));
    }
    fn has(&self, part: &str) {
        let status = self.m.status();
        assert!(status.contains(part), "{part}: {status}");
    }
    fn events(&self) -> String {
        fs::read_to_string(self.m.home.join("events.log")).unwrap_or_default()
    }
}

struct Raw {
    stream: std::os::unix::net::UnixStream,
    id: String,
}

/// What `status` says of one running job.
fn entry(status: &str, id: &str) -> String {
    let from = status.split(&format!("{{\"job\":\"{id}\"")).nth(1).unwrap_or("");
    from.split("\"commit\"").next().unwrap().to_string()
}

#[test]
fn a_reservation_shrinks_only_as_the_job_itself_fills_the_disk() {
    let mut m = Stepped::start("disk-took", 40, 40);
    let mut job = m.job(r#"{"op":"run","label":"writer","diskGb":6,"memoryGb":0}"#);
    // Something else takes 4 GB: the job is still owed all of its own.
    m.disk(36, 36);
    m.has("\"diskReservedGb\":6,\"diskTookGb\":0,");
    // It wrote 9 GB, 4 of which stayed.
    m.wrote(&mut job, 9);
    m.disk(32, 32);
    m.has("\"diskReservedGb\":2,\"diskTookGb\":4,");
    // It wrote 3 GB while another program wrote as much, and the disk lost 2.
    m.wrote(&mut job, 12);
    m.put("writers", "77 1 3221225472 other /elsewhere\n");
    m.disk(30, 30);
    m.has("\"diskReservedGb\":1,\"diskTookGb\":5,");
    // Past what it said it is told apart, once, and goes on.
    assert!(!m.events().contains("\"disk_over\""));
    m.wrote(&mut job, 14);
    m.disk(28, 28);
    m.has("\"diskReservedGb\":0,\"diskTookGb\":7,");
    m.tick();
    assert_eq!(m.events().matches("\"disk_over\"").count(), 1);
    assert!(m.events().contains("\"declaredBytes\":6442450944,\"tookBytes\":7516192768"), "{}", m.events());
}

#[test]
fn a_promise_is_used_up_as_macos_evicts_and_the_record_sees_it_too() {
    let mut m = Stepped::start("disk-evict", 2, 60);
    let mut big = m.job(r#"{"op":"run","label":"big","diskGb":10,"memoryGb":0}"#);
    // It writes 6 GB and macOS evicts as much: df says the same, the room is smaller.
    m.wrote(&mut big, 6);
    m.disk(2, 54);
    m.has("\"diskReservedGb\":4,\"diskTookGb\":6,");
    let events = m.events();
    assert!(events.contains("\"disk_fell\",\"freeBytes\":2147483648,\"roomBytes\":57982058496,\"lostBytes\":6442450944,"), "{events}");
    // The floor counts what it is still owed: 54 less 20 less 4 leaves 30.
    let line = next_line(&follow(raw(&m.m, r#"{"op":"run","label":"huge","diskGb":31,"memoryGb":0}"#)));
    assert!(line.contains("needs 31.0 GB above the 20.0 GB floor, 54.0 GB free (2.0 GB of it now), of which kept: 4.0 GB for j-"), "{line}");
}

#[test]
fn a_purgeable_figure_that_fails_is_no_fall_and_deletes_nothing() {
    let mut m = Stepped::start("disk-half", 2, 60);
    let mut job = m.job(r#"{"op":"run","label":"writer","diskGb":6,"memoryGb":0}"#);
    let df = m.m.home.join("bin/df");
    let good = fs::read_to_string(&df).unwrap();
    let mut wrote = 0;
    // No answer, a wrong one, one cut short; and then `df` fails as well.
    for (room, both) in [("no answer\n", false), ("0\n", false), ("6442450", false), ("no answer\n", true)] {
        wrote += 5;
        m.wrote(&mut job, wrote);
        m.put("room", room);
        if both {
            fs::write(&df, "#!/bin/sh\nexit 1\n").unwrap();
        }
        m.tick();
        m.has("\"diskRead\":false,");
        // What is known is under the floor: work waits, and nothing is cleaned for it.
        let stream = raw(&m.m, r#"{"op":"run","diskGb":1,"memoryGb":0}"#);
        let next = follow(stream.try_clone().unwrap());
        let line = next_line(&next);
        let said = if both { "0 MB free (not read in full" } else { "2.0 GB free (not read in full" };
        assert!(line.contains(said), "{line}");
        m.tick();
        m.has("\"cleaner\":null");
        for event in ["lanes_pruned", "cleaner_ran", "disk_low", "disk_fell", "disk_not_read"] {
            assert!(!m.events().contains(event), "{room} {event}: {}", m.events());
        }
        fs::write(&df, &good).unwrap();
        m.disk(2, 60);
        let line = until_not_waiting(&next);
        assert!(line.contains("\"state\":\"admitted\""), "{line}");
        let status = m.m.status();
        assert!(entry(&status, &job.id).contains("\"diskReservedGb\":6,\"diskTookGb\":0,"), "{status}");
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        m.m.wait_for("it ended", |s| s.contains("\"usedThreads\":1,"));
    }
    // The same figures, read well, do set it all off.
    m.disk(2, 2);
    m.m.wait_for("the cleaner ran", |_| m.events().contains("\"cleaner_ran\""));
    for event in ["lanes_pruned", "disk_low", "disk_fell"] {
        assert!(m.events().contains(event), "{event}: {}", m.events());
    }
}

#[test]
fn free_disk_that_stays_unread_is_told_once() {
    let mut m = Stepped::start("disk-broken", 2, 60);
    let told = |m: &Stepped| fs::read_to_string(m.m.home.join("told")).unwrap_or_default();
    // It breaks for over a minute, answers once, and breaks again within the hour.
    for _ in 0..2 {
        m.put("room", "no answer\n");
        for _ in 0..14 {
            m.tick();
        }
        m.m.wait_for("told", |_| told(&m).contains("cannot read its free disk"));
        m.disk(2, 60);
        m.has("\"diskRead\":true,");
    }
    assert_eq!(m.events().matches("\"disk_not_read\"").count(), 1);
    assert_eq!(told(&m).lines().count(), 1);
}

#[test]
fn a_run_that_says_too_little_is_counted_by_what_the_daemon_saw() {
    use std::io::Write;
    let mut m = Stepped::start("disk-modest", 40, 40);
    let mut quiet = m.job(&format!(r#"{{"op":"run","label":"quiet","diskGb":6,"memoryGb":0,"pid":{}}}"#, std::process::id()));
    let mut fair = m.job(r#"{"op":"run","label":"fair","diskGb":6,"memoryGb":0}"#);
    writeln!(quiet.stream, "{{\"op\":\"use\",\"wroteBytes\":0}}").unwrap();
    m.put("writers", &format!("{} 1 4294967296 sh /home/a\n", std::process::id()));
    m.wrote(&mut fair, 4);
    m.disk(36, 36);
    for job in [&quiet, &fair] {
        let status = m.m.status();
        assert!(entry(&status, &job.id).contains("\"diskReservedGb\":4,\"diskTookGb\":2,"), "{status}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_promise_is_not_kept_for_a_process_that_is_no_pressroom() {
    let mut m = Stepped::start("disk-reused", 40, 40);
    // Known by its name, like a `run`, until it becomes something else.
    let program = m.m.home.join("pressroom-run");
    let go = m.m.home.join("go");
    executable(&program, &format!("#!/bin/sh\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1000 ]; do sleep 0.02; n=$((n+1)); done\nexec sleep 20\n", go.display()));
    let mut like = Command::new(&program).spawn().unwrap();
    // This test's own process never was one, though its number and start are right.
    let ask = |pid: u32, gb| format!(r#"{{"op":"run","diskGb":{gb},"memoryGb":0,"pid":{pid}}}"#);
    let jobs = [m.job(&ask(like.id(), 8)), m.job(&ask(std::process::id(), 5))];
    m.tick();
    let kept = fs::read_to_string(m.m.home.join("reserved.json")).unwrap();
    assert_eq!(kept.matches("\"start\":").count(), 2, "{kept}");
    m.m.daemon.kill().unwrap();
    m.m.daemon.wait().unwrap();
    drop(jobs);
    m.m.daemon = Machine::daemon(&m.m.home);
    m.m.wait_until_up();
    m.has("\"diskReservedGb\":8,");
    fs::write(&go, "").unwrap();
    let comm = format!("/proc/{}/comm", like.id());
    m.m.wait_for("it became something else", |_| fs::read_to_string(&comm).unwrap() == "sleep\n");
    m.tick();
    m.tick();
    m.has("\"diskReservedGb\":0,");
    like.kill().unwrap();
    like.wait().unwrap();
}

#[test]
fn promises_that_cannot_be_written_down_are_said_once() {
    let mut m = Stepped::start("disk-unsaved", 40, 40);
    let _job = m.job(&format!(r#"{{"op":"run","diskGb":6,"memoryGb":0,"pid":{}}}"#, std::process::id()));
    fs::create_dir(m.m.home.join("reserved.tmp")).unwrap();
    m.tick();
    m.tick();
    assert_eq!(m.events().matches("\"reserved_not_saved\"").count(), 1);
    fs::remove_dir(m.m.home.join("reserved.tmp")).unwrap();
    m.tick();
    assert!(fs::read_to_string(m.m.home.join("reserved.json")).unwrap().contains("\"bytes\":6442450944"));
}

#[test]
fn a_failed_reading_of_the_disk_is_no_fall() {
    let mut m = Stepped::start("disk-unread", 40, 60);
    let mut job = m.job(r#"{"op":"run","label":"writer","diskGb":6,"memoryGb":0}"#);
    m.wrote(&mut job, 5);
    m.put("writers", "77 1 3221225472 other /elsewhere\n");
    let df = m.m.home.join("bin/df");
    let good = fs::read_to_string(&df).unwrap();
    for broken in ["#!/bin/sh\nexit 1\n", "#!/bin/sh\necho header\necho 'disk 0 0'\n"] {
        fs::write(&df, broken).unwrap();
        m.tick();
        m.has("\"diskFreeGb\":60,\"diskFloorGb\":20,\"diskRealFreeGb\":null,");
        m.has("\"diskReservedGb\":6,\"diskTookGb\":0,");
        assert!(!m.events().contains("\"disk_fell\""), "{}", m.events());
        // The room is still known, so work goes on.
        drop(m.job(r#"{"op":"run","diskGb":1,"memoryGb":0}"#));
    }
    // What was written meanwhile is counted at the next good reading: 5 of 8 GB, of 8 lost.
    fs::write(&df, good).unwrap();
    m.disk(32, 52);
    m.has("\"diskReservedGb\":1,\"diskTookGb\":5,");
    assert!(m.events().contains("\"disk_fell\",\"freeBytes\":34359738368,\"roomBytes\":55834574848,\"lostBytes\":8589934592,"), "{}", m.events());
}

#[test]
fn work_inside_a_job_uses_up_that_jobs_promise_once() {
    let mut m = Stepped::start("disk-within", 40, 40);
    let mut outer = m.job(r#"{"op":"run","label":"outer","diskGb":8,"memoryGb":0}"#);
    let mut inner = m.job(&format!(r#"{{"op":"run","label":"inner","diskGb":3,"memoryGb":0,"within":"{}"}}"#, outer.id));
    m.has("\"diskReservedGb\":8,\"diskWriters\"");
    // The inner `run` sees 4 GB written, and so does the outer, whose process it is.
    m.wrote(&mut inner, 4);
    m.wrote(&mut outer, 4);
    m.disk(36, 36);
    let status = m.m.status();
    assert!(entry(&status, &outer.id).contains("\"diskReservedGb\":4,\"diskTookGb\":4,"), "{status}");
    assert!(entry(&status, &inner.id).contains("\"diskReservedGb\":0,\"diskTookGb\":0,"), "{status}");
}

#[test]
fn work_that_fits_starts_in_either_order_on_a_mac_that_is_mostly_purgeable() {
    // 2 GB is free now, 60 counting what macOS says it can evict; the floor is 20.
    let mut m = Stepped::start("disk-order", 2, 60);
    for sizes in [[1, 5], [5, 1]] {
        let jobs = sizes.map(|gb| m.job(&format!(r#"{{"op":"run","diskGb":{gb},"memoryGb":0}}"#)));
        m.has("\"diskReservedGb\":6,\"diskWriters\"");
        drop(jobs);
        m.m.wait_for("both ended", |s| s.contains("\"running\":[]"));
        // What they were promised is kept until free disk is measured again.
        m.has("\"diskReservedGb\":6,\"diskWriters\"");
        m.tick();
        m.has("\"diskReservedGb\":0,\"diskWriters\"");
    }
}

#[test]
fn waiting_for_a_promise_alone_cleans_nothing() {
    let mut m = Stepped::start("disk-promise", 30, 30);
    let one = m.job(r#"{"op":"run","label":"one","diskGb":8,"memoryGb":0}"#);
    let two = follow(raw(&m.m, r#"{"op":"run","label":"two","diskGb":6,"memoryGb":0}"#));
    let line = next_line(&two);
    assert!(line.contains("30.0 GB free, of which kept: 8.0 GB for j-") && line.contains("(one)"), "{line}");
    drop(one);
    m.m.wait_for("it ended", |s| s.contains("\"running\":[]"));
    m.tick();
    let line = until_not_waiting(&two);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
    assert!(!m.events().contains("\"lanes_pruned\""), "{}", m.events());
}

#[test]
fn when_the_disk_falls_it_is_written_down_who_wrote() {
    let mut m = Stepped::start("disk-who", 40, 40);
    // 70 is a terminal, 77 a copy started in it.
    m.put("writers", "70 1 0 Terminal /home/a\n77 70 2147483648 rsync /home/a/photos\n");
    m.disk(38, 38);
    let named = r#""writers":[{"wroteBytes":2147483648,"program":"rsync","folder":"/home/a/photos","under":"Terminal"}]"#;
    let events = m.events();
    let fell = events.lines().find(|l| l.contains("\"disk_fell\"")).expect(&events);
    for part in ["\"freeBytes\":40802189312,\"roomBytes\":40802189312,\"lostBytes\":2147483648", "\"wroteBytes\":2147483648,", named] {
        assert!(fell.contains(part), "{part}: {fell}");
    }
    m.has(&named.replace("writers", "diskWriters"));
}

#[test]
fn a_restarted_daemon_still_keeps_the_disk_of_jobs_it_no_longer_knows() {
    let mut m = disk_machine("disk-restart", 30, None);
    let mut run = m.command(&["run", "--label", "long", "--disk-gb", "8", "--memory-gb", "0", "--", "sleep", "60"])
        .spawn()
        .unwrap();
    let kept = m.home.join("reserved.json");
    m.wait_for("written down", |_| fs::read_to_string(&kept).is_ok_and(|t| t.contains("\"bytes\":8589934592")));
    m.restart();
    let status = m.status();
    assert!(status.contains("\"running\":[]") && status.contains("\"diskReservedGb\":8,"), "{status}");
    let next = follow(raw(&m, r#"{"op":"run","diskGb":5,"memoryGb":0}"#));
    let line = next_line(&next);
    assert!(line.contains("of which kept: 8.0 GB for j-") && line.contains("(long)"), "{line}");
    run.kill().unwrap();
    run.wait().unwrap();
    let line = until_not_waiting(&next);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
}

#[test]
fn builds_that_do_not_say_what_they_write_are_counted_at_the_owners_figure() {
    let m = Machine::start_with("disk-unsaid", |home| {
        fs::create_dir(home.join("bin")).unwrap();
        executable(&home.join("bin/df"),
            "#!/bin/sh\necho header\nprintf 'disk 0 0 %s 0 /\\n' \"$(cat \"$PRESSROOM_HOME/free-kb\")\"\n");
        fs::write(home.join("free-kb"), (23u64 << 20).to_string()).unwrap();
        format!("{WORKER}disk_floor_gb = 20\ndisk_undeclared_gb = 4\n")
    });
    let build = follow(raw(&m, r#"{"op":"run","label":"build","memoryGb":0,"lane":{"repo":"demo","toolchain":"none"}}"#));
    let line = next_line(&build);
    assert!(line.contains("needs 4.0 GB above the 20.0 GB floor, 23.0 GB free; counted so because it gave no --disk-gb"), "{line}");
    // Saying so is believed, and work that builds nothing is not counted.
    for args in [&["run", "--disk-gb", "0", "--lane", "demo", "--memory-gb", "0", "--", "true"][..], &["run", "--memory-gb", "0", "--", "true"]] {
        let out = m.cmd(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
}

/// Read a waiting run's lines on a thread of its own, so it never loses its place (rule 6).
fn follow(stream: std::os::unix::net::UnixStream) -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stream);
        loop {
            let mut line = String::new();
            match std::io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        return;
                    }
                }
            }
        }
    });
    rx
}

fn next_line(rx: &std::sync::mpsc::Receiver<String>) -> String {
    rx.recv_timeout(Duration::from_secs(30)).expect("a line from the daemon")
}

fn until_not_waiting(rx: &std::sync::mpsc::Receiver<String>) -> String {
    loop {
        let line = next_line(rx);
        if !line.contains("\"state\":\"waiting\"") {
            return line;
        }
    }
}

#[test]
fn work_that_fits_passes_a_job_held_by_disk_until_the_guard_holds_the_queue() {
    let m = disk_machine("disk-pass", 25, None);
    let head = follow(raw(&m, r#"{"op":"run","label":"big","diskGb":6,"memoryGb":0}"#));
    let line = next_line(&head);
    assert!(line.contains("needs 6.0 GB above the 20.0 GB floor, 25.0 GB free"), "{line}");
    // Work that fits on disk now starts past it, six times (PASS_LIMIT).
    for k in 1..=6 {
        let small = m.cmd(&["run", "--disk-gb", "1", "--memory-gb", "0", "--", "true"]);
        assert!(small.status.success(), "pass {k}: {}", text(&small.stderr));
    }
    // Passed six times, it holds new starts, and says so.
    let late = follow(raw(&m, r#"{"op":"run","label":"late","diskGb":1,"memoryGb":0}"#));
    let line = next_line(&late);
    assert!(line.contains("1 ahead in the queue"), "{line}");
    m.wait_for("the head says it holds the queue", |s| s.contains("it now holds the queue until it fits"));
    // Room comes: both start, the head no longer holding the queue.
    let next = m.home.join("next-free");
    fs::write(&next, (30u64 << 20).to_string()).unwrap();
    fs::rename(next, m.home.join("free-kb")).unwrap();
    let line = until_not_waiting(&head);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
    let line = until_not_waiting(&late);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
}

#[test]
fn work_that_fits_passes_a_job_held_for_memory_until_the_guard_holds_the_queue() {
    let m = Machine::start("memory-pass", WORKER);
    let status = m.status();
    let offered: f64 = status
        .split("\"offeredMemoryGb\":")
        .nth(1)
        .and_then(|rest| rest.split([',', '}']).next())
        .and_then(|v| v.parse().ok())
        .unwrap();
    let offered = offered.floor() as u64;
    // A running job holds all but 2 GB of the offer.
    let mut big = std::io::BufReader::new(raw(&m, &format!(r#"{{"op":"run","label":"holder","threads":1,"memoryGb":{}}}"#, offered - 2)));
    let mut line = String::new();
    std::io::BufRead::read_line(&mut big, &mut line).unwrap();
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
    // The head needs 4 GB: it waits for memory, not for anyone ahead.
    let head = follow(raw(&m, r#"{"op":"run","label":"head","threads":1,"memoryGb":4}"#));
    let line = next_line(&head);
    assert!(line.contains("offered memory in use; this needs 4.0 GB"), "{line}");
    // Work that fits in what is free starts past it, six times.
    for k in 1..=6 {
        let small = m.cmd(&["run", "--threads", "1", "--memory-gb", "1", "--", "true"]);
        assert!(small.status.success(), "pass {k}: {}", text(&small.stderr));
    }
    let late = follow(raw(&m, r#"{"op":"run","label":"late","threads":1,"memoryGb":1}"#));
    let line = next_line(&late);
    assert!(line.contains("1 ahead in the queue"), "{line}");
    m.wait_for("the head says it holds the queue", |s| s.contains("it now holds the queue until it fits"));
    // The running job ends: the head starts, then the work it held.
    drop(big);
    let line = until_not_waiting(&head);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
    let line = until_not_waiting(&late);
    assert!(line.contains("\"state\":\"admitted\""), "{line}");
}

#[test]
fn work_that_does_not_fit_on_disk_waits_behind_a_job_held_by_disk() {
    let m = disk_machine("disk-nopass", 25, None);
    let head = follow(raw(&m, r#"{"op":"run","label":"big","diskGb":6,"memoryGb":0}"#));
    assert!(next_line(&head).contains("needs 6.0 GB"));
    let large = follow(raw(&m, r#"{"op":"run","label":"large","diskGb":8,"memoryGb":0}"#));
    let line = next_line(&large);
    assert!(line.contains("1 ahead in the queue"), "{line}");
}

#[test]
fn cleaner_can_use_the_socket_while_a_job_waits_and_is_killed_at_its_deadline() {
    let m = disk_machine("cleaner-socket", 25, Some(&format!(r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "$PRESSROOM_HOME/cleaner-args"
mkdir "$PRESSROOM_HOME/scratch/test"
id=$("{BIN}" delete-begin "$PRESSROOM_HOME/scratch/test")
"{BIN}" delete-end "$id"
touch "$PRESSROOM_HOME/socket-worked"
sleep 30
"#)));
    let status = m.cmd(&["status", "--json"]);
    assert!(status.status.success());
    let mut job = std::io::BufReader::new(raw(&m, r#"{"op":"run","diskGb":6,"memoryGb":0}"#));
    let mut line = String::new();
    std::io::BufRead::read_line(&mut job, &mut line).unwrap();
    assert!(line.contains("freeing 1.0 GB with devdisk"), "{line}");
    m.wait_for("cleaner reached delete-begin and delete-end", |s| {
        s.contains("\"cleaner\":{") && m.home.join("socket-worked").exists()
    });
    m.wait_for("cleaner timed out", |s| s.contains("\"cleaner\":null") && s.contains("devdisk freed 0 MB"));
    let args = fs::read_to_string(m.home.join("cleaner-args")).unwrap();
    assert_eq!(args, "clean\n--need\n6442450944\n--budget\n300s\n--apply\n--json\n");
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert!(events.contains("\"event\":\"cleaner_ran\",\"needBytes\":6442450944,\"freedBytes\":0,\"exit\":137"), "{events}");
}

#[test]
fn disk_only_waits_and_crossing_the_floor_each_trigger_cleaning_once() {
    let m = disk_machine("cleaner-need", 25, Some(r#"#!/bin/sh
printf '{"freedBytes":1048576,"results":[]}\n'
"#));
    let count = || fs::read_to_string(m.home.join("events.log")).unwrap_or_default().matches("\"event\":\"cleaner_ran\"").count();
    assert_eq!(count(), 0, "room is available");
    assert!(m.cmd(&["person", "hold"]).status.success());
    let job = raw(&m, r#"{"op":"run","label":"needs-room","diskGb":6,"memoryGb":0}"#);
    m.wait_for("held by the person", |s| s.contains("asked for the whole machine"));
    assert_eq!(count(), 0);
    assert!(m.cmd(&["person", "auto"]).status.success());
    m.wait_for("one cleanup still left a shortfall", |s| s.contains("devdisk freed 1 MB, 1.0 GB still needed"));
    assert_eq!(count(), 1);

    let set_free = |gb: u64| {
        let next = m.home.join("next-free");
        fs::write(&next, (gb << 20).to_string()).unwrap();
        fs::rename(next, m.home.join("free-kb")).unwrap();
    };
    set_free(26);
    m.wait_for("room became available", |s| {
        s.contains(r#""label":"needs-room""#) && s.contains(r#""waiting":[]"#)
    });
    drop(job);
    set_free(19);
    m.wait_for("cleanup below the floor", |_| count() == 2);
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(count(), 2, "remaining below the floor must not repeat cleanup");
    set_free(20);
    m.wait_for("floor reached again", |s| s.contains("\"diskFreeGb\":20,"));
    set_free(19);
    m.wait_for("another cleanup after a new crossing", |s| count() == 3 && s.contains("\"cleaner\":null"));
    set_free(18);
    m.wait_for("another cleanup after losing a further GB", |_| count() == 4);
}

#[test]
fn half_the_floor_left_is_told_once_until_the_floor_is_reached_again() {
    let m = Machine::start_with("disk-low", |home| {
        fs::create_dir(home.join("bin")).unwrap();
        executable(&home.join("bin/df"),
            "#!/bin/sh\necho header\nprintf 'disk 0 0 %s 0 /\\n' \"$(cat \"$PRESSROOM_HOME/free-kb\")\"\n");
        fs::write(home.join("free-kb"), (15u64 << 20).to_string()).unwrap();
        let alert = home.join("alert");
        executable(
            &alert,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n",
                home.join("told").display()
            ),
        );
        format!(
            "{WORKER}disk_floor_gb = 20\ndisk_alert = {}\n",
            alert.display()
        )
    });
    let told = || fs::read_to_string(m.home.join("told")).unwrap_or_default();
    let set_free = |gb: u64| {
        let next = m.home.join("next-free");
        fs::write(&next, (gb << 20).to_string()).unwrap();
        fs::rename(next, m.home.join("free-kb")).unwrap();
    };
    m.wait_for("below the floor", |s| s.contains("\"diskFreeGb\":15,"));
    assert_eq!(told(), "", "below the floor alone is the cleaner's work");
    set_free(9);
    m.wait_for("told", |_| told().lines().count() == 1);
    assert!(
        told().contains("is low on disk: 9.0 GB free, floor 20.0 GB, 6.0 GB less than"),
        "{}",
        told()
    );
    let events = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert!(events.contains("\"event\":\"disk_low\",\"freeBytes\":9663676416,\"floorBytes\":21474836480,\"lostBytes\":6442450944"), "{events}");
    set_free(5);
    m.wait_for("lower still", |s| s.contains("\"diskFreeGb\":5,"));
    set_free(20);
    m.wait_for("floor reached", |s| s.contains("\"diskFreeGb\":20,"));
    assert_eq!(told().lines().count(), 1);
    set_free(8);
    m.wait_for("told again", |_| told().lines().count() == 2);
}

#[test]
fn short_of_disk_the_daemon_prunes_free_lane_slots_before_the_cleaner() {
    // The cleaner notes which builds it found, and frees nothing.
    let m = disk_machine("prune-first", 25, Some(r#"#!/bin/sh
printf '%s\n' "$@" > "$PRESSROOM_HOME/cleaner-args"
ls "$PRESSROOM_HOME"/lanes/forme/default/0/target/debug/deps > "$PRESSROOM_HOME/cleaner-saw" 2>&1
printf '{"freedBytes":0,"results":[]}\n'
"#));
    let slot = m.home.join("lanes/forme/default/0");
    let (gone, here) = (m.home.join("wt/gone"), m.home.join("wt/here"));
    fs::create_dir_all(&here).unwrap();
    cargo_unit(&slot, &gone, "00000000000000a1");
    cargo_unit(&slot, &here, "00000000000000b1");
    let job = raw(&m, r#"{"op":"run","label":"needs-room","diskGb":6,"memoryGb":0}"#);
    let events = wait_event(&m, "lanes_pruned_below_budget");
    // In order: the gone work tree's build within budget, then the cleaner, and only then,
    // still short, the builds of work trees that are still here.
    let saw = fs::read_to_string(m.home.join("cleaner-saw")).unwrap();
    assert!(!saw.contains("00000000000000a1") && saw.contains("00000000000000b1"), "{saw}");
    assert!(!slot.join("target/debug/deps/libforme-00000000000000b1.rlib").exists());
    let (pruned, cleaned, below) = (
        events.find("\"lanes_pruned\""),
        events.find("\"cleaner_ran\""),
        events.find("\"lanes_pruned_below_budget\""),
    );
    assert!(pruned.is_some() && pruned < cleaned && cleaned < below, "{events}");
    assert!(text(&m.cmd(&["leases", "--json"]).stdout) == "[]", "the prune lease ended");
    drop(job);
}

#[test]
fn a_default_lane_beside_a_named_one_is_pruned_with_no_budget_set() {
    let m = Machine::start("default-lane", WORKER);
    let named = m.home.join("lanes/forme/rust-1.99.1/0");
    let copy = m.home.join("lanes/forme/default/0");
    fs::create_dir_all(&named).unwrap();
    let here = m.home.join("wt/here");
    fs::create_dir_all(&here).unwrap();
    cargo_unit(&copy, &here, "00000000000000e1");
    cargo_unit(&named, &here, "00000000000000f1");
    let out = text(&m.cmd(&["lanes", "--json"]).stdout);
    assert!(out.contains(r#""duplicateOf":"forme/rust-1.99.1""#) && out.contains(r#""budgetGb":0"#), "{out}");
    let pruned = m.cmd(&["prune", "--apply"]);
    assert!(pruned.status.success(), "{}", text(&pruned.stderr));
    assert!(!copy.join("target/debug/deps/libforme-00000000000000e1.rlib").exists(), "{}", text(&pruned.stdout));
    assert!(named.join("target/debug/deps/libforme-00000000000000f1.rlib").exists(), "the named lane is within its default budget");
    // A copy goes whole, records and folder too.
    assert!(!copy.exists() && !m.home.join("lanes/forme/default").exists(), "{}", text(&pruned.stdout));
}

fn events(m: &Machine) -> String {
    fs::read_to_string(m.home.join("events.log")).unwrap_or_default()
}

fn wait_event(m: &Machine, event: &str) -> String {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let log = events(m);
        if log.contains(&format!("\"event\":\"{event}\"")) {
            return log;
        }
        assert!(Instant::now() < until, "never saw {event}:\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A build of `origin` waiting in `dir`, its files dated 2020, for a job to copy in.
fn old_unit(dir: &Path, origin: &Path, hash: &str) {
    cargo_unit(dir, origin, hash);
    let touched = Command::new("sh")
        .args(["-c", "find \"$0\" -exec touch -t 202001010000 {} +"])
        .arg(dir)
        .status()
        .unwrap();
    assert!(touched.success());
}

#[test]
fn a_slot_that_comes_free_over_its_budget_is_trimmed_before_it_is_given_out() {
    let m = Machine::start("trim", &format!("{WORKER}lane_budget_gb = 0.00001\n"));
    let (other, mine) = (m.home.join("wt/other"), m.home.join("wt/mine"));
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&mine).unwrap();
    let fixture = m.home.join("fixture");
    cargo_unit(&fixture, &other, "00000000000000e2");
    let lane = m.home.join("lanes/forme/rust-1.99.1");
    let slot = lane.join("0");
    let unit = "target/debug/deps/libforme-00000000000000e2.rlib";
    let start = |n: &str| {
        let gate = m.home.join(n);
        let job = m
            .command(&["run", "--threads", "1", "--lane", "forme", "--toolchain", "rust-1.99.1", "--",
                "sh", "-c", r#"cp -R "$FIXTURE/target/." "$CARGO_TARGET_DIR/" || exit 1
                    while test ! -f "$GATE"; do test -d "$PRESSROOM_HOME" || exit 1; sleep 0.05; done"#])
            .env("FIXTURE", &fixture)
            .env("GATE", &gate)
            .current_dir(&mine)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        m.wait_for("the job copied its build", |_| lane.join(n).join(unit).exists());
        (job, gate)
    };
    let jobs = [start("0"), start("1")];
    // A third, free slot is visited by the same lane pass.
    cargo_unit(&lane.join("2"), &other, "00000000000000e2");
    // Keep a rule 42 pass open on slot 0 as both jobs end.
    let inside = first_line(raw(&m, &format!(
        r#"{{"op":"prune-begin","inside":true,"paths":["{}"]}}"#, slot.display()
    )));
    assert!(inside.contains(r#""inside":"#), "{inside}");
    let id = inside.split_once(r#""id":""#).unwrap().1.split('"').next().unwrap();
    for (i, (job, gate)) in jobs.into_iter().enumerate() {
        fs::write(gate, "").unwrap();
        let out = job.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        // The daemon records the end after handing the reservation to its worker.
        wait_file(&m.home.join("events.log"), |s| s.matches(r#""event":"ended""#).count() == i + 1);
    }
    m.wait_for("only the disputed slot still reserved", |s| {
        s.matches("pressroom:trim").count() == 1
            && !lane.join("1").join(unit).exists() && !lane.join("2").join(unit).exists()
    });
    assert!(slot.join("pressroom-size").exists());
    assert!(slot.join(unit).exists());
    let end = first_line(raw(&m, &format!(r#"{{"op":"prune-end","id":"{id}"}}"#)));
    assert!(end.contains(r#""existed":true"#), "{end}");
    let log = wait_event(&m, "lane_trimmed");
    assert!(log.contains("\"lane\":\"forme/rust-1.99.1\""), "{log}");
    assert_eq!(log.matches("lane_trimmed").count(), 1, "{log}");
    assert!(!slot.join(unit).exists() && !lane.join("1").join(unit).exists(), "{log}");
    // The trim lease is gone, and the next job is given the same slot, not a new one.
    m.wait_for("the trim lease released", |s| !s.contains("pressroom:trim"));
    let next = m.cmd(&["run", "--lane", "forme", "--toolchain", "rust-1.99.1", "--", "sh", "-c", "echo $CARGO_TARGET_DIR"]);
    assert!(text(&next.stdout).contains("forme/rust-1.99.1/0/target"), "{}", text(&next.stdout));
    assert!(!lane.join("3").exists());
    let log = fs::read_to_string(m.home.join("events.log")).unwrap();
    assert_eq!(log.matches("lane_trimmed").count(), 1, "{log}");
}

#[test]
fn a_held_slot_is_trimmed_around_the_work_tree_of_the_job_holding_it() {
    let m = Machine::start("inside", &format!("{WORKER}lane_budget_gb = 0.00001\n"));
    let (other, mine) = (m.home.join("wt/other"), m.home.join("wt/mine"));
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&mine).unwrap();
    let fixture = m.home.join("fixture");
    old_unit(&fixture, &other, "00000000000000e3");
    old_unit(&fixture, &mine, "00000000000000f3");
    let ready = m.home.join("ready");
    // A long job from `mine` holds slot 0; once it starts its slot holds both trees' builds.
    let mut long = m
        .command(&["run", "--lane", "forme", "--toolchain", "rust-1.99.1", "--",
            "sh", "-c", "cp -Rp \"$FIXTURE/target/.\" \"$CARGO_TARGET_DIR/\" && touch \"$READY\" && sleep 30"])
        .env("FIXTURE", &fixture)
        .env("READY", &ready)
        .current_dir(&mine)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while !ready.exists() {
        assert!(Instant::now() < until, "the long job never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A command-line prune never touches a held slot.
    let prune = text(&m.cmd(&["prune", "--apply"]).stdout);
    assert!(prune.contains("skipped: in use"), "{prune}");
    // Another job in the lane ends; its release trims the lane, slot 0 included.
    let other_job = m.cmd(&["run", "--lane", "forme", "--toolchain", "rust-1.99.1", "--", "true"]);
    assert!(other_job.status.success(), "{}", text(&other_job.stderr));
    let log = wait_event(&m, "lane_trimmed");
    let slot = m.home.join("lanes/forme/rust-1.99.1/0");
    assert!(!slot.join("target/debug/deps/libforme-00000000000000e3.rlib").exists(), "{log}");
    assert!(slot.join("target/debug/deps/libforme-00000000000000f3.rlib").exists(), "the holder's own build stays");
    let _ = long.kill();
    let _ = long.wait();
}

