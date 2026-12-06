//! press, the agents' allowlist, end to end (contracts/agent-v1.md): it runs only what its
//! table holds, only from its own folder, and `press do` runs an owner's recipe here.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const PRESS: &str = env!("CARGO_BIN_EXE_press");
const PRESSROOM: &str = env!("CARGO_BIN_EXE_pressroom");

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn scratch(name: &str) -> PathBuf {
    let root = PathBuf::from(format!("/tmp/press-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A folder holding a copy of press and stand-ins for pressroom and devdisk that say what
/// they were given.
fn kit(name: &str) -> PathBuf {
    let dir = scratch(name).join("MacOS");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(PRESS, dir.join("press")).unwrap();
    script(&dir.join("pressroom"), "echo \"pressroom $*\"; exit 7");
    script(
        &dir.join("devdisk"),
        "echo \"devdisk $*\"; echo \"PATH=$PATH\"",
    );
    dir
}

fn press(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(dir.join("press"));
    command.args(args).env("PATH", "/usr/bin:/bin");
    output(&mut command)
}

/// Run it, again if a file just written is still open in a child another test forked
/// (ETXTBSY), which is the test harness's race, not press's.
fn output(command: &mut Command) -> Output {
    for _ in 0..50 {
        match command.output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(20)),
            other => return other.unwrap(),
        }
    }
    command.output().unwrap()
}

#[test]
fn passes_allowed_commands_to_the_programs_beside_it() {
    let dir = kit("pass");
    let out = press(&dir, &["status", "--json"]);
    assert_eq!(text(&out.stdout), "pressroom status --json");
    assert_eq!(
        out.status.code(),
        Some(7),
        "the program's own exit code (rule A12)"
    );

    let out = press(&dir, &["disk", "clean", "--need", "4G", "--apply"]);
    let said = text(&out.stdout);
    assert!(
        said.starts_with("devdisk clean --need 4G --apply"),
        "{said}"
    );
    let real = dir.canonicalize().unwrap();
    assert!(
        said.contains(&format!("PATH={}:/usr/bin:/bin", real.display())),
        "devdisk finds the pressroom shipped with it (rule A13): {said}"
    );

    let out = press(&dir, &["sim", "acquire", "--owner", "s1", "--boot"]);
    assert!(text(&out.stdout).starts_with("devdisk sim acquire --owner s1 --boot"));

    let out = press(&dir, &["do", "check", "--param", "script=checks/ok.sh"]);
    assert_eq!(
        text(&out.stdout),
        "pressroom place --here --kind check --param script=checks/ok.sh"
    );
}

#[test]
fn refuses_what_is_not_on_the_allowlist_and_runs_nothing() {
    let dir = kit("refuse");
    for args in [
        &["run", "--", "touch", "/tmp/never"][..],
        &["person", "hold"],
        &["job", "run"],
        &["job", "ssh"],
        &["disk", "clean", "--all-safe", "--allow-review", "--apply"],
        &["push"],
        &["disk"],
    ] {
        let out = press(&dir, args);
        assert_eq!(out.status.code(), Some(64), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?} ran something");
        assert!(text(&out.stderr).starts_with("press: "), "{args:?}");
    }
    let out = press(&dir, &["run", "--", "x"]);
    assert!(
        text(&out.stderr).contains("press do KIND"),
        "says what to do instead"
    );
}

#[test]
fn never_runs_programs_from_path_or_from_where_a_link_points() {
    let dir = kit("path");
    fs::remove_file(dir.join("devdisk")).unwrap();
    // A devdisk on PATH is not used (rule A2).
    let elsewhere = dir.parent().unwrap().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    script(&elsewhere.join("devdisk"), "echo planted");
    let out = output(
        Command::new(dir.join("press"))
            .args(["disk", "status"])
            .env("PATH", &elsewhere),
    );
    assert_eq!(out.status.code(), Some(69));
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).contains("no devdisk beside press"));

    // A link to press runs the programs beside the real press, not beside the link (rule A1).
    let bin = dir.parent().unwrap().join("bin");
    fs::create_dir_all(&bin).unwrap();
    script(&bin.join("pressroom"), "echo wrong pressroom");
    std::os::unix::fs::symlink(dir.join("press"), bin.join("press")).unwrap();
    let out = press(&bin, &["leases"]);
    assert_eq!(text(&out.stdout), "pressroom leases");
}

#[test]
fn allowlist_names_press_alone_and_its_real_path() {
    let dir = kit("allowlist");
    let out = press(&dir, &["allowlist", "--json"]);
    assert!(out.status.success());
    let json = text(&out.stdout);
    let real = dir.canonicalize().unwrap().join("press");
    assert!(
        json.contains(&format!("\"byPath\":[\"{}\"]", real.display())),
        "{json}"
    );
    assert!(json.contains("\"claudeCode\":[\"Bash(press)\",\"Bash(press *)\"]"));
    assert!(!json.contains("Bash(pressroom"));
    let help = text(&press(&dir, &["help"]).stdout);
    assert!(help.contains("press disk clean") && help.contains("Never here: press run"));
}

/// A real daemon and a real repository: `press do` runs the owner's recipe on this machine
/// with no machines.conf, and refuses a parameter the recipe does not allow.
struct World {
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    daemon: Child,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn world() -> World {
    let root = scratch("do");
    let home = root.join("h");
    let repo = root.join("demo");
    fs::create_dir_all(home.join("recipes")).unwrap();
    fs::write(
        home.join("machine.conf"),
        "kind = worker\nshare_away = 1\nmemory_reserve_gb = 0\ndisk_floor_gb = 0\ngrace_hours = 0\n",
    )
    .unwrap();
    fs::write(
        home.join("recipes/demo-check.conf"),
        "repo = demo\nkind = check\nargv = sh {script} {results}\nparam script = checks/*.sh\nthreads = 1\nmemory_gb = 1\ntimeout_minutes = 1\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("checks")).unwrap();
    fs::write(repo.join("checks/ok.sh"), "echo made > \"$1/out.txt\"\n").unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "checks/ok.sh"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "-m",
        "one",
    ]);
    let daemon = Command::new(PRESSROOM)
        .arg("daemon")
        .env("PRESSROOM_HOME", &home)
        .env("PRESSROOM_TEST_LOAD", "0")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let w = World {
        root,
        home,
        repo,
        daemon,
    };
    let until = Instant::now() + Duration::from_secs(10);
    while !w.press(&["status", "--json"]).status.success() {
        assert!(Instant::now() < until, "daemon did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    w
}

impl World {
    fn press(&self, args: &[&str]) -> Output {
        Command::new(PRESS)
            .args(args)
            .current_dir(&self.repo)
            .env("PRESSROOM_HOME", &self.home)
            .env("PRESSROOM_HOLDER", "agent:test")
            .output()
            .unwrap()
    }
}

#[test]
fn press_do_runs_the_recipe_here_without_machines_conf() {
    let w = world();
    assert!(!w.home.join("machines.conf").exists());
    let out = w.press(&[
        "do",
        "check",
        "--param",
        "script=checks/ok.sh",
        "--id",
        "do-1",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let made = fs::read_to_string(w.repo.join("pressroom-results/do-1/out/out.txt")).unwrap();
    assert_eq!(made.trim(), "made");

    let out = w.press(&["do", "check", "--param", "script=../../etc/passwd"]);
    assert!(
        !out.status.success(),
        "a value outside the recipe's patterns is refused"
    );
    let out = w.press(&["do", "deploy"]);
    assert!(!out.status.success(), "no recipe, no run");
}
