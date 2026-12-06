//! press, the agents' allowlist, end to end (contracts/agent-v1.md): it runs only what its
//! table holds, only from its own folder, with an environment of its own.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

const PRESS: &str = env!("CARGO_BIN_EXE_press");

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
        "echo \"devdisk $*\"; echo \"PATH=$PATH\"; echo \"HOME=$HOME\"; echo \"ROOTS=[$DEVDISK_ROOTS]\"; echo \"HOLDER=$PRESSROOM_HOLDER\"",
    );
    dir
}

fn press(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(dir.join("press"));
    command
        .args(args)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp/not-the-home")
        .env("DEVDISK_ROOTS", "/tmp/elsewhere")
        .env("PRESSROOM_HOLDER", "agent:test");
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
        said.contains(&format!("PATH={}:/opt/homebrew/bin:", real.display())),
        "press's own folder first, then the system's, never the caller's (rule A13): {said}"
    );
    assert!(
        !said.contains("HOME=/tmp/not-the-home"),
        "HOME from the user database: {said}"
    );
    assert!(
        said.contains("ROOTS=[]"),
        "DEVDISK_ROOTS is the owner's: {said}"
    );
    assert!(said.contains("HOLDER=agent:test"), "{said}");

    let out = press(&dir, &["sim", "acquire", "--owner", "s1", "--boot"]);
    assert!(text(&out.stdout).starts_with("devdisk sim acquire --owner s1 --boot"));
}

#[test]
fn refuses_what_is_not_on_the_allowlist_and_runs_nothing() {
    let dir = kit("refuse");
    for args in [
        &["run", "--", "touch", "/tmp/never"][..],
        &["person", "hold"],
        &["job", "run"],
        &["job", "ssh"],
        &[
            "disk",
            "clean",
            "--path",
            "/tmp/x",
            "--allow-review",
            "--apply",
        ],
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
        text(&out.stderr).contains("ask for it"),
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
    assert!(
        json.contains(&format!(
            "\"claudeCode\":[\"Bash({0})\",\"Bash({0} *)\",",
            real.display()
        )),
        "the absolute path first: {json}"
    );
    assert!(!json.contains("Bash(pressroom"));
    let help = text(&press(&dir, &["help"]).stdout);
    assert!(help.contains("press disk clean") && help.contains("Never here: press run"));
}

#[test]
fn placed_work_and_recipes_are_not_on_the_allowlist() {
    let dir = kit("place");
    for args in [
        &["do", "check"][..],
        &["place", "--repo", "r", "--kind", "k"],
        &["service", "restart"],
    ] {
        let out = press(&dir, args);
        assert_eq!(out.status.code(), Some(64), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?} ran something");
    }
}

#[test]
fn a_placement_id_that_is_not_a_plain_name_is_refused_before_anything() {
    let out = Command::new(env!("CARGO_BIN_EXE_pressroom"))
        .args([
            "place",
            "--repo",
            "demo",
            "--kind",
            "check",
            "--id",
            "../../outside",
        ])
        .env("PRESSROOM_HOME", "/nonexistent-press-home")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(64));
    assert!(text(&out.stderr).contains("--id is letters"));
}
