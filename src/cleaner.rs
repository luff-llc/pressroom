//! Run the machine owner's disk cleaner without holding admission or the socket.

use crate::{cap, json};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::{
    fs::OpenOptionsExt,
    process::{CommandExt, ExitStatusExt},
};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(secs) = std::env::var("PRESSROOM_TEST_CLEANER_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_secs(secs);
    }
    Duration::from_secs(15 * 60)
}

pub fn run(program: &Path, home: &Path, need: u64) -> (u64, i32) {
    match run_inner(program, home, need) {
        Ok(outcome) => outcome,
        Err(error) => {
            eprintln!("pressroom: cleaner: {error}");
            (0, 127)
        }
    }
}

/// Run the machine owner's `disk_alert` program with the warning as its one argument, for at
/// most a minute. Returns its exit code.
pub fn alert(program: &Path, text: &str) -> i32 {
    let child = Command::new(program)
        .arg(text)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            eprintln!("pressroom: disk_alert: {error}");
            return 127;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().unwrap_or(1),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                const SIGKILL: i32 = 9;
                cap::sys::kill(-(child.id() as i32), SIGKILL);
                let _ = child.wait();
                return 128 + SIGKILL;
            }
        }
    }
}

/// A Homebrew upgrade unlinks the old keg before it links the new one, so for a moment the
/// cleaner's path is missing. Wait out that gap instead of failing the run.
fn wait_for(program: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while !program.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    true
}

fn run_inner(program: &Path, home: &Path, need: u64) -> std::io::Result<(u64, i32)> {
    // A file avoids a full pipe blocking the cleaner or an inherited pipe blocking the
    // daemon after a timeout. Unlink it so it goes away even if the daemon is killed.
    let path = home.join(format!(".cleaner-{}.out", std::process::id()));
    let mut output = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    fs::remove_file(&path)?;
    wait_for(program, Duration::from_secs(30));
    let mut child = Command::new(program)
        // Rule 38: a scan budget of its own, well inside the 15 minutes it is given; devdisk's
        // default 60 s leaves whole categories unread on a busy machine.
        .args(["clean", "--need", &need.to_string(), "--budget", "300s", "--apply", "--json"])
        .env("PRESSROOM_HOME", home)
        // The daemon has pruned its lanes for this need already; devdisk need not ask again.
        .env("PRESSROOM_CLEANER", "1")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .process_group(0)
        .spawn()?;

    let deadline = Instant::now() + timeout();
    let exit = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break status
                    .code()
                    .or_else(|| status.signal().map(|s| 128 + s))
                    .unwrap_or(1)
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            result => {
                const SIGKILL: i32 = 9;
                cap::sys::kill(-(child.id() as i32), SIGKILL);
                let _ = child.wait();
                result?;
                return Ok((0, 128 + SIGKILL));
            }
        }
    };
    output.seek(SeekFrom::Start(0))?;
    // Read only the data that was present when the cleaner ended.
    let mut text = String::new();
    (&output)
        .take(output.metadata()?.len())
        .read_to_string(&mut text)?;
    let freed = json::parse(&text)
        .ok()
        .and_then(|v| v.u64("freedBytes"))
        .unwrap_or(0);
    Ok((freed, exit))
}
