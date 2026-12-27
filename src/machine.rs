//! What the owner declared about this machine, and what can be measured on it.

use crate::admit::{Kind, Limits, Measured, GB};
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where pressroom keeps its files: `$PRESSROOM_HOME`, else `~/.pressroom`.
pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRESSROOM_HOME") {
        return PathBuf::from(dir);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".pressroom")
}

pub struct Layout {
    pub home: PathBuf,
}

impl Layout {
    /// The daemon's last status, shown when it cannot answer in time.
    pub fn snapshot(&self) -> PathBuf {
        self.home.join("status.json")
    }

    /// Serialize offline lease changes with the daemon taking ownership of its socket.
    pub fn lock_startup(&self) -> std::io::Result<fs::File> {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.home)?;
        let home = fs::File::open(&self.home)?;
        home.lock()?;
        Ok(home)
    }

    pub fn socket(&self) -> PathBuf {
        self.home.join("sock")
    }
    pub fn leases(&self) -> PathBuf {
        self.home.join("leases")
    }
    pub fn lanes(&self) -> PathBuf {
        self.home.join("lanes")
    }
    pub fn events(&self) -> PathBuf {
        self.home.join("events.log")
    }
    pub fn config(&self) -> PathBuf {
        self.home.join("machine.conf")
    }
    /// The folders a cleanup tool may touch that pressroom itself creates.
    pub fn built_in_managed(&self) -> Vec<PathBuf> {
        ["lanes", "checkouts", "scratch", "results"]
            .iter()
            .map(|d| self.home.join(d))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub name: String,
    pub limits: Limits,
    /// Folders a cleanup tool may touch, the built-in ones included.
    pub managed: Vec<PathBuf>,
    pub grace_secs: u64,
    pub cleaner: Option<PathBuf>,
    /// Run with one line of text when disk is low (rule 39).
    pub disk_alert: Option<PathBuf>,
    /// Where to send the report (contracts/report-v1.md), if anywhere.
    pub galley: Option<Galley>,
    /// How a running job is held (rule 23).
    pub cap: Cap,
    /// Hold memory at the offer rather than the grant (rule 23, `cap_memory`).
    pub cap_memory_at_offer: bool,
    /// The most one lane's slots may hold together, in bytes (rules 33 and 35).
    pub lane_budget: Option<u64>,
}

/// The `cap` setting (rule 23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    /// Held by the best means here: a scope where one works, else by stopping.
    Hold,
    /// Held by stopping, even where a scope would work.
    Stop,
    /// Measured and charged, not held.
    Measure,
}

impl Cap {
    pub fn name(self) -> &'static str {
        match self {
            Cap::Hold => "hold",
            Cap::Stop => "stop",
            Cap::Measure => "measure",
        }
    }
}

/// The three settings that turn the report on. All three or none.
#[derive(Clone, Debug, PartialEq)]
pub struct Galley {
    /// `https://host[:port]`, nothing after it; `http://` only for a loopback host.
    pub origin: String,
    /// The machine's agent identity configuration.
    pub credential: PathBuf,
    /// The program that sends the report.
    pub sender: PathBuf,
}

/// An address with a scheme, a host and perhaps a port, and nothing else.
pub fn galley_origin(value: &str) -> Option<String> {
    let (scheme, rest) = value.split_once("://")?;
    let host = rest.rsplit_once(':').map_or(rest, |(h, port)| {
        if !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            rest
        }
    });
    let host_ok = !host.is_empty()
        && (host == "[::1]"
            || host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    let loopback = ["localhost", "127.0.0.1", "[::1]"].contains(&host);
    let ok = host_ok && (scheme == "https" || (scheme == "http" && loopback));
    ok.then(|| value.to_string())
}

/// Read `machine.conf`: lines of `key = value`, `#` for comments. Unknown keys and bad
/// values are errors, so a typing mistake never silently loosens a limit.
pub fn load_config(layout: &Layout, total_memory: u64) -> Result<Config, String> {
    let mut config = Config {
        name: hostname(),
        limits: Limits {
            // The careful default: treat an undeclared machine as somebody's own.
            kind: Kind::Workstation,
            share_present: 0.5,
            share_away: 0.75,
            memory_reserve: total_memory / 4,
            disk_floor: 20 * GB,
            disk_undeclared: 0,
            away_after_secs: 300,
            device_slots: 1,
        },
        managed: layout
            .built_in_managed()
            .iter()
            .map(|dir| crate::lease::normalise(dir, Path::new("/")))
            .collect(),
        grace_secs: 24 * 3600,
        cleaner: None,
        disk_alert: None,
        galley: None,
        cap: Cap::Hold,
        cap_memory_at_offer: true,
        lane_budget: None,
    };
    let (mut origin, mut credential, mut sender) = (None, None, None);
    let path = layout.config();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            config.cleaner = shipped_cleaner();
            return Ok(config);
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    for (i, line) in text.lines().enumerate() {
        // A comment starts with `#` at the start of a line or after a space, so a `#`
        // inside a path is part of the path.
        let line = match line.find(" #").or_else(|| line.find("\t#")) {
            _ if line.trim_start().starts_with('#') => "",
            Some(at) => &line[..at],
            None => line,
        }
        .trim();
        if line.is_empty() {
            continue;
        }
        let bad = |why: &str| format!("{} line {}: {why}", path.display(), i + 1);
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| bad("expected key = value"))?;
        let (key, value) = (key.trim(), value.trim());
        let number = || {
            value
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0)
        };
        let share = || number().filter(|n| *n > 0.0 && *n <= 1.0);
        match key {
            "name" if !value.is_empty() => config.name = value.to_string(),
            "kind" => {
                config.limits.kind = match value {
                    "workstation" => Kind::Workstation,
                    "worker" | "server" => Kind::Worker,
                    _ => return Err(bad("kind is workstation, worker or server")),
                }
            }
            "share_present" => {
                config.limits.share_present =
                    share().ok_or_else(|| bad("a share is above 0, up to 1"))?
            }
            "share_away" => {
                config.limits.share_away =
                    share().ok_or_else(|| bad("a share is above 0, up to 1"))?
            }
            "memory_reserve_gb" => {
                config.limits.memory_reserve =
                    (number().ok_or_else(|| bad("expected a number"))? * GB as f64) as u64
            }
            "disk_floor_gb" => {
                config.limits.disk_floor =
                    (number().ok_or_else(|| bad("expected a number"))? * GB as f64) as u64
            }
            "disk_undeclared_gb" => {
                config.limits.disk_undeclared =
                    (number().ok_or_else(|| bad("expected a number"))? * GB as f64) as u64
            }
            "away_after_minutes" => {
                config.limits.away_after_secs =
                    (number().ok_or_else(|| bad("expected a number"))? * 60.0) as u64
            }
            "grace_hours" => {
                config.grace_secs =
                    (number().ok_or_else(|| bad("expected a number"))? * 3600.0) as u64
            }
            "cap" => {
                config.cap = match value {
                    "hold" => Cap::Hold,
                    "stop" => Cap::Stop,
                    "measure" => Cap::Measure,
                    _ => return Err(bad("cap is hold, stop or measure")),
                }
            }
            "cap_memory" => {
                config.cap_memory_at_offer = match value {
                    "offer" => true,
                    "grant" => false,
                    _ => return Err(bad("cap_memory is offer or grant")),
                }
            }
            "device_slots" => {
                config.limits.device_slots = number()
                    .filter(|n| n.fract() == 0.0 && *n <= 64.0)
                    .ok_or_else(|| bad("device_slots is a whole number, 0 to 64"))?
                    as u32
            }
            "lane_budget_gb" => {
                config.lane_budget = Some(
                    (number()
                        .filter(|n| *n > 0.0)
                        .ok_or_else(|| bad("lane_budget_gb is a number of GB above 0"))?
                        * GB as f64) as u64,
                )
            }
            // The simulator pool's cap. devdisk reads it; checked here so a typing
            // mistake stops the daemon instead of silently lifting the cap.
            "sim_max_booted" => {
                if !value.parse::<u32>().is_ok_and(|n| n > 0) {
                    return Err(bad("sim_max_booted is a whole number above 0"));
                }
            }
            "cleaner" => {
                let program = Path::new(value);
                if !program.is_absolute() || program.parent().is_none() {
                    return Err(bad("cleaner must be an absolute path to a program"));
                }
                config.cleaner = Some(program.to_path_buf());
            }
            "disk_alert" => {
                let program = Path::new(value);
                if !program.is_absolute() || program.parent().is_none() {
                    return Err(bad("disk_alert must be an absolute path to a program"));
                }
                config.disk_alert = Some(program.to_path_buf());
            }
            "managed" => {
                let dir = Path::new(value);
                if !dir.is_absolute() || dir.parent().is_none() {
                    return Err(bad("a managed folder is an absolute path, and not /"));
                }
                config
                    .managed
                    .push(crate::lease::normalise(dir, Path::new("/")));
            }
            "galley" => {
                origin =
                    Some(galley_origin(value).ok_or_else(|| {
                        bad("galley is https:// and a host, with nothing after it")
                    })?)
            }
            "galley_credential" | "galley_sender" => {
                let file = Path::new(value);
                if !file.is_absolute()
                    || file.components().any(|c| {
                        matches!(
                            c,
                            std::path::Component::ParentDir | std::path::Component::CurDir
                        )
                    })
                {
                    return Err(bad("expected an absolute path"));
                }
                if key == "galley_credential" {
                    credential = Some(file.to_path_buf());
                } else {
                    sender = Some(file.to_path_buf());
                }
            }
            _ => return Err(bad("unknown setting")),
        }
    }
    config.galley = match (origin, credential, sender) {
        (None, None, None) => None,
        (Some(origin), Some(credential), Some(sender)) => Some(Galley {
            origin,
            credential,
            sender,
        }),
        _ => {
            return Err(format!(
            "{}: galley, galley_credential and galley_sender go together; set all three or none",
            path.display()
        ))
        }
    };
    if config.cleaner.is_none() {
        config.cleaner = shipped_cleaner();
    }
    Ok(config)
}

/// The devdisk shipped beside this executable, if there is one (agent-v1.md rule A15).
fn shipped_cleaner() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?.canonicalize().ok()?;
    let devdisk = me.parent()?.join("devdisk");
    devdisk.is_file().then_some(devdisk)
}

/// How long a program that reads one figure may take. One that hangs would stop the daemon's
/// tick and leave its last figures standing as if they were new.
const ANSWER: Duration = Duration::from_secs(10);

pub fn output(program: &str, args: &[&str]) -> Option<String> {
    output_within(program, args, ANSWER).map(|text| text.trim().to_string())
}

/// All a program prints, if it ends well in time. One that does not is killed, with what it
/// started.
fn output_within(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let until = Instant::now() + limit;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let (done, printed) = std::sync::mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if out.read_to_end(&mut bytes).is_ok() {
                let _ = done.send(bytes);
            }
        });
    }
    let bytes = printed.recv_timeout(limit).ok();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = bytes.filter(|_| status.success())?;
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                const SIGKILL: i32 = 9;
                crate::cap::sys::kill(-(child.id() as i32), SIGKILL);
                // One stuck in the kernel does not end even so; it is not waited for here.
                std::thread::spawn(move || child.wait());
                return None;
            }
        }
    }
}

pub fn hostname() -> String {
    output("hostname", &[])
        .map(|h| h.split('.').next().unwrap_or("").to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "machine".into())
}

pub fn total_memory() -> u64 {
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        return parse_meminfo(&text).unwrap_or(0);
    }
    output("sysctl", &["-n", "hw.memsize"])
        .and_then(|t| t.parse().ok())
        .unwrap_or(0)
}

pub fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    line.split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()
        .map(|kb| kb * 1024)
}

/// Processor ticks since boot, as `(busy, all, processors counted)`.
#[cfg(target_os = "macos")]
fn processor_ticks(threads: u32) -> Option<(u64, u64, u32)> {
    extern "C" {
        // From libSystem, which every program on macOS already links.
        fn mach_host_self() -> u32;
        fn host_statistics(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
    }
    const HOST_CPU_LOAD_INFO: i32 = 3;
    static HOST: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // Ticks in the order user, system, idle, nice.
    let mut ticks = [0u32; 4];
    let mut count = ticks.len() as u32;
    // SAFETY: `ticks` has room for the four counters this flavor writes, and `count`
    // says so; the host port is the caller's own.
    let result = unsafe {
        let host = *HOST.get_or_init(|| mach_host_self());
        host_statistics(host, HOST_CPU_LOAD_INFO, ticks.as_mut_ptr(), &mut count)
    };
    if result != 0 || count < 4 {
        return None;
    }
    let [user, system, idle, nice] = ticks.map(u64::from);
    Some((user + system + nice, user + system + nice + idle, threads))
}

#[cfg(not(target_os = "macos"))]
fn processor_ticks(_threads: u32) -> Option<(u64, u64, u32)> {
    parse_proc_stat(&fs::read_to_string("/proc/stat").ok()?)
}

/// The first line of Linux's `/proc/stat`: `cpu  user nice system idle iowait irq softirq
/// steal ...`. Waiting on a disk is not use of the processor. The ticks are for the whole
/// machine, so the processors are counted from the same file (its `cpuN` lines): this
/// process may be allowed to run on only some of them.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_proc_stat(text: &str) -> Option<(u64, u64, u32)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let n: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|v| v.parse().ok())
        .collect();
    if n.len() < 4 {
        return None;
    }
    let all: u64 = n.iter().sum();
    let idle = n[3] + n.get(4).copied().unwrap_or(0);
    let processors = text
        .lines()
        .filter(|l| {
            l.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count() as u32;
    Some((all - idle, all, processors.max(1)))
}

/// Threads' worth of processor used between two readings of the ticks. The counters on
/// macOS are 32 bits wide and wrap; a reading that went backwards gives nothing.
pub fn busy_between(before: (u64, u64, u32), after: (u64, u64, u32)) -> Option<f64> {
    let all = after.1.checked_sub(before.1)?;
    let busy = after.0.checked_sub(before.0)?;
    (all > 0 && busy <= all).then(|| after.2 as f64 * busy as f64 / all as f64)
}

/// Threads' worth of processor in use since this was last asked, a few seconds ago. The
/// first time, it reads twice a short moment apart.
fn busy(threads: u32) -> Option<f64> {
    #[cfg(debug_assertions)]
    {
        if let Some(fixed) = std::env::var("PRESSROOM_TEST_LOAD")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            return Some(fixed);
        }
    }
    static LAST: Mutex<Option<(u64, u64, u32)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let before = match *last {
        Some(before) => before,
        None => {
            let first = processor_ticks(threads)?;
            std::thread::sleep(std::time::Duration::from_millis(250));
            first
        }
    };
    let Some(after) = processor_ticks(threads) else {
        // Start again from nothing when it can be read once more.
        *last = None;
        return None;
    };
    *last = Some(after);
    busy_between(before, after)
}

fn load1() -> f64 {
    // Debug builds only, for tests: a fixed load, so that a busy machine does not change
    // their result.
    #[cfg(debug_assertions)]
    {
        if let Some(fixed) = std::env::var("PRESSROOM_TEST_LOAD")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            return fixed;
        }
    }
    if let Ok(text) = fs::read_to_string("/proc/loadavg") {
        return parse_load(&text).unwrap_or(0.0);
    }
    output("sysctl", &["-n", "vm.loadavg"])
        .and_then(|t| parse_load(&t))
        .unwrap_or(0.0)
}

/// Linux gives `5.65 6.56 5.72 2/1234 99`; macOS gives `{ 5.65 6.56 5.72 }`.
pub fn parse_load(text: &str) -> Option<f64> {
    text.split_whitespace()
        .find_map(|part| part.parse::<f64>().ok())
}

/// Free disk where `dir` is.
#[derive(Clone, Copy, Debug)]
pub struct Free {
    /// What the floor is kept in (rule 37): on macOS, purgeable data counts.
    pub room: u64,
    /// Whether every reading `room` is made of came back and made sense. One that did not
    /// makes it too small.
    pub read: bool,
    /// Free now, with nothing evicted: what `df` says. `None` when it could not be read.
    pub real: Option<u64>,
}

pub fn disk_free(dir: &Path) -> Free {
    // -P: one line per filesystem; -k: kilobytes. The same on Linux and macOS.
    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    let df = output("df", &["-Pk", &probe.to_string_lossy()])
        .and_then(|t| parse_df(&t));
    // Rule 37: on macOS, purgeable data counts as free, since macOS evicts it as soon as a
    // write needs the space; only Foundation can read that figure, so the devdisk shipped
    // beside this program says it. Elsewhere it is `df` alone.
    let test_room = std::env::var_os("PRESSROOM_TEST_ROOM").filter(|_| cfg!(debug_assertions));
    let purgeable = if let Some(file) = test_room {
        fs::read_to_string(file).ok().map(|text| parse_free(&text))
    } else if cfg!(target_os = "macos") {
        Some(shipped_cleaner().and_then(|devdisk| {
            parse_free(&output_within(&devdisk.to_string_lossy(), &["free"], ANSWER)?)
        }))
    } else {
        None
    };
    Free::of(df, purgeable)
}

impl Free {
    /// From what `df` said and, where purgeable data counts, what the program that counts it
    /// said. That one can't be much under `df`, which leaves such data out: if it is, it is
    /// wrong, and `df` alone would read as a sudden fall.
    fn of(df: Option<u64>, purgeable: Option<Option<u64>>) -> Free {
        let read = match (df, purgeable) {
            (Some(_), None) => true,
            (Some(df), Some(Some(room))) => room.saturating_add(GB) >= df,
            _ => false,
        };
        Free { room: purgeable.flatten().unwrap_or(0).max(df.unwrap_or(0)), read, real: df }
    }
}

/// `devdisk free` prints one number on a line of its own: bytes free counting purgeable data.
/// Without the end of the line, the number may be cut short.
pub fn parse_free(text: &str) -> Option<u64> {
    text.strip_suffix('\n')?.trim().parse::<u64>().ok()
}

/// The size of the filesystem holding `dir`, in bytes; 0 when it cannot be read.
pub fn disk_total(dir: &Path) -> u64 {
    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    output("df", &["-Pk", &probe.to_string_lossy()])
        .and_then(|t| df_sizes(&t))
        .map_or(0, |[total, _, _]| total)
}

pub fn parse_df(text: &str) -> Option<u64> {
    df_sizes(text).map(|[_, _, free]| free)
}

/// Total, used and free, in bytes: the three numbers before the percentage. A filesystem's name
/// may have spaces in it (`//me@host/My Disk 2`), so they are not always the second to fourth
/// words. Without a percentage, the first three numbers in a row.
fn df_sizes(text: &str) -> Option<[u64; 3]> {
    let words: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let from = |at: usize| {
        let kb = |i: usize| words.get(i)?.parse::<u64>().ok()?.checked_mul(1024);
        Some([kb(at)?, kb(at + 1)?, kb(at + 2)?])
    };
    match words.iter().position(|w| w.strip_suffix('%').is_some_and(|n| n.parse::<u64>().is_ok())) {
        Some(percent) => from(percent.checked_sub(3).filter(|at| *at > 0)?),
        None => (1..words.len()).find_map(from),
    }
}

/// Seconds since the person last used the keyboard or pointer. Known on macOS only.
fn idle_secs() -> Option<u64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    parse_hid_idle(&output("ioreg", &["-c", "IOHIDSystem", "-d", "4"])?)
}

pub fn parse_hid_idle(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let nanos: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
    Some(nanos / 1_000_000_000)
}

pub fn measure(home: &Path) -> Measured {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let free = disk_free(home);
    Measured {
        threads,
        busy: busy(threads),
        memory: total_memory(),
        disk_free: free.room,
        disk_real: free.real,
        disk_read: free.read,
        load1: load1(),
        idle_secs: idle_secs(),
    }
}

/// The parts of a measurement that change from second to second.
pub fn remeasure(home: &Path, m: &mut Measured) {
    let free = disk_free(home);
    (m.disk_free, m.disk_real, m.disk_read) = (free.room, free.real, free.read);
    m.load1 = load1();
    // If it cannot be measured this time, say so: the load average stands in (rule 2).
    m.busy = busy(m.threads);
    m.idle_secs = idle_secs();
}

/// Toolchains found on this machine, as `(name, version line)`. Measured, never typed.
/// Where to look for a toolchain: the daemon's PATH, then the folders people usually install
/// into. A daemon started at login by launchd gets only the system PATH, and version managers
/// (rustup, mise, nvm, bun) put their programs under the person's home.
pub fn tool_dirs(path: Option<&str>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut more: Vec<PathBuf> = path
        .unwrap_or("")
        .split(':')
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .collect();
    more.push(PathBuf::from("/opt/homebrew/bin"));
    more.push(PathBuf::from("/usr/local/bin"));
    if let Some(home) = home {
        for sub in [
            ".local/bin",
            ".cargo/bin",
            ".local/share/mise/shims",
            ".bun/bin",
        ] {
            more.push(home.join(sub));
        }
        // Newest first: toolchain and node version folders sort by name.
        for (parent, child) in [(".rustup/toolchains", "bin"), (".nvm/versions/node", "bin")] {
            let mut found: Vec<PathBuf> = fs::read_dir(home.join(parent))
                .map(|entries| entries.flatten().map(|e| e.path().join(child)).collect())
                .unwrap_or_default();
            found.sort_by_key(|p| std::cmp::Reverse(version_key(p)));
            more.extend(found);
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in more {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Sort key for a version folder name: runs of digits compare as numbers, so `1.100` is
/// newer than `1.99` and `v22` than `v9`.
fn version_key(path: &Path) -> Vec<(u64, String)> {
    let name = path
        .parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut key = Vec::new();
    let mut digits = String::new();
    let mut other = String::new();
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !other.is_empty() {
                key.push((0, std::mem::take(&mut other)));
            }
            digits.push(c);
        } else {
            if !digits.is_empty() {
                key.push((digits.parse().unwrap_or(u64::MAX), String::new()));
                digits.clear();
            }
            other.push(c);
        }
    }
    if !digits.is_empty() {
        key.push((digits.parse().unwrap_or(u64::MAX), String::new()));
    }
    if !other.is_empty() {
        key.push((0, other));
    }
    key
}

pub fn toolchains() -> Vec<(String, String)> {
    let path = std::env::var("PATH").ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let dirs = tool_dirs(path.as_deref(), home.as_deref());
    let mut found = Vec::new();
    let probes: [(&str, &str, &[&str]); 5] = [
        ("rustc", "rustc", &["--version"]),
        ("cargo", "cargo", &["--version"]),
        ("bun", "bun", &["--version"]),
        ("node", "node", &["--version"]),
        ("xcode", "xcodebuild", &["-version"]),
    ];
    for (name, program, args) in probes {
        // The first copy that answers: a broken link or a stale shim is passed over.
        let text = dirs
            .iter()
            .map(|dir| dir.join(program))
            .filter(|candidate| candidate.is_file())
            .find_map(|candidate| output_within(&candidate.to_string_lossy(), args, Duration::from_secs(60)))
            .map(|text| text.trim().to_string());
        if let Some(text) = text {
            let line = text.lines().collect::<Vec<_>>().join(", ");
            if !line.is_empty() {
                found.push((name.to_string(), line));
            }
        }
    }
    found
}

pub fn os() -> String {
    output("uname", &["-sr"]).unwrap_or_else(|| std::env::consts::OS.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_are_looked_for_beyond_the_path() {
        let home = std::env::temp_dir().join(format!("pr-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        for dir in [
            ".rustup/toolchains/1.98.0-x/bin",
            ".rustup/toolchains/1.99.1-x/bin",
            ".nvm/versions/node/v9.0.0/bin",
            ".nvm/versions/node/v22.1.0/bin",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let dirs = tool_dirs(Some("/usr/bin:/bin:/usr/bin"), Some(&home));
        assert_eq!(dirs[0], PathBuf::from("/usr/bin"));
        assert_eq!(dirs[1], PathBuf::from("/bin"));
        let usr_bin = Path::new("/usr/bin");
        assert_eq!(dirs.iter().filter(|d| d.as_path() == usr_bin).count(), 1);
        let cargo = dirs.iter().position(|d| d.ends_with(".cargo/bin")).unwrap();
        let newest = dirs
            .iter()
            .position(|d| d.ends_with("1.99.1-x/bin"))
            .unwrap();
        let older = dirs
            .iter()
            .position(|d| d.ends_with("1.98.0-x/bin"))
            .unwrap();
        assert!(cargo < newest && newest < older, "{dirs:?}");
        let v22 = dirs
            .iter()
            .position(|d| d.ends_with("v22.1.0/bin"))
            .unwrap();
        let v9 = dirs.iter().position(|d| d.ends_with("v9.0.0/bin")).unwrap();
        assert!(v22 < v9, "numbers compare as numbers: {dirs:?}");
        assert!(dirs.contains(&home.join(".local/share/mise/shims")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_df_line_is_read_past_a_name_with_spaces_and_never_guessed_at() {
        let line = |l: &str| parse_df(&format!("Filesystem 1024-blocks Used Available Capacity Mounted on\n{l}"));
        assert_eq!(line("//me@host/My Disk 2 100 40 60 40% /Volumes/My Disk 2"), Some(60 * 1024));
        assert_eq!(line("/dev/disk3s1 100 40 60 40% /"), Some(60 * 1024));
        for broken in ["", "/dev/disk3s1 100 40", "/dev/disk3s1 100 40 - 40% /", "df: /x: no such file"] {
            assert_eq!(line(broken), None, "{broken}");
        }
    }

    #[test]
    fn parsers() {
        assert_eq!(parse_load("5.65 6.56 5.72 2/1234 99"), Some(5.65));
        assert_eq!(parse_load("{ 30.12 6.56 5.72 }"), Some(30.12));
        // user nice system idle iowait irq softirq steal: idle and iowait are not use.
        let stat = "cpu  100 20 30 800 40 5 5 0 0 0\ncpu0 1 1 1 1 1 1 1 1 0 0\n";
        assert_eq!(parse_proc_stat(stat), Some((160, 1000, 1)));
        // Sixteen processors, whatever this process is allowed to run on.
        let many: String = (0..16).map(|i| format!("cpu{i} 1 1 1 1\n")).collect();
        assert_eq!(
            parse_proc_stat(&format!("cpu  16 16 16 16\n{many}intr 5\n")),
            Some((48, 64, 16))
        );
        assert_eq!(parse_proc_stat("intr 5\n"), None);
        // A third of 16 threads in use between two readings.
        assert_eq!(busy_between((100, 1000, 16), (460, 2000, 16)), Some(5.76));
        // No time passed, or a counter wrapped: nothing to say.
        assert_eq!(busy_between((100, 1000, 16), (100, 1000, 16)), None);
        assert_eq!(busy_between((100, 1000, 16), (50, 900, 16)), None);
        assert_eq!(
            parse_meminfo("MemTotal:       32000000 kB\nMemFree: 1 kB"),
            Some(32_768_000_000)
        );
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s1 971350180 13000000 130000000 10% /";
        assert_eq!(parse_df(df), Some(130_000_000 * 1024));
        assert_eq!(
            parse_hid_idle("  | \"HIDIdleTime\" = 4200000000\n"),
            Some(4)
        );
        assert_eq!(parse_hid_idle("nothing"), None);
    }

    #[test]
    fn devdisk_free_is_one_number_of_bytes() {
        assert_eq!(parse_free("58100000000\n"), Some(58_100_000_000));
        assert_eq!(parse_free("unknown verb\n"), None);
        assert_eq!(parse_free("581000"), None, "cut short");
        assert_eq!(parse_free(""), None);
    }

    #[test]
    fn free_disk_is_read_only_when_its_parts_agree() {
        let read = |df, purgeable| {
            let free = Free::of(df, purgeable);
            (free.room / GB, free.read)
        };
        assert_eq!(read(Some(13 * GB), None), (13, true));
        assert_eq!(read(Some(13 * GB), Some(Some(37 * GB))), (37, true));
        assert_eq!(read(Some(13 * GB), Some(Some(13 * GB - 5))), (13, true), "taken a moment apart");
        assert_eq!(read(Some(GB / 2), Some(Some(0))), (0, true), "a full disk");
        assert_eq!(read(Some(13 * GB), Some(Some(0))), (13, false));
        assert_eq!(read(Some(13 * GB), Some(None)), (13, false));
        assert_eq!(read(None, Some(Some(37 * GB))), (37, false));
        assert_eq!(read(None, Some(None)), (0, false));
        assert_eq!(read(None, None), (0, false));
    }

    #[test]
    fn a_program_that_hangs_gives_no_answer_and_is_killed() {
        let sh = |script: &str, ms| output_within("/bin/sh", &["-c", script], Duration::from_millis(ms));
        let from = Instant::now();
        assert_eq!(sh("echo 5; sleep 60", 200), None);
        assert_eq!(sh("echo 5; exec >&-; sleep 60", 200), None);
        assert!(from.elapsed() < Duration::from_secs(20));
        assert_eq!(sh("echo 5; exit 3", 20_000), None);
        assert_eq!(sh("echo 5", 20_000).as_deref(), Some("5\n"));
        // More than a pipe holds.
        assert_eq!(sh("head -c 300000 /dev/zero", 20_000).map(|t| t.len()), Some(300_000));
    }

    #[test]
    fn config_file() {
        let home = PathBuf::from(format!("/tmp/pr-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let layout = Layout { home: home.clone() };

        let c = load_config(&layout, 64 * GB).unwrap();
        assert_eq!(c.limits.kind, Kind::Workstation);
        assert_eq!(c.limits.memory_reserve, 16 * GB);
        assert_eq!(c.managed.len(), 4);

        fs::write(
            layout.config(),
            "# omarchy\nname = omarchy\nkind = worker\nshare_away = 1\nmemory_reserve_gb = 4\n\
             disk_floor_gb = 30 # keep room\ngrace_hours = 12\nmanaged = /home/galley/ci\n",
        )
        .unwrap();
        let c = load_config(&layout, 64 * GB).unwrap();
        assert_eq!(c.name, "omarchy");
        fs::write(layout.config(), "sim_max_booted = 3\n").unwrap();
        assert!(load_config(&layout, GB).is_ok());
        for bad in ["sim_max_booted = 0\n", "sim_max_booted = 2.5\n", "sim_max_booted = many\n"] {
            fs::write(layout.config(), bad).unwrap();
            assert!(load_config(&layout, GB).is_err(), "{bad}");
        }
        assert_eq!(c.limits.kind, Kind::Worker);
        assert_eq!(c.limits.share_away, 1.0);
        assert_eq!(c.limits.memory_reserve, 4 * GB);
        assert_eq!(c.limits.disk_floor, 30 * GB);
        assert_eq!(c.grace_secs, 12 * 3600);
        assert_eq!(c.managed.len(), 5);
        fs::write(layout.config(), "managed = /srv/ci#keep\n").unwrap();
        let c = load_config(&layout, GB).unwrap();
        assert!(c.managed[4].to_string_lossy().ends_with("ci#keep"));

        assert!(c.galley.is_none());
        fs::write(
            layout.config(),
            "galley = https://galley.example.test\ngalley_credential = /home/galley/.pressroom/identity.json\n\
             galley_sender = /opt/galley/bin/galley-machine-report\n",
        )
        .unwrap();
        let g = load_config(&layout, GB).unwrap().galley.unwrap();
        assert_eq!(g.origin, "https://galley.example.test");
        assert_eq!(
            g.sender,
            PathBuf::from("/opt/galley/bin/galley-machine-report")
        );
        fs::write(
            layout.config(),
            "galley = http://127.0.0.1:8080\ngalley_credential = /a/b\ngalley_sender = /c/d\n",
        )
        .unwrap();
        assert!(load_config(&layout, GB).is_ok());

        assert_eq!(c.cap, Cap::Hold);
        assert!(c.cap_memory_at_offer);
        assert_eq!(c.limits.device_slots, 1);
        fs::write(
            layout.config(),
            "cap = stop\ncap_memory = grant\ndevice_slots = 0\n",
        )
        .unwrap();
        let c = load_config(&layout, GB).unwrap();
        assert_eq!(c.cap, Cap::Stop);
        assert!(!c.cap_memory_at_offer);
        assert_eq!(c.limits.device_slots, 0);

        for bad in [
            "cap = off",
            "cap_memory = all",
            "device_slots = 1.5",
            "galley = https://galley.example.test",
            "galley = https://galley.example.test\ngalley_credential = /a/b",
            "galley_sender = /c/d",
            "galley = http://galley.example.test\ngalley_credential = /a/b\ngalley_sender = /c/d",
            "galley = https://galley.example.test/v1\ngalley_credential = /a/b\ngalley_sender = /c/d",
            "galley = https://user@galley.example.test\ngalley_credential = /a/b\ngalley_sender = /c/d",
            "galley = https://galley.example.test\ngalley_credential = a/b\ngalley_sender = /c/d",
            "galley = https://galley.example.test\ngalley_credential = /a/../b\ngalley_sender = /c/d",
            "share_present = 1.5",
            "share_away = 0",
            "kind = laptop",
            "threads = 4",
            "managed = /",
            "managed = ci",
            "oops",
        ] {
            fs::write(layout.config(), bad).unwrap();
            assert!(load_config(&layout, GB).is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(&home);
    }
}
