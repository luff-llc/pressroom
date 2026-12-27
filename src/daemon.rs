//! The daemon: one per machine. It is the only thing that admits heavy work, assigns
//! cache lanes, and writes leases. It listens on a socket only its own user can open.

use crate::admit::{self, ahead_of, Class, Decision, InUse, Measured, Request, Said, GB};
use crate::client::Prune;
use crate::json::{self, n, n64, obj, s, Value};
use crate::lease::{self, DeleteRules, Lease, Store, Verdict};
use crate::machine::{self, now, Config, Free, Layout};
use crate::writers::{self, Added, Fall, Root, Tally, Writer, Writers};
use crate::run_line::{self, LineCommits, Revision, STOPPED};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "pressroom.local/1";
/// The report to Galley (contracts/report-v1.md).
pub const REPORT: &str = "pressroom.report/1";
const REPORT_EVERY: Duration = Duration::from_secs(20);
const SENDER_LIMIT: Duration = Duration::from_secs(15);
/// The most a report may weigh as JSON; Galley's sender refuses more.
const REPORT_BYTES: usize = 256 * 1024;
const TICK: Duration = Duration::from_secs(5);
/// How often the ticker refreshes the status snapshot; every answered status refreshes it too.
const SNAPSHOT_EVERY: Duration = Duration::from_secs(30);
/// A job's leases die with its process; the expiry is only a last resort.
const JOB_LEASE_SECS: u64 = 7 * 24 * 3600;
const MAX_LINE: usize = 64 * 1024;
const FIRST_LINE: Duration = Duration::from_secs(10);
const WRITE: Duration = Duration::from_secs(2);
const MAX_PATHS: usize = 32;
/// The longest a person's word stands: a week.
const MAX_SAID_SECS: u64 = 7 * 24 * 3600;
/// How long a stopped daemon's line is kept for its waiters to rejoin in their places
/// (rule 22): a waiting `run` looks for a new daemon for two minutes.
const CARRY_SECS: u64 = 180;

struct Job {
    id: String,
    revision: Option<Revision>,
    stopped: Option<String>,
    control: Option<UnixStream>,
    holder: String,
    label: String,
    class: Class,
    threads: u32,
    memory: u64,
    lane: Option<PathBuf>,
    returning: bool,
    /// The work tree it builds from, when it named one (rule 42).
    tree: Option<PathBuf>,
    pid: Option<u32>,
    started: u64,
    lease_ids: Vec<String>,
    /// It holds a device slot (rule 27).
    device: bool,
    /// It asked for one; inside a job that holds one it shares that job's (rule 26).
    asked_device: bool,
    /// The job it runs inside (rule 26); charged nothing of its own.
    within: Option<String>,
    /// What `run` last measured it to use: threads and bytes (rule 24).
    used: Option<(f64, u64)>,
    held: bool,
    held_secs: f64,
    /// How `run` holds it: `scope`, `stop` or `measure`; `within` for rule 26.
    means: Option<String>,
    /// Its process groups and loose processes, to continue if its `run` dies (rule 28).
    pgid: Option<i32>,
    groups: Vec<i32>,
    pids: Vec<i32>,
    /// What it said it would write (rule 37), and what it is counted at when it did not say.
    disk: Disk,
    /// What `run` last said its processes had written in all, and that figure when free disk
    /// was last measured.
    wrote: Wrote,
    wrote_then: u64,
    /// How much of the disk's fall since it started was its own doing.
    took: u64,
    /// When its `run` started, which with the pid names the process.
    pid_start: Option<u64>,
    told_over: bool,
}

/// Readings of free disk that fail in a row before it is said: about a minute. Until one comes
/// back nothing is cleaned and no one is warned, which must not go unnoticed.
const UNREAD_SAID: u32 = 12;

/// What a job has had written in all: what its `run` said, which takes in processes too
/// short-lived for the daemon, and what the daemon saw.
#[derive(Clone, Copy, Default)]
struct Wrote {
    said: u64,
    seen: u64,
}

impl Wrote {
    /// The larger: a `run` that says too little must not leave its share of a fall to others.
    fn most(self) -> u64 {
        self.said.max(self.seen)
    }
}

/// What a request says of the disk it will use (rule 37).
#[derive(Clone, Copy)]
struct Disk {
    declared: Option<u64>,
    counted: u64,
}

/// Disk kept for a job this daemon no longer runs: one from before a restart, until its `run`
/// is gone, or one that ended, until free disk has been measured since (rule 37).
struct Kept {
    job: String,
    label: String,
    bytes: u64,
    until: Until,
}

/// What `reserved.json` holds, and whether the last write of it failed.
#[derive(Default)]
struct Saved {
    text: String,
    failed: bool,
}

#[derive(Clone, Copy)]
enum Until {
    /// The process, and when it started: a pid alone may be another's by now.
    Gone(u32, u64),
    Measured(Instant),
}

impl Job {
    /// What it was promised and has yet to use (rule 37). Work inside a job is part of it.
    fn reserved(&self) -> u64 {
        if self.within.is_some() {
            return 0;
        }
        self.disk.counted.saturating_sub(self.took)
    }

    /// What it is charged for admission (rule 24).
    fn charge(&self) -> (u32, u64) {
        if self.within.is_some() {
            return (0, 0);
        }
        admit::charge(self.threads, self.memory, self.used)
    }
}

struct Waiter {
    id: String,
    revision: Option<Revision>,
    stopped: Arc<OnceLock<String>>,
    request: Request,
    /// The job it waits inside (rule 26). While that job runs, it holds up no one.
    within: Option<String>,
    holder: String,
    label: String,
    /// Its `run`'s process, by which it is known when it rejoins after a restart.
    pid: Option<u32>,
    since: u64,
    reason: String,
    /// What the cleaner last found when it ran for this request (rule 39).
    cleaned: Option<admit::Cleaned>,
    /// How much of the disk this request will write.
    disk: Disk,
    /// Whether only room (threads, memory or disk) held it at its last pass, and since when
    /// and how often later work has passed it (rule 5).
    held_back: bool,
    hold: Option<admit::Hold>,
}

struct Cleaning {
    need: u64,
    started: Instant,
}

struct State {
    config: Config,
    measured: Measured,
    disk_sample: Instant,
    /// Free disk at the last whole reading, with purgeable data and by `df`: what the next fall
    /// is measured from.
    disk_then: Option<(u64, u64)>,
    /// How many readings in a row came back in part or not at all.
    disk_unread: u32,
    /// When that was last said.
    unread_said: Option<u64>,
    cleaner: Option<Cleaning>,
    /// One worker per lane. While it runs, later releases leave their reservations here.
    trimming: HashMap<PathBuf, Vec<(PathBuf, String)>>,
    /// The last run while below the floor, by its end: when, and the free disk then (rule 39).
    cleaned_below_floor: Option<(u64, u64)>,
    /// Whether the low-disk warning was given since the disk was last at its floor (rule 39).
    warned_low: bool,
    /// Free disk over the last hour, oldest first, at most one a minute: how fast it goes.
    disk_hour: std::collections::VecDeque<(u64, u64)>,
    /// Written since free disk was last measured by what is no job of pressroom's.
    others_wrote: u64,
    /// How many jobs have ended since the daemon started: an end can free disk.
    ended: u64,
    toolchains: Vec<(String, String)>,
    os: String,
    running: Vec<Job>,
    kept: Vec<Kept>,
    /// Who wrote while the disk fell in the last hour (rule 46).
    writers: Tally,
    waiting: Vec<Waiter>,
    commits_by_line: std::collections::HashMap<String, LineCommits>,
    seq: u64,
    /// The line a stopped daemon left, by the process of each waiting `run`: the place
    /// (`seq`) and the time it first queued, kept for it until it rejoins (rule 22).
    carried: std::collections::HashMap<u32, (u64, u64)>,
    started: Instant,
    /// What the person last said (rules 19 to 21). Not kept across a restart.
    person: Option<PersonSays>,
}

#[derive(Clone)]
struct PersonSays {
    said: Said,
    since: u64,
    until: u64,
    holder: String,
}

impl State {
    /// What the person said, if it still stands at `at`.
    fn said(&self, at: u64) -> Said {
        match &self.person {
            Some(p)
                if admit::still_stands(p.said, p.since, p.until, at, self.measured.idle_secs) =>
            {
                p.said
            }
            _ => Said::Nothing,
        }
    }

    /// Take a reading of free disk. Says whether readings have now failed for long enough that
    /// someone should know, which it does once, and at most once an hour.
    #[must_use]
    fn measure_disk(&mut self, new: Free, sample: Instant) -> bool {
        if sample >= self.disk_sample {
            self.disk_sample = sample;
            let free = new.room;
            self.measured.disk_free = free;
            self.measured.disk_real = new.real;
            self.measured.disk_read = new.read;
            // A figure in part is never too large, so what ended jobs left can go by it too.
            self.kept.retain(|k| !matches!(k.until, Until::Measured(ended) if ended < sample));
            if !new.read {
                // Too small a figure: it holds work back, and says nothing else.
                self.disk_unread = self.disk_unread.saturating_add(1);
                let say = self.disk_unread == UNREAD_SAID
                    && self.unread_said.is_none_or(|at| now() >= at + 3600);
                if say {
                    self.unread_said = Some(now());
                }
                return say;
            }
            self.disk_unread = 0;
            // A fall is between two whole readings. What was written meanwhile waits for one.
            if let Some(real) = new.real {
                let then = self.disk_then.replace((free, real));
                let (room, before) = then.unwrap_or((free, real));
                // Where macOS evicts data as a job writes, only the figure that counts that
                // data goes down.
                self.share_fall(before.saturating_sub(real).max(room.saturating_sub(free)));
            }
            if free >= self.config.limits.disk_floor {
                self.cleaned_below_floor = None;
                self.warned_low = false;
            }
            let at = now();
            if self.disk_hour.back().is_none_or(|(last, _)| at >= last + 60) {
                self.disk_hour.push_back((at, free));
            }
            while self.disk_hour.front().is_some_and(|(first, _)| first + 3600 < at) {
                self.disk_hour.pop_front();
            }
        }
        false
    }

    /// The running jobs, by what their processes are known by. Work inside a job is that job's.
    fn roots(&self) -> Vec<Root> {
        let outer = |j: &Job| {
            j.within.as_ref().and_then(|id| self.running.iter().find(|o| &o.id == id)).map(|o| o.id.clone())
        };
        self.running
            .iter()
            .map(|j| {
                let id = outer(j).unwrap_or_else(|| j.id.clone());
                let named = self.running.iter().find(|o| o.id == id).unwrap_or(j);
                Root {
                    writer: Writer::Job {
                        id: id.clone(),
                        holder: named.holder.clone(),
                        label: named.label.clone(),
                    },
                    id,
                    pid: j.pid,
                    groups: j.pgid.iter().chain(&j.groups).copied().collect(),
                    pids: j.pids.clone(),
                }
            })
            .collect()
    }

    /// Take what the daemon itself saw written since its last look (rules 37 and 46): by each
    /// job, and by everything that is no job.
    fn saw_written(&mut self, added: &Added) {
        for job in &mut self.running {
            let seen = added.jobs.get(&job.id).copied().unwrap_or(0);
            job.wrote.seen = job.wrote.seen.saturating_add(seen);
        }
        self.others_wrote = self.others_wrote.saturating_add(added.others);
    }

    /// Disk promised to running work that it has yet to use (rule 37).
    fn reserved(&self) -> u64 {
        self.running
            .iter()
            .map(Job::reserved)
            .chain(self.kept.iter().map(|k| k.bytes))
            .fold(0, u64::saturating_add)
    }

    fn disk_short(&self, need: u64) -> u64 {
        admit::disk_short(
            self.measured.disk_free,
            self.config.limits.disk_floor,
            self.reserved(),
            need,
        )
    }

    /// Who the reserved disk is for, the largest first, said for a person.
    fn reserved_said(&self) -> String {
        let mut held: Vec<(u64, &str, &str)> = self
            .running
            .iter()
            .map(|j| (j.reserved(), j.id.as_str(), j.label.as_str()))
            .chain(self.kept.iter().map(|k| (k.bytes, k.job.as_str(), k.label.as_str())))
            .filter(|(bytes, _, _)| *bytes > 0)
            .collect();
        held.sort_by_key(|(bytes, _, _)| std::cmp::Reverse(*bytes));
        let mut said: Vec<String> = held
            .iter()
            .take(3)
            .map(|(bytes, id, label)| format!("{} for {id} ({label})", admit::bytes(*bytes)))
            .collect();
        if held.len() > 3 {
            said.push(format!("{} more", held.len() - 3));
        }
        said.join(", ")
    }

    /// Count a fall in free disk against the promises of the jobs that wrote (rule 37).
    fn share_fall(&mut self, fall: u64) {
        // Work inside a job is seen by that job's `run` too, so only the outer one counts.
        let jobs = self.running.iter().map(|j| match j.within {
            Some(_) => 0,
            None => j.wrote.most().saturating_sub(j.wrote_then),
        });
        // What is no job's takes its share of the fall, which is then nobody's here.
        let wrote: Vec<u64> = jobs.chain([std::mem::take(&mut self.others_wrote)]).collect();
        for (job, took) in self.running.iter_mut().zip(admit::took(fall, &wrote)) {
            job.took = job.took.saturating_add(took);
            job.wrote_then = job.wrote.most();
        }
    }

    fn in_use(&self) -> InUse {
        InUse {
            threads: self.running.iter().map(|j| j.charge().0).sum(),
            memory: self.running.iter().map(|j| j.charge().1).sum(),
            devices: self.running.iter().filter(|j| j.device).count() as u32,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    layout: Layout,
    store: Store,
}

/// Room the cleaner is asked for beyond what is needed (rule 38).
const CLEAN_SPARE: u64 = 5 * GB;
/// Seconds before the disk still being below its floor is reason to clean again (rule 39).
const BELOW_FLOOR_AGAIN: u64 = 3600;

impl Shared {
    /// Keep the line in `line.json`, in order, so a daemon that replaces this one gives each
    /// waiting `run` back its place when it rejoins (rule 22).
    fn save_line(&self, state: &State) {
        let mut waiters: Vec<&Waiter> = state.waiting.iter().filter(|w| w.pid.is_some()).collect();
        waiters.sort_by_key(|w| w.request.seq);
        let line = Value::Arr(
            waiters
                .iter()
                .map(|w| obj(vec![("pid", n(w.pid.unwrap_or(0))), ("since", n64(w.since))]))
                .collect(),
        );
        let text = json::write(&obj(vec![("at", n64(now())), ("line", line)]));
        let path = self.layout.home.join("line.json");
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }

    /// Wait for the next tick. A test that has written a number to `$PRESSROOM_TEST_STEP` gets
    /// one each time that number goes up, and is told in `stepped` when it is over.
    fn next_tick(&self, last: u64) -> Option<u64> {
        let step = std::env::var_os("PRESSROOM_TEST_STEP").filter(|_| cfg!(debug_assertions));
        let Some(file) = step.filter(|file| Path::new(file).exists()) else {
            std::thread::sleep(TICK);
            return None;
        };
        loop {
            let asked = fs::read_to_string(&file).ok().and_then(|t| t.trim().parse().ok());
            if let Some(asked) = asked.filter(|asked| *asked > last) {
                return Some(asked);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Keep what is reserved in `reserved.json`: a daemon that replaces this one does not know
    /// the running jobs, and must not give their disk away (rule 37).
    fn save_reserved(&self, state: &State, saved: &mut Saved) {
        let entry = |pid: u32, start: u64, job: &str, label: &str, bytes: u64| {
            obj(vec![
                ("pid", n(pid)),
                ("start", s(start.to_string())),
                ("job", s(job)),
                ("label", s(label)),
                ("bytes", n64(bytes)),
            ])
        };
        let jobs = state.running.iter().filter(|j| j.reserved() > 0);
        let running = jobs.filter_map(|j| {
            Some(entry(j.pid?, j.pid_start?, &j.id, &j.label, j.reserved()))
        });
        let kept = state.kept.iter().filter_map(|k| match k.until {
            Until::Gone(pid, start) => Some(entry(pid, start, &k.job, &k.label, k.bytes)),
            Until::Measured(_) => None,
        });
        let text = json::write(&Value::Arr(running.chain(kept).collect()));
        if text == saved.text {
            return;
        }
        let path = self.layout.home.join("reserved.json");
        let tmp = path.with_extension("tmp");
        match fs::write(&tmp, &text).and_then(|()| fs::rename(&tmp, path)) {
            Ok(()) => *saved = Saved { text, failed: false },
            // Tried again each tick, said once.
            Err(why) if !saved.failed => {
                saved.failed = true;
                self.event(vec![("event", s("reserved_not_saved")), ("reason", s(why.to_string()))]);
            }
            Err(_) => {}
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic in one connection must not stop the machine admitting work.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn clean_below_floor(self: &Arc<Self>, state: &mut State) {
        let need = state
            .config
            .limits
            .disk_floor
            .saturating_sub(state.measured.disk_free);
        // Again only when it can find more: the disk lost another GB, or an hour's age on what
        // was too recent.
        let due = state.cleaned_below_floor.is_none_or(|(at, free)| {
            state.measured.disk_free.saturating_add(admit::CLEAN_MOVE) <= free
                || now() >= at + BELOW_FLOOR_AGAIN
        });
        if need > 0 && due {
            self.start_cleaner(state, need, None);
        }
    }

    /// Free disk is another GB lower: write down who wrote meanwhile (rule 46).
    fn tell_fall(&self, room: u64, free: u64, fall: &Fall) {
        self.event(vec![
            ("event", s("disk_fell")),
            ("freeBytes", n64(free)),
            ("roomBytes", n64(room)),
            ("lostBytes", n64(fall.lost)),
            ("overSecs", n64(fall.secs)),
            ("wroteBytes", n64(fall.wrote.values().sum())),
            ("writers", writers::to_json(&fall.wrote)),
        ]);
    }

    /// Say once of each job that it took more of the disk than it said (rule 37). It is told
    /// apart, not stopped: what it would lose is worth more than the disk.
    fn tell_over(&self, state: &mut State) {
        for job in state.running.iter_mut().filter(|j| !j.told_over && j.within.is_none()) {
            let Some(declared) = job.disk.declared.filter(|said| job.took > *said) else {
                continue;
            };
            job.told_over = true;
            self.event(vec![
                ("event", s("disk_over")),
                ("job", s(&job.id)),
                ("holder", s(&job.holder)),
                ("label", s(&job.label)),
                ("declaredBytes", n64(declared)),
                ("tookBytes", n64(job.took)),
            ]);
        }
    }

    /// Half the floor left: cleaning is not keeping up, so tell someone, once, before work and
    /// whatever else lives on this disk starts to fail (rule 39).
    fn warn_low(self: &Arc<Self>, state: &mut State) {
        let (free, floor) = (state.measured.disk_free, state.config.limits.disk_floor);
        if state.warned_low || !state.measured.disk_read || floor == 0 || free > floor / 2 {
            return;
        }
        state.warned_low = true;
        let (secs, lost) = state.disk_hour.front().map_or((0, 0), |(at, then)| {
            (now().saturating_sub(*at), then.saturating_sub(free))
        });
        self.event(vec![
            ("event", s("disk_low")),
            ("freeBytes", n64(free)),
            ("floorBytes", n64(floor)),
            ("lostBytes", n64(lost)),
            ("overSecs", n64(secs)),
            ("writers", writers::to_json(&state.writers)),
        ]);
        let mut text = format!(
            "{} is low on disk: {} free, floor {}",
            state.config.name,
            admit::bytes(free),
            admit::bytes(floor)
        );
        if lost > 0 {
            text.push_str(&format!(", {} less than {} ago", admit::bytes(lost), ago(secs)));
        }
        if let Some((who, wrote)) = writers::top(&state.writers).first() {
            text.push_str(&format!(". Most was written by {}, {}", who.said(), admit::bytes(*wrote)));
        }
        text.push_str(". `press disk status` there says what can go.");
        self.alert(state, text);
    }

    /// Take a reading of free disk, and tell someone if there has been none for a while: until
    /// there is, nothing is cleaned and a low disk would go untold.
    fn take_disk(self: &Arc<Self>, state: &mut State, new: Free, sample: Instant) {
        if state.measure_disk(new, sample) {
            self.event(vec![("event", s("disk_not_read"))]);
            let text = format!(
                "{} cannot read its free disk: `df` or `devdisk free` fails or makes no sense. \
                 Until it can, nothing is cleaned, low disk is not told, and work may wait.",
                state.config.name
            );
            self.alert(state, text);
        }
    }

    /// Run the owner's `disk_alert` program, if there is one, with one line of text.
    fn alert(self: &Arc<Self>, state: &State, text: String) {
        let Some(program) = state.config.disk_alert.clone() else {
            return;
        };
        let shared = self.clone();
        std::thread::spawn(move || {
            let exit = crate::cleaner::alert(&program, &text);
            if exit != 0 {
                shared.event(vec![("event", s("disk_alert_failed")), ("exit", n(exit))]);
            }
        });
    }

    fn start_cleaner(self: &Arc<Self>, state: &mut State, need: u64, waiter: Option<u64>) {
        // A figure that was not read in full is too small, and nothing is deleted on its word.
        if state.cleaner.is_some() || !state.measured.disk_read {
            return;
        }
        let program = state.config.cleaner.clone();
        let budget = state.config.lane_budget;
        let started = Instant::now();
        state.cleaner = Some(Cleaning { need, started });
        if state.measured.disk_free < state.config.limits.disk_floor {
            state.cleaned_below_floor = Some((now(), state.measured.disk_free));
        }
        let shared = self.clone();
        std::thread::spawn(move || {
            let ask = |request: &Value| match request.str("op") {
                Some("prune-begin") => prune_begin(&shared, request),
                _ => release(&shared, request),
            };
            // Rule 40: the lanes are pressroom's own, so free slots are pruned first.
            let pruned = crate::client::prune_with(
                &shared.layout, Prune::daemon("pressroom:disk"), None, &[], budget, true, &ask,
            );
            shared.event(vec![
                ("event", s("lanes_pruned")),
                ("needBytes", n64(need)),
                ("freedBytes", n64(pruned)),
                ("secs", n64(started.elapsed().as_secs())),
            ]);
            // Devdisk's safe findings cost nobody anything, so it is asked for room to spare:
            // freeing the exact shortfall leaves the disk at the floor, short again at once.
            let still = need.saturating_add(CLEAN_SPARE).saturating_sub(pruned);
            let mut freed = pruned;
            if let (Some(program), true) = (program, still > 0) {
                let (cleaned, exit) = crate::cleaner::run(&program, &shared.layout.home, still);
                freed += cleaned;
                shared.event(vec![
                    ("event", s("cleaner_ran")),
                    ("needBytes", n64(still)),
                    ("freedBytes", n64(cleaned)),
                    ("exit", n(exit)),
                    ("secs", n64(started.elapsed().as_secs())),
                ]);
            }
            // Still short after the cleaner: lower the lane budgets in turn for the rest. Builds
            // are rebuilt; work waiting for disk would otherwise wait for a person.
            let rest = need.saturating_sub(freed);
            if rest > 0 {
                let deeper = crate::client::prune_for_need(
                    &shared.layout, Prune::daemon("pressroom:disk"), rest, budget, &ask,
                );
                freed += deeper;
                shared.event(vec![
                    ("event", s("lanes_pruned_below_budget")),
                    ("needBytes", n64(rest)),
                    ("freedBytes", n64(deeper)),
                    ("secs", n64(started.elapsed().as_secs())),
                ]);
            }
            let sample = Instant::now();
            let free = machine::disk_free(&shared.layout.home);
            {
                let mut state = shared.lock();
                shared.take_disk(&mut state, free, sample);
                state.cleaner = None;
                if state.cleaned_below_floor.is_some() {
                    state.cleaned_below_floor = Some((now(), state.measured.disk_free));
                }
                let mark = admit::Cleaned {
                    freed,
                    at: now(),
                    free: state.measured.disk_free,
                    ended: state.ended,
                };
                if let Some(w) = state
                    .waiting
                    .iter_mut()
                    .find(|w| Some(w.request.seq) == waiter)
                {
                    w.cleaned = Some(mark);
                }
            }
            shared.changed.notify_all();
        });
    }

    fn disk_wait(self: &Arc<Self>, state: &mut State, seq: u64, disk: Disk) -> Option<String> {
        let floor = state.config.limits.disk_floor;
        let free = state.measured.disk_free;
        if state.disk_short(disk.counted) == 0 {
            return None;
        }
        let mut reason = format!(
            "needs {} above the {} floor, {} free",
            admit::bytes(disk.counted),
            admit::bytes(floor),
            admit::bytes(free)
        );
        if !state.measured.disk_read {
            reason.push_str(" (not read in full; tried again within 5 s)");
        }
        if disk.counted > 0 && state.reserved() > 0 {
            if let Some(real) = state.measured.disk_real.filter(|r| free.saturating_sub(*r) >= GB) {
                reason.push_str(&format!(" ({} of it now)", admit::bytes(real)));
            }
            reason.push_str(&format!(", of which kept: {}", state.reserved_said()));
        }
        if disk.declared.is_none() && disk.counted > 0 {
            reason.push_str("; counted so because it gave no --disk-gb");
        }
        // Held only by what running work was promised: its end gives that back, so nothing is
        // deleted for it. Only a shortage there would be anyway is the cleaner's.
        let need = admit::disk_short(free, floor, 0, disk.counted);
        if need == 0 {
            return Some(reason);
        }
        let at = now();
        let cleaned = state
            .waiting
            .iter()
            .find(|w| w.request.seq == seq)
            .and_then(|w| w.cleaned);
        // Rule 39: once per change in free disk or ended job, at most every CLEAN_GAP.
        let next = admit::clean_next(cleaned.as_ref(), free, state.ended, at);
        if next.is_ok() {
            self.start_cleaner(state, need, Some(seq));
        }
        if let Some(running) = &state.cleaner {
            reason.push_str(&format!(
                "; freeing {} with devdisk, for {} s",
                admit::bytes(running.need),
                running.started.elapsed().as_secs()
            ));
        } else if let Some(last) = cleaned {
            reason.push_str(&format!(
                "; devdisk freed {}, {} still needed ({} ago)",
                admit::bytes(last.freed),
                admit::bytes(need),
                ago(at.saturating_sub(last.at))
            ));
            if let Err(next) = next {
                reason.push_str(&format!(
                    "; next check in {} (sooner after a job ends or free disk moves by 1 GB)",
                    ago(next.saturating_sub(at))
                ));
            }
        }
        Some(reason)
    }

    fn event(&self, fields: Vec<(&str, Value)>) {
        let mut all = vec![("at", n64(now()))];
        all.extend(fields);
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.layout.events())
        {
            let _ = writeln!(f, "{}", json::write(&obj(all)));
        }
    }
}

/// Why the daemon did not run: another daemon already owns this home, or something else.
pub enum ServeError {
    AlreadyRunning(String),
    Failed(String),
}

impl From<String> for ServeError {
    fn from(why: String) -> Self {
        ServeError::Failed(why)
    }
}

pub fn serve(home: PathBuf) -> Result<(), ServeError> {
    let layout = Layout { home };
    fs::create_dir_all(&layout.home)
        .map_err(|e| format!("cannot create {:?}: {e}", layout.home))?;
    let _ = fs::set_permissions(&layout.home, fs::Permissions::from_mode(0o700));
    let measured = machine::measure(&layout.home);
    let config = machine::load_config(&layout, measured.memory)?;
    for dir in layout.built_in_managed() {
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir:?}: {e}"))?;
    }
    let startup = layout
        .lock_startup()
        .map_err(|e| format!("cannot lock daemon home: {e}"))?;
    let socket = layout.socket();
    claim(&layout).map_err(ServeError::AlreadyRunning)?;
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)
        .map_err(|e| ServeError::Failed(format!("cannot listen on {}: {e}", socket.display())))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot protect the socket: {e}"))?;

    let store = Store::new(layout.leases());
    store.sweep(now());
    let carried = read_line_left(&layout);
    let kept = read_reserved(&layout);
    drop(startup);
    let budget = admit::budget(&config.limits, &measured, Said::Nothing);
    eprintln!(
        "pressroom: {} offers {} of {} threads and {} of memory; listening on {}",
        config.name,
        budget.threads,
        measured.threads,
        admit::bytes(budget.memory),
        socket.display()
    );
    let (disk_free, disk_real, disk_read) = (measured.disk_free, measured.disk_real, measured.disk_read);
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            config,
            measured,
            disk_sample: Instant::now(),
            disk_then: disk_real.filter(|_| disk_read).map(|real| (disk_free, real)),
            disk_unread: 0,
            unread_said: None,
            cleaner: None,
            trimming: HashMap::new(),
            cleaned_below_floor: None,
            warned_low: false,
            disk_hour: [(now(), disk_free)].into(),
            others_wrote: 0,
            ended: 0,
            toolchains: machine::toolchains(),
            os: machine::os(),
            running: Vec::new(),
            kept,
            writers: Tally::new(),
            waiting: Vec::new(),
            commits_by_line: std::collections::HashMap::new(),
            seq: carried.len() as u64,
            carried,
            started: Instant::now(),
            person: None,
        }),
        changed: Condvar::new(),
        layout,
        store,
    });

    shared.clean_below_floor(&mut shared.lock());

    let ticker = shared.clone();
    let mut snapshot_at = Instant::now() - SNAPSHOT_EVERY;
    let mut saved = Saved::default();
    let mut writers = Writers::default();
    if let Some(real) = disk_real.filter(|_| disk_read) {
        writers.measured(disk_free, real, now());
    }
    std::thread::spawn(move || {
        // What was written before the daemon started belongs to no fall it sees.
        writers.look(&[]);
        let mut stepped = 0;
        loop {
            let step = ticker.next_tick(stepped);
            // Measure outside the lock: it runs other programs.
            let mut fresh = ticker.lock().measured.clone();
            // Outside the lock too: it reads every process.
            let roots = ticker.lock().roots();
            let added = writers.look(&roots);
            let sample = Instant::now();
            machine::remeasure(&ticker.layout.home, &mut fresh);
            ticker.store.sweep(now());
            // It runs `ps`, so outside the lock as well.
            let gone: Vec<(u32, u64)> = {
                let kept: Vec<Until> = ticker.lock().kept.iter().map(|k| k.until).collect();
                kept.into_iter()
                    .filter_map(|until| match until {
                        Until::Gone(pid, start) if !still_runs(pid, start) => Some((pid, start)),
                        _ => None,
                    })
                    .collect()
            };
            {
                // A job's leases last as long as the job, however long that is.
                let mut state = ticker.lock();
                state.saw_written(&added);
                let read = Free { room: fresh.disk_free, real: fresh.disk_real, read: fresh.disk_read };
                ticker.take_disk(&mut state, read, sample);
                if let Some(real) = read.real.filter(|_| read.read) {
                    if let Some(fall) = writers.measured(read.room, real, now()) {
                        ticker.tell_fall(read.room, real, &fall);
                    }
                }
                state.writers = writers.last_hour(now());
                fresh.disk_free = state.measured.disk_free;
                fresh.disk_real = state.measured.disk_real;
                fresh.disk_read = state.measured.disk_read;
                state.measured = fresh;
                state.kept.retain(|k| !matches!(k.until, Until::Gone(pid, start) if gone.contains(&(pid, start))));
                ticker.save_reserved(&state, &mut saved);
                ticker.tell_over(&mut state);
                ticker.clean_below_floor(&mut state);
                ticker.warn_low(&mut state);
                let at = now();
                if state.person.is_some() && state.said(at) == Said::Nothing {
                    let ended = state.person.take();
                    if let Some(p) = ended {
                        ticker.event(vec![
                            ("event", s("person_says_ended")),
                            ("mode", s(p.said.name())),
                            ("holder", s(&p.holder)),
                        ]);
                    }
                }
                // The lane queue keeps each ticket through the end of its scan.
                let trims = state.trimming.values().flatten().map(|(_, id)| id.clone());
                let renew: Vec<String> = state
                    .running
                    .iter()
                    .flat_map(|j| j.lease_ids.iter().cloned())
                    .chain(trims)
                    .collect();
                drop(state);
                // Lease files are read and written outside the lock: on a busy disk that takes
                // seconds, and status, leases and runs would wait behind it.
                for id in &renew {
                    if let Some(mut lease) = ticker.store.get(id) {
                        if lease.expires.saturating_sub(at) < JOB_LEASE_SECS / 2 {
                            lease.expires = at + JOB_LEASE_SECS;
                            let _ = ticker.store.put(&lease);
                        }
                    }
                }
            }
            ticker.changed.notify_all();
            // What `pressroom status` shows when the daemon cannot answer in time.
            if snapshot_at.elapsed() >= SNAPSHOT_EVERY {
                snapshot_at = Instant::now();
                write_snapshot(&ticker.layout.snapshot(), &status(&ticker));
            }
            if let Some(step) = step {
                stepped = step;
                let _ = fs::write(ticker.layout.home.join("stepped"), step.to_string());
            }
        }
    });

    let galley = shared.lock().config.galley.clone();
    if let Some(galley) = galley {
        let reporter = shared.clone();
        std::thread::spawn(move || report_loop(&reporter, &galley));
    }

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        std::thread::spawn(move || {
            if let Err(why) = handle(&shared, stream) {
                // The other side is gone or sent rubbish; nothing more to do for it.
                let _ = why;
            }
        });
    }
    Ok(())
}

/// One daemon per home. The first to create `daemon.pid` is it; a file left by a daemon
/// that is gone is replaced.
fn claim(layout: &Layout) -> Result<(), String> {
    let file = layout.home.join("daemon.pid");
    for _ in 0..3 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
        {
            Ok(mut f) => {
                return writeln!(f, "{}", std::process::id())
                    .map_err(|e| format!("cannot write {}: {e}", file.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let other = fs::read_to_string(&file)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok());
                let young = fs::metadata(&file)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_none_or(|age| age < Duration::from_secs(5));
                // A live daemon is never replaced, even when its socket does not answer this
                // process (a sandbox can refuse the connection). Only a file left by a process
                // that is gone, or whose number now belongs to another program, is replaced.
                let running = match other {
                    Some(pid) => lease::pid_alive(pid) && is_pressroom(pid),
                    None => young,
                };
                if running {
                    return Err(format!(
                        "a pressroom daemon (process {}) is already running on {}",
                        other.map_or("starting".to_string(), |p| p.to_string()),
                        layout.home.display()
                    ));
                }
                let _ = fs::remove_file(&file);
            }
            Err(e) => return Err(format!("cannot write {}: {e}", file.display())),
        }
    }
    Err("another pressroom daemon is starting on this home".into())
}

/// Whether process `pid` runs a program named pressroom. When it cannot be told, it is
/// taken to be one: keeping a daemon is the safe mistake.
fn is_pressroom(pid: u32) -> bool {
    machine::output("ps", &["-o", "comm=", "-p", &pid.to_string()]).is_none_or(|name| {
        name.is_empty() || name.rsplit('/').next().is_some_and(|n| n.starts_with("pressroom"))
    })
}

fn send(stream: &mut UnixStream, value: &Value) -> Result<(), String> {
    let mut line = json::write(value);
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

fn refuse(stream: &mut UnixStream, reason: impl Into<String>) -> Result<(), String> {
    send(
        stream,
        &obj(vec![
            ("ok", Value::Bool(false)),
            ("state", s("refused")),
            ("reason", s(reason)),
        ]),
    )
}

/// One line, bounded. `Ok(None)` at end of stream.
fn read_line(reader: &mut BufReader<UnixStream>) -> Result<Option<Value>, String> {
    let mut line = Vec::new();
    let mut limited = std::io::Read::take(&mut *reader, MAX_LINE as u64 + 1);
    let read = limited
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > MAX_LINE {
        return Err("request too long".into());
    }
    let text = std::str::from_utf8(&line).map_err(|_| "request is not utf-8")?;
    json::parse(text.trim()).map(Some)
}

fn handle(shared: &Arc<Shared>, stream: UnixStream) -> Result<(), String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut stream = stream;
    // A client that connects and says nothing, or stops reading, is dropped: it must
    // not hold a thread, or its place in the queue, for ever.
    let _ = stream.set_read_timeout(Some(FIRST_LINE));
    let _ = stream.set_write_timeout(Some(WRITE));
    let request = match read_line(&mut reader) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(why) => return refuse(&mut stream, format!("bad request: {why}")),
    };
    match request.str("op") {
        Some("run") => run(shared, &mut stream, &mut reader, &request),
        Some("stop") => reply_to(&mut stream, stop(shared, &request)),
        Some("status") => {
            let status = status(shared);
            let sent = send(&mut stream, &status);
            write_snapshot(&shared.layout.snapshot(), &status);
            sent
        }
        Some("lease") => {
            let reply = {
                let _state = shared.lock();
                add_lease(&shared.store, &request)
            };
            reply_to(&mut stream, reply)
        }
        Some("room") => {
            let reply = room(shared, &request);
            reply_to(&mut stream, reply)
        }
        Some("release") => {
            let reply = release(shared, &request);
            reply_to(&mut stream, reply)
        }
        Some("delete-begin") => {
            let reply = delete_begin(shared, &request);
            reply_to(&mut stream, reply)
        }
        Some("delete-end") | Some("prune-end") => {
            let reply = release(shared, &request);
            reply_to(&mut stream, reply)
        }
        Some("prune-begin") => {
            let reply = prune_begin(shared, &request);
            reply_to(&mut stream, reply)
        }
        Some("person-says") => {
            let reply = person_says(shared, &request);
            reply_to(&mut stream, reply)
        }
        _ => refuse(&mut stream, "unknown op"),
    }
}

fn reply_to(stream: &mut UnixStream, reply: Result<Value, String>) -> Result<(), String> {
    match reply {
        Ok(value) => send(stream, &value),
        Err(reason) => refuse(stream, reason),
    }
}

fn text(request: &Value, key: &str, default: &str, max: usize) -> Result<String, String> {
    // A field of the wrong type is refused, never replaced by the default.
    let value = match request.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::Str(value)) => value.as_str(),
        _ => return Err(format!("{key} must be text")),
    };
    if value.is_empty() || value.len() > max || value.chars().any(|c| c.is_control()) {
        return Err(format!("{key} must be 1 to {max} printable characters"));
    }
    Ok(value.to_string())
}

/// Paths from a request: absolute, normalised, bounded in number.
fn paths(request: &Value, key: &str) -> Result<Vec<PathBuf>, String> {
    let given = match request.get(key) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Arr(items)) if items.iter().all(|i| matches!(i, Value::Str(_))) => {
            request.strings(key)
        }
        _ => return Err(format!("{key} must be a list of paths")),
    };
    if given.len() > MAX_PATHS {
        return Err(format!("at most {MAX_PATHS} paths"));
    }
    given
        .iter()
        .map(|p| {
            let path = Path::new(p);
            if !path.is_absolute() || p.len() > 4096 {
                return Err(format!("{key} must be absolute paths"));
            }
            let path = lease::normalise(path, Path::new("/"));
            if path.parent().is_none() {
                return Err("the root folder cannot be leased".into());
            }
            Ok(path)
        })
        .collect()
}

/// A lane name is one path part: letters, digits, dot, dash, underscore.
fn part(request: &Value, key: &str, default: &str) -> Result<String, String> {
    let value = request.str(key).unwrap_or(default);
    let ok = !value.is_empty()
        && value.len() <= 64
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if ok {
        Ok(value.to_string())
    } else {
        Err(format!("{key} must be letters, digits, '.', '-' or '_'"))
    }
}

/// The line a daemon that stopped within `CARRY_SECS` left: each waiting `run`'s process
/// → its place, counted from 1, and when it first queued.
fn read_line_left(layout: &Layout) -> std::collections::HashMap<u32, (u64, u64)> {
    let mut out = std::collections::HashMap::new();
    let Some(left) = fs::read_to_string(layout.home.join("line.json"))
        .ok()
        .and_then(|t| json::parse(&t).ok())
    else {
        return out;
    };
    if left.u64("at").is_none_or(|at| now().saturating_sub(at) > CARRY_SECS) {
        return out;
    }
    if let Some(Value::Arr(line)) = left.get("line") {
        for (i, w) in line.iter().enumerate() {
            if let (Some(pid), Some(since)) = (w.u64("pid"), w.u64("since")) {
                if let Ok(pid) = u32::try_from(pid) {
                    out.insert(pid, (i as u64 + 1, since));
                }
            }
        }
    }
    out
}

/// When a process started, in the system's own units. `None` once it is gone.
fn started_at(pid: u32) -> Option<u64> {
    crate::cap::sys::sample(i32::try_from(pid).ok()?).map(|p| p.start)
}

/// Whether the `run` that started then still runs. One that is there but cannot be read just
/// now is taken to be it, if it is a pressroom: keeping its disk is the safe mistake.
fn still_runs(pid: u32, start: u64) -> bool {
    lease::pid_alive(pid) && started_at(pid).is_none_or(|now| now == start) && is_pressroom(pid)
}

/// What a daemon before this one had promised jobs whose `run` still lives (rule 37).
fn read_reserved(layout: &Layout) -> Vec<Kept> {
    let Some(Value::Arr(left)) = fs::read_to_string(layout.home.join("reserved.json"))
        .ok()
        .and_then(|t| json::parse(&t).ok())
    else {
        return Vec::new();
    };
    left.iter()
        .filter_map(|entry| {
            let pid = pid_of(entry).filter(|pid| *pid != std::process::id())?;
            let start = entry.str("start")?.parse().ok()?;
            if !still_runs(pid, start) {
                return None;
            }
            Some(Kept {
                job: entry.str("job")?.to_string(),
                label: entry.str("label")?.to_string(),
                bytes: entry.u64("bytes")?,
                until: Until::Gone(pid, start),
            })
        })
        .collect()
}

fn pid_of(request: &Value) -> Option<u32> {
    request
        .u64("pid")
        .and_then(|p| u32::try_from(p).ok())
        .filter(|p| *p > 0)
}

fn stop(shared: &Shared, request: &Value) -> Result<Value, String> {
    let line = run_line::field(request, "line")?.ok_or("stop needs a line")?;
    run_line::validate_line(&line)?;
    let commit = run_line::field(request, "commit")?;
    if let Some(commit) = &commit {
        run_line::validate_commit(commit)?;
    }
    let mut state = shared.lock();
    let ids = stop_matching(
        shared,
        &mut state,
        &line,
        |sha| commit.as_ref().is_none_or(|commit| sha.eq_ignore_ascii_case(commit)),
        "stopped",
        &format!("stopped on {line}"),
    );
    shared.save_line(&state);
    drop(state);
    shared.changed.notify_all();
    Ok(obj(vec![("ok", Value::Bool(true)), ("stopped", json::strs(&ids))]))
}

fn stop_matching(
    shared: &Shared,
    state: &mut State,
    line: &str,
    matches_commit: impl Fn(&str) -> bool,
    event: &str,
    reason: &str,
) -> Vec<String> {
    let matches = |revision: &Option<Revision>| {
        revision.as_ref().is_some_and(|r| r.line == line && matches_commit(&r.commit))
    };
    let mut ids = Vec::new();
    let mut record = |id: &str, revision: &Option<Revision>| {
        shared.event(vec![
            ("event", s(event)),
            ("job", s(id)),
            ("line", s(line)),
            ("commit", revision.as_ref().map_or(Value::Null, |r| s(&r.commit))),
            ("reason", s(reason)),
        ]);
        ids.push(id.to_string());
    };
    state.waiting.retain(|waiter| {
        if !matches(&waiter.revision) {
            return true;
        }
        let _ = waiter.stopped.set(reason.to_string());
        record(&waiter.id, &waiter.revision);
        false
    });
    for job in &mut state.running {
        if job.stopped.is_none() && matches(&job.revision) {
            job.stopped = Some(reason.to_string());
            if let Some(mut control) = job.control.take() {
                let _ = send(&mut control, &stop_message(reason));
            }
            record(&job.id, &job.revision);
        }
    }
    ids
}

fn stop_message(reason: &str) -> Value {
    obj(vec![("state", s("stopped")), ("reason", s(reason)), ("exit", n(STOPPED))])
}

fn refuse_stopped(stream: &mut UnixStream, reason: &str) -> Result<(), String> {
    send(stream, &obj(vec![
        ("ok", Value::Bool(false)),
        ("state", s("refused")),
        ("reason", s(reason)),
        ("exit", n(STOPPED)),
    ]))
}

fn run(
    shared: &Arc<Shared>,
    stream: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    request: &Value,
) -> Result<(), String> {
    let parsed = (|| -> Result<_, String> {
        let holder = text(request, "holder", "unknown", 128)?;
        let label = text(request, "label", "work", 200)?;
        // A field of the wrong type is refused, never quietly replaced by a default.
        let class = match request.get("class") {
            None | Some(Value::Null) => Class::Batch,
            Some(Value::Str(name)) => {
                Class::parse(name).ok_or("class is waiting, gate or batch")?
            }
            _ => return Err("class is waiting, gate or batch".into()),
        };
        let threads = match request.get("threads") {
            None | Some(Value::Null) => 1,
            Some(Value::Num(t)) if *t >= 1.0 && t.fract() == 0.0 => t.min(4096.0) as u32,
            _ => return Err("threads must be a whole number, 1 or more".into()),
        };
        let memory = match request.get("memoryGb") {
            None | Some(Value::Null) => GB,
            Some(Value::Num(gb)) if *gb >= 0.0 => (gb.min(1.0e6) * GB as f64) as u64,
            _ => return Err("memoryGb must be a number, 0 or more".into()),
        };
        let declared = match request.get("diskGb") {
            None => None,
            Some(Value::Num(gb)) if gb.is_finite() && *gb >= 0.0 => {
                Some((gb * GB as f64).ceil() as u64)
            }
            _ => return Err("diskGb must be a number, 0 or more".into()),
        };
        let mut tree = None;
        let lane = match request.get("lane") {
            None | Some(Value::Null) => None,
            Some(lane @ Value::Obj(_)) => {
                // One toolchain, one lane, however it is spelled (rule 29).
                let toolchain = part(lane, "toolchain", crate::lane::NO_TOOLCHAIN)?;
                // The work tree it builds from (rule 42); unknown keeps the slot whole.
                tree = match lane.get("tree") {
                    None | Some(Value::Null) => None,
                    Some(Value::Str(t)) if t.starts_with('/') && t.len() <= 4096 => {
                        Some(PathBuf::from(t))
                    }
                    _ => return Err("lane tree must be an absolute path".into()),
                };
                Some((
                    part(lane, "repo", "")?,
                    crate::lane::canonical_toolchain(&toolchain),
                ))
            }
            _ => return Err("lane must name a repo".into()),
        };
        // A job's leases live while its process does, so the process must exist.
        if let Some(pid) = request.get("pid") {
            let alive =
                matches!(pid, Value::Num(_)) && pid_of(request).is_some_and(lease::pid_alive);
            if !alive {
                return Err("pid must be a running process".into());
            }
        }
        let leased = paths(request, "leases")?;
        let kind = request.str("leaseKind").unwrap_or("cache").to_string();
        if kind == "delete" || kind == "prune" || !lease::KINDS.contains(&kind.as_str()) {
            return Err("unknown lease kind".to_string());
        }
        let device = match request.get("device") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            _ => return Err("device must be true or false".into()),
        };
        let within = match request.get("within") {
            None | Some(Value::Null) => None,
            Some(Value::Str(job)) if !job.is_empty() && job.len() <= 64 => Some(job.clone()),
            _ => return Err("within must name a job".into()),
        };
        let builds = lane.is_some() || device;
        let disk = Disk {
            declared,
            counted: declared.unwrap_or_else(|| match builds {
                true => shared.lock().config.limits.disk_undeclared,
                false => 0,
            }),
        };
        Ok((
            holder, label, class, threads, memory, disk, (lane, tree), leased, kind, device, within,
        ))
    })();
    let deny = |stream: &mut UnixStream, holder: &str, reason: String| {
        shared.event(vec![
            ("event", s("refused")),
            ("holder", s(holder)),
            ("reason", s(&reason)),
        ]);
        refuse(stream, reason)
    };
    let (holder, label, class, threads, memory, disk, (lane, tree), leased, lease_kind, device, within) =
        match parsed {
            Ok(parsed) => parsed,
            Err(reason) => return deny(stream, request.str("holder").unwrap_or("unknown"), reason),
        };
    let revision = match run_line::field(request, "line").and_then(|line| {
        Revision::parse(line, run_line::field(request, "commit")?)
    }) {
        Ok(revision) => revision,
        Err(reason) => return deny(stream, &holder, reason),
    };
    let pid = pid_of(request);
    let lane_base = lane.as_ref().map(|(repo, toolchain)| {
        lease::normalise(
            &shared.layout.lanes().join(repo).join(toolchain),
            Path::new("/"),
        )
    });

    let stopped = Arc::new(OnceLock::new());
    let (seq, id) = {
        let mut state = shared.lock();
        if let Some(reason) = state.running.iter().find_map(|job| {
            (Some(&job.id) == within.as_ref()).then_some(job.stopped.as_ref()).flatten()
        }) {
            let reason = reason.clone();
            drop(state);
            return refuse_stopped(stream, &reason);
        }
        if let Some(revision) = &revision {
            let line = state
                .commits_by_line
                .entry(revision.line.clone())
                .or_insert_with(|| LineCommits::new(&revision.commit));
            if let Err(reason) = line.submit(revision) {
                drop(state);
                return refuse_stopped(stream, &reason);
            }
            stop_matching(
                shared,
                &mut state,
                &revision.line,
                |sha| sha != revision.commit,
                "superseded",
                &format!("superseded by {} on {}", &revision.commit[..8], revision.line),
            );
        }
        // A `run` rejoining after a restart takes back its place and its time (rule 22).
        let (seq, since) = match pid.and_then(|p| state.carried.remove(&p)) {
            Some(place) => place,
            None => {
                state.seq += 1;
                (state.seq, now())
            }
        };
        let id = format!("j-{since}-{seq}");
        state.waiting.push(Waiter {
            id: id.clone(),
            revision: revision.clone(),
            stopped: Arc::clone(&stopped),
            request: Request {
                seq,
                class,
                threads,
                memory,
                device,
            },
            within: within.clone(),
            holder: holder.clone(),
            label: label.clone(),
            pid,
            since,
            reason: String::new(),
            cleaned: None,
            disk,
            held_back: false,
            hold: None,
        });
        shared.save_line(&state);
        (seq, id)
    };
    if revision.is_some() {
        shared.changed.notify_all();
    }
    let leave_queue = |shared: &Arc<Shared>| {
        let mut state = shared.lock();
        state.waiting.retain(|w| w.request.seq != seq);
        shared.save_line(&state);
        drop(state);
        shared.changed.notify_all();
    };

    // Wait in line. Each pass writes a line to the client, which is also how a client
    // that has gone away is noticed.
    let admitted = loop {
        let mut state = shared.lock();
        if let Some(reason) = stopped.get() {
            drop(state);
            return refuse_stopped(stream, reason);
        }
        let in_use = state.in_use();
        let limits = state.config.limits.clone();
        // Work held back only for room may be passed by work that fits now, for a while (rule
        // 5): admission below still checks that this one's threads and memory fit, and here
        // that its disk does. Work inside a running job needs no disk of its own.
        let fits = within.is_some() || state.disk_short(disk.counted) == 0;
        let held: Vec<(Request, Option<admit::Hold>)> = state
            .waiting
            .iter()
            .map(|w| (w.request.clone(), w.hold.filter(|_| w.held_back)))
            .collect();
        // Only work that still does not fit now may be passed: once room comes, it goes first.
        let said = state.said(now());
        let passing: Vec<u64> = admit::passable(&held, seq, fits, now())
            .into_iter()
            .filter(|ahead_seq| {
                state.waiting.iter().find(|w| w.request.seq == *ahead_seq).is_some_and(|w| {
                    !matches!(
                        admit::decide(&limits, &state.measured, said, in_use, &w.request, 0),
                        Decision::Admit { .. }
                    ) || state.disk_short(w.disk.counted) > 0
                })
            })
            .collect();
        // Work inside a running job, and work that waits only for a device slot, holds up
        // no one behind it (rules 26 and 27).
        let requests: Vec<Request> = state
            .waiting
            .iter()
            .filter(|w| {
                let inside = w
                    .within
                    .as_ref()
                    .is_some_and(|id| state.running.iter().any(|j| &j.id == id));
                w.request.seq == seq
                    || !(inside
                        || admit::waits_for_device(&limits, in_use, &w.request)
                        || passing.contains(&w.request.seq))
            })
            .map(|w| w.request.clone())
            .collect();
        // The job this runs inside, if it still runs (rule 26).
        let outer = within
            .as_ref()
            .and_then(|id| state.running.iter().find(|j| &j.id == id))
            .map(|j| (j.id.clone(), j.threads, j.device));
        let mut me = Request {
            seq,
            class,
            threads,
            memory,
            device,
        };
        if let Some((_, _, true)) = outer {
            // It shares its outer job's device slot.
            me.device = false;
        }
        // Work that waited ahead of this one before a restart and has not rejoined yet, while
        // its `run` lives and may still (rule 22).
        let rejoining = if state.started.elapsed() < Duration::from_secs(CARRY_SECS) {
            state
                .carried
                .iter()
                .filter(|(pid, (place, _))| *place < seq && lease::pid_alive(**pid))
                .count()
        } else {
            0
        };
        let ahead = ahead_of(&requests, seq) + rejoining;
        let mut decision = match &outer {
            Some((_, outer_threads, _)) => {
                if admit::waits_for_device(&limits, in_use, &me) {
                    admit::decide(&limits, &state.measured, Said::Nothing, in_use, &me, 0)
                } else {
                    Decision::Admit {
                        threads: threads.min(*outer_threads).max(1),
                    }
                }
            }
            None => admit::decide(
                &limits,
                &state.measured,
                state.said(now()),
                in_use,
                &me,
                ahead,
            ),
        };
        // Held back only for threads or memory: first in line (after any it may pass), not
        // waiting for a device slot, and not held by its person.
        let mut held_back = outer.is_none()
            && ahead == 0
            && matches!(decision, Decision::Wait { .. })
            && !admit::waits_for_device(&limits, in_use, &me)
            && state.said(now()) != Said::Hold;
        if let Decision::Wait { reason } = &mut decision {
            if admit::waits_for_device(&limits, in_use, &me) {
                if let Some(j) = state.running.iter().find(|j| j.device) {
                    reason.push_str(&format!(": {} ({})", j.id, j.label));
                }
            }
        }
        // Read the leases once per pass; every check below uses this one reading.
        let live = if matches!(decision, Decision::Admit { .. }) {
            shared.store.live(now())
        } else {
            Vec::new()
        };
        if matches!(decision, Decision::Admit { .. }) {
            // Something this job depends on, or the folder its lanes live in, is being
            // removed right now: wait for that.
            let removing = live.iter().filter(|l| l.kind == "delete").find(|l| {
                leased.iter().any(|path| l.covers(path))
                    || lane_base.as_ref().is_some_and(|base| {
                        l.paths.iter().any(|p| lease::within(base, Path::new(p)))
                    })
            });
            if let Some(delete) = removing {
                decision = Decision::Wait {
                    reason: format!(
                        "{} is being removed by {}",
                        delete.paths.join(", "),
                        delete.holder
                    ),
                };
            }
        }
        if let (Decision::Admit { .. }, Some(base)) = (&decision, &lane_base) {
            if let Some(SlotFor::Trimming(slot)) = slot_for(&state, &live, base) {
                decision = Decision::Wait {
                    reason: format!("lane slot {} is being trimmed to its budget", slot.display()),
                };
            }
        }
        if outer.is_none() && matches!(decision, Decision::Admit { .. }) {
            if let Some(reason) = shared.disk_wait(&mut state, seq, disk) {
                decision = Decision::Wait { reason };
                held_back = true;
            }
        }
        match decision {
            Decision::Admit { threads } => {
                state.waiting.retain(|w| w.request.seq != seq);
                shared.save_line(&state);
                // Count the pass against each disk-held job this one went ahead of.
                for w in state
                    .waiting
                    .iter_mut()
                    .filter(|w| passing.contains(&w.request.seq))
                {
                    if let Some(hold) = &mut w.hold {
                        hold.passed += 1;
                    }
                }
                let job = match start(
                    shared,
                    &mut state,
                    &live,
                    id.clone(),
                    revision.clone(),
                    &holder,
                    &label,
                    class,
                    threads,
                    memory,
                    disk,
                    (&lane_base, &tree),
                    &leased,
                    &lease_kind,
                    pid,
                    (me.device, device),
                    outer.as_ref().map(|o| o.0.clone()),
                ) {
                    Ok(job) => job,
                    Err(reason) => {
                        drop(state);
                        shared.changed.notify_all();
                        return deny(stream, &holder, reason);
                    }
                };
                break job;
            }
            Decision::Refuse { reason } => {
                state.waiting.retain(|w| w.request.seq != seq);
                shared.save_line(&state);
                drop(state);
                shared.changed.notify_all();
                return deny(stream, &holder, reason);
            }
            Decision::Wait { mut reason } => {
                if let Some(w) = state.waiting.iter_mut().find(|w| w.request.seq == seq) {
                    w.held_back = held_back;
                    if held_back && w.hold.is_none() {
                        w.hold = Some(admit::Hold {
                            since: now(),
                            passed: 0,
                        });
                    }
                    if let Some(hold) = w.hold.filter(|_| held_back) {
                        reason.push_str(&passing_said(hold, now()));
                    }
                    w.reason = reason.clone();
                }
                drop(state);
                let line = obj(vec![
                    ("state", s("waiting")),
                    ("reason", s(reason)),
                    ("ahead", n64(ahead as u64)),
                ]);
                if send(stream, &line).is_err() {
                    leave_queue(shared);
                    return Ok(());
                }
                let state = shared.lock();
                if stopped.get().is_none() {
                    let _ = shared.changed.wait_timeout(state, TICK);
                }
            }
        }
    };
    let (job_id, granted, lane_path, lease_ids, within) = admitted;
    shared.changed.notify_all();
    let (cap, cap_memory, lane_budget) = {
        let state = shared.lock();
        let offer = admit::budget(&state.config.limits, &state.measured, Said::Nothing).memory;
        let cap_memory = if state.config.cap_memory_at_offer {
            offer
        } else {
            memory
        };
        (
            state.config.cap.name(),
            cap_memory,
            state.config.lane_budget,
        )
    };
    // Every lane has a budget: `lane_budget_gb`, or the default (rule 33).
    let lane_budget = lane_path.as_ref().and_then(|slot| slot.parent()).map(|lane| {
        let copies = crate::lane::duplicates(&crate::lane::folders(&shared.layout.lanes()));
        let duplicate = crate::lane::is_copy(&copies, lane);
        crate::lane::budget(lane_budget, lane, machine::disk_total(&shared.layout.home), duplicate)
    });
    shared.event(vec![
        ("event", s("started")),
        ("job", s(&job_id)),
        ("holder", s(&holder)),
        ("label", s(&label)),
        ("threads", n(granted)),
        ("device", Value::Bool(device)),
        ("within", within.as_ref().map_or(Value::Null, s)),
    ]);
    let told = send(
        stream,
        &obj(vec![
            ("state", s("admitted")),
            ("job", s(&job_id)),
            ("line", revision.as_ref().map_or(Value::Null, |r| s(&r.line))),
            ("commit", revision.as_ref().map_or(Value::Null, |r| s(&r.commit))),
            ("threads", n(granted)),
            (
                "lanePath",
                lane_path
                    .as_ref()
                    .map_or(Value::Null, |p| s(p.to_string_lossy())),
            ),
            ("leases", json::strs(&lease_ids)),
            ("cap", s(cap)),
            ("capMemoryGb", n(cap_memory as f64 / GB as f64)),
            ("within", within.as_ref().map_or(Value::Null, s)),
            (
                "laneBudgetGb",
                lane_budget.map_or(Value::Null, |b| n(b as f64 / GB as f64)),
            ),
        ]),
    );
    if told.is_ok() && revision.is_some() {
        let mut state = shared.lock();
        if let Some(job) = state.running.iter_mut().find(|j| j.id == job_id) {
            if let Some(reason) = &job.stopped {
                let _ = send(stream, &stop_message(reason));
            } else {
                job.control = stream.try_clone().ok();
            }
        }
    }

    // The job runs for as long as the client keeps the connection open. While it runs
    // the client says what it uses (rule 24) and what it was told (rule 25). Its last
    // line says how it ended; a connection that closes without one ended we know not how.
    let mut outcome = Value::Null;
    let _ = stream.set_read_timeout(None);
    if told.is_ok() {
        while let Ok(Some(line)) = read_line(reader) {
            match line.str("op") {
                Some("done") => {
                    outcome = line;
                    break;
                }
                Some("use") => {
                    let mut state = shared.lock();
                    if let Some(job) = state.running.iter_mut().find(|j| j.id == job_id) {
                        took_use(job, &line);
                    }
                }
                Some("event") => {
                    let event = line.str("event").unwrap_or("");
                    if ["held", "memory_ended", "not_held", "on_its_own"].contains(&event) {
                        shared.event(vec![
                            ("event", s(event)),
                            ("job", s(&job_id)),
                            ("holder", s(&holder)),
                            ("text", clip(line.str("text").unwrap_or(""), 300)),
                        ]);
                    }
                }
                _ => {}
            }
        }
    }
    // The client can exit before this thread sees its last message. Keep the
    // running slot visible to admission until the trim reservation is on disk.
    let trim = lane_path.filter(|slot| shared.over_budget(slot));
    let (ended, start) = {
        let mut state = shared.lock();
        let at = state.running.iter().position(|j| j.id == job_id);
        let ended = at.map(|i| state.running.remove(i));
        // Runs inside this job become jobs of their own, charged and holding a device slot
        // if they asked for one, under the same lock, so nothing is admitted in their
        // place meanwhile (rule 26). Their `run`s see this job's `run` gone and hold them.
        for inner in state
            .running
            .iter_mut()
            .filter(|j| j.within.as_deref() == Some(job_id.as_str()))
        {
            inner.within = None;
            inner.device = inner.asked_device;
        }
        // Transfer the slot under the admission lock. Even a waiting worker
        // cannot pick it up while the old job's leases are still present.
        let start = trim.and_then(|slot| shared.queue_trim(&mut state, slot));
        for id in &lease_ids {
            shared.store.remove(id);
        }
        state.ended += 1;
        // What it wrote last may not show in the free disk measured so far.
        if let Some(job) = ended.as_ref().filter(|j| j.reserved() > 0) {
            state.kept.push(Kept {
                job: job.id.clone(),
                label: job.label.clone(),
                bytes: job.reserved(),
                until: Until::Measured(Instant::now()),
            });
        }
        (ended, start)
    };
    shared.changed.notify_all();
    if let Some(lane) = start {
        shared.trim(lane);
    }
    if outcome == Value::Null {
        if let Some(job) = &ended {
            continue_job(job);
        }
    }
    let missing = outcome.strings("missing");
    let mut fields = vec![
        ("event", s("ended")),
        ("job", s(&job_id)),
        ("holder", s(&holder)),
    ];
    match outcome.get("exit") {
        Some(Value::Num(code)) => fields.push(("exit", n(*code))),
        _ => fields.push(("exit", Value::Null)),
    }
    let held_secs = outcome
        .num("heldSecs")
        .or(ended.as_ref().map(|j| j.held_secs))
        .unwrap_or(0.0);
    fields.push(("heldSecs", n64(held_secs.max(0.0).round() as u64)));
    let means = outcome
        .str("means")
        .filter(|m| ["scope", "stop", "measure"].contains(m))
        .map(str::to_string)
        .or(ended.as_ref().and_then(|j| j.means.clone()));
    fields.push(("means", means.map_or(Value::Null, s)));
    shared.event(fields);
    if !missing.is_empty() {
        // Something leased was removed under the job: the machine's fault, not the code's.
        shared.event(vec![
            ("event", s("leased_path_removed")),
            ("job", s(&job_id)),
            ("holder", s(&holder)),
            ("paths", json::strs(&missing)),
        ]);
    }
    Ok(())
}

type Started = (String, u32, Option<PathBuf>, Vec<String>, Option<String>);

/// Take what `run` measured its job to use (rule 24). It is the client's word, as its
/// holder is; anything of the wrong type is left as it was.
fn took_use(job: &mut Job, line: &Value) {
    if let (Some(threads), Some(gb)) = (line.num("threads"), line.num("memoryGb")) {
        if threads.is_finite() && gb.is_finite() && threads >= 0.0 && gb >= 0.0 {
            job.used = Some((threads.min(4096.0), (gb.min(1.0e6) * GB as f64) as u64));
        }
    }
    if let Some(wrote) = line.u64("wroteBytes") {
        job.wrote.said = job.wrote.said.max(wrote);
    }
    if let Some(Value::Bool(held)) = line.get("held") {
        job.held = *held;
    }
    if let Some(secs) = line.num("heldSecs").filter(|s| s.is_finite() && *s >= 0.0) {
        job.held_secs = secs;
    }
    if let Some(means) = line.str("means") {
        if ["scope", "stop", "measure"].contains(&means) {
            job.means = Some(means.to_string());
        }
    }
    if let Some(pgid) = line.u64("pgid").and_then(|p| i32::try_from(p).ok()) {
        job.pgid = Some(pgid);
    }
    let ids = |key: &str| -> Option<Vec<i32>> {
        let Some(Value::Arr(items)) = line.get(key) else {
            return None;
        };
        Some(
            items
                .iter()
                .filter_map(|v| match v {
                    Value::Num(p) if p.fract() == 0.0 && *p > 1.0 && *p < i32::MAX as f64 => {
                        Some(*p as i32)
                    }
                    _ => None,
                })
                .take(crate::cap::MAX_REPORTED)
                .collect(),
        )
    };
    if let Some(groups) = ids("groups") {
        job.groups = groups;
    }
    if let Some(pids) = ids("pids") {
        job.pids = pids;
    }
}

/// Its `run` is gone without saying how the job ended: continue whatever it may have left
/// stopped (rule 28). Never the daemon itself or its own group.
fn continue_job(job: &Job) {
    if job.means.as_deref() != Some("stop") {
        return;
    }
    let me = std::process::id() as i32;
    let my_group = crate::cap::sys::own_group();
    for &g in job.pgid.iter().chain(&job.groups) {
        if g > 1 && g != me && g != my_group {
            crate::cap::sys::kill(-g, crate::cap::sys::SIGCONT);
        }
    }
    for &pid in job.pids.iter().filter(|&&p| p > 1 && p != me) {
        crate::cap::sys::kill(pid, crate::cap::sys::SIGCONT);
    }
}

#[allow(clippy::too_many_arguments)]
fn start(
    shared: &Arc<Shared>,
    state: &mut State,
    live: &[Lease],
    job_id: String,
    revision: Option<Revision>,
    holder: &str,
    label: &str,
    class: Class,
    threads: u32,
    memory: u64,
    disk: Disk,
    (lane_base, tree): (&Option<PathBuf>, &Option<PathBuf>),
    leased: &[PathBuf],
    lease_kind: &str,
    pid: Option<u32>,
    (device, asked_device): (bool, bool),
    within: Option<String>,
) -> Result<Started, String> {
    let at = now();
    let mut lease_ids = Vec::new();
    let mut put = |id: String, kind: &str, paths: Vec<String>| -> Result<(), String> {
        shared.store.put(&Lease {
            id: id.clone(),
            holder: holder.to_string(),
            kind: kind.to_string(),
            mode: "in-use".into(),
            paths,
            created: at,
            expires: at + JOB_LEASE_SECS,
            pid,
        })?;
        lease_ids.push(id);
        Ok(())
    };

    // One lane slot per running build (rule 41).
    let mut lane_path = None;
    if let Some(base) = lane_base {
        let path = match slot_for(state, live, base) {
            Some(SlotFor::Free(path)) => path,
            _ => return Err("no free lane".into()),
        };
        fs::create_dir_all(&path).map_err(|e| format!("cannot create lane {path:?}: {e}"))?;
        // Normalise after creating, so the lease names the real path.
        let path = lease::normalise(&path, Path::new("/"));
        put(
            format!("{job_id}-lane"),
            "cache",
            vec![path.to_string_lossy().to_string()],
        )?;
        lane_path = Some(path);
    }
    if !leased.is_empty() {
        let all = leased
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        if let Err(why) = put(format!("{job_id}-deps"), lease_kind, all) {
            for id in &lease_ids {
                shared.store.remove(id);
            }
            return Err(why);
        }
    }
    state.running.push(Job {
        id: job_id.clone(),
        revision,
        control: None,
        stopped: None,
        holder: holder.to_string(),
        label: label.to_string(),
        class,
        threads,
        memory,
        lane: lane_path.clone(),
        returning: false,
        tree: tree.clone(),
        pid,
        started: at,
        lease_ids: lease_ids.clone(),
        device,
        asked_device,
        means: within.as_ref().map(|_| "within".to_string()),
        within: within.clone(),
        used: None,
        held: false,
        held_secs: 0.0,
        pgid: None,
        groups: Vec::new(),
        pids: Vec::new(),
        disk,
        wrote: Wrote::default(),
        wrote_then: 0,
        took: 0,
        pid_start: pid.and_then(started_at),
        told_over: false,
    });
    Ok((job_id, threads, lane_path, lease_ids, within))
}

pub fn add_lease(store: &Store, request: &Value) -> Result<Value, String> {
    let holder = text(request, "holder", "unknown", 128)?;
    let kind = request.str("kind").unwrap_or("cache").to_string();
    if kind == "delete" || kind == "prune" || !lease::KINDS.contains(&kind.as_str()) {
        return Err(format!("kind is one of: {}", lease::KINDS[..7].join(", ")));
    }
    let mode = match request.str("mode").unwrap_or("in-use") {
        m @ ("in-use" | "warm") => m.to_string(),
        _ => return Err("mode is in-use or warm".into()),
    };
    let leased = paths(request, "paths")?;
    if leased.is_empty() {
        return Err("a lease names at least one path".into());
    }
    let ttl = request.u64("ttlSecs").unwrap_or(24 * 3600).max(1);
    if ttl > lease::MAX_TTL_SECS {
        return Err("ttlSecs is at most 3650 days; a longer lease is refused, not shortened".into());
    }
    let pid = match request.get("pid") {
        None => None,
        Some(Value::Num(_)) => Some(
            pid_of(request)
                .filter(|pid| *pid <= i32::MAX as u32)
                .ok_or("pid must be a positive process ID")?,
        ),
        _ => return Err("pid must be a positive process ID".into()),
    };
    let at = now();
    for path in &leased {
        if let Some(delete) = store
            .blockers(path, at, None)
            .into_iter()
            .find(|l| l.kind == "delete")
        {
            return Err(format!(
                "{} is being removed by {}",
                path.display(),
                delete.holder
            ));
        }
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("l-{at}-{}-{seq}", std::process::id());
    store.put(&Lease {
        id: id.clone(),
        holder,
        kind,
        mode,
        paths: leased
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        created: at,
        expires: at + ttl,
        pid,
    })?;
    Ok(obj(vec![
        ("ok", Value::Bool(true)),
        ("id", s(id)),
        ("expires", n64(at + ttl)),
    ]))
}

/// End a lease taken with `lease` or `delete-begin`. A running job's leases end with
/// the job and cannot be released from outside it.
fn release(shared: &Arc<Shared>, request: &Value) -> Result<Value, String> {
    let id = request.str("id").ok_or("bad lease id")?;
    let existed = {
        let _state = shared.lock();
        shared.store.release(id)?
    };
    shared.changed.notify_all();
    Ok(obj(vec![
        ("ok", Value::Bool(true)),
        ("existed", Value::Bool(existed)),
    ]))
}

/// Room asked for by the machine's cleaner (`devdisk clean --need --apply`, through `prune
/// --need-gb --apply`): the daemon prunes its own free lane slots for it, as it does when work
/// waits for disk (rule 40), so lanes are only ever pruned by the daemon.
fn room(shared: &Arc<Shared>, request: &Value) -> Result<Value, String> {
    let need = request.u64("needBytes").filter(|n| *n > 0).ok_or("needBytes must be a number above 0")?;
    let budget = shared.lock().config.lane_budget;
    let started = Instant::now();
    let freed = crate::client::prune_for_need(
        &shared.layout,
        Prune::daemon("pressroom:room"),
        need,
        budget,
        &|r| match r.str("op") {
            Some("prune-begin") => prune_begin(shared, r),
            _ => release(shared, r),
        },
    );
    shared.event(vec![
        ("event", s("lanes_pruned_for_room")),
        ("needBytes", n64(need)),
        ("freedBytes", n64(freed)),
        ("secs", n64(started.elapsed().as_secs())),
    ]);
    Ok(obj(vec![("ok", Value::Bool(true)), ("freedBytes", n64(freed))]))
}

fn delete_begin(shared: &Arc<Shared>, request: &Value) -> Result<Value, String> {
    let holder = text(request, "holder", "unknown", 128)?;
    let target = paths(request, "paths")?;
    let [path] = target.as_slice() else {
        return Err("name one path".into());
    };
    let ttl = request.u64("ttlSecs").unwrap_or(600).clamp(1, 24 * 3600);
    // Under the lock: admission assigns lanes and writes leases under the same lock.
    let mut state = shared.lock();
    let at = now();
    let rules = DeleteRules {
        managed: &state.config.managed,
        grace_secs: state.config.grace_secs,
    };
    if let Verdict::No(reason) = lease::may_delete(&shared.store, &rules, path, at, None) {
        return Err(reason);
    }
    state.seq += 1;
    let id = format!("d-{at}-{}", state.seq);
    shared.store.put(&Lease {
        id: id.clone(),
        holder,
        kind: "delete".into(),
        mode: "in-use".into(),
        paths: vec![path.to_string_lossy().to_string()],
        created: at,
        expires: at + ttl,
        pid: pid_of(request),
    })?;
    Ok(obj(vec![
        ("ok", Value::Bool(true)),
        ("id", s(id)),
        ("expires", n64(at + ttl)),
    ]))
}

/// Hold one lane slot so it can be pruned (rule 34): a free slot only, under the lock
/// admission gives slots out under, so no job is given it while the lease stands.
fn prune_begin(shared: &Arc<Shared>, request: &Value) -> Result<Value, String> {
    let holder = text(request, "holder", "unknown", 128)?;
    let target = paths(request, "paths")?;
    let [path] = target.as_slice() else {
        return Err("name one slot".into());
    };
    let ttl = request.u64("ttlSecs").unwrap_or(3600).clamp(60, 6 * 3600);
    let lanes = lease::normalise(&shared.layout.lanes(), Path::new("/"));
    let inside = path
        .strip_prefix(&lanes)
        .ok()
        .map(|rest| rest.components().count());
    if inside != Some(3)
        || !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.parse::<u32>().is_ok())
    {
        return Err("not a lane slot (lanes/<repo>/<toolchain>/<n>)".into());
    }
    let mut state = shared.lock();
    let at = now();
    let (_, unreadable) = shared.store.all();
    if let Some(file) = unreadable.first() {
        return Err(format!("lease file {file} cannot be read"));
    }
    // Rule 42: a slot a job holds is trimmed only around that job's own work tree.
    let mut inside = None;
    if let Some(job) = state.running.iter().find(|j| j.lane.as_ref() == Some(path)) {
        let asked = matches!(request.get("inside"), Some(Value::Bool(true)));
        match (&job.tree, asked) {
            (Some(tree), true) => inside = Some((tree.clone(), job.started, job.lease_ids.clone())),
            _ => return Err(format!("in use by {} ({})", job.holder, job.label)),
        }
    }
    let others = shared
        .store
        .blockers(path, at, None)
        .into_iter()
        .find(|l| !inside.as_ref().is_some_and(|(_, _, ids)| ids.contains(&l.id)));
    if let Some(lease) = others {
        return Err(format!("held by {} ({})", lease.holder, lease.kind));
    }
    state.seq += 1;
    let id = format!("p-{at}-{}", state.seq);
    shared.store.put(&Lease {
        id: id.clone(),
        holder,
        kind: "prune".into(),
        mode: "in-use".into(),
        paths: vec![path.to_string_lossy().to_string()],
        created: at,
        expires: at + ttl,
        pid: pid_of(request),
    })?;
    let mut reply = vec![
        ("ok", Value::Bool(true)),
        ("id", s(id)),
        ("expires", n64(at + ttl)),
    ];
    if let Some((tree, since, _)) = inside {
        reply.push((
            "inside",
            obj(vec![("tree", s(tree.to_string_lossy())), ("since", n64(since))]),
        ));
    }
    Ok(obj(reply))
}

/// Which slot of a lane a job gets (rule 41).
enum SlotFor {
    /// The lowest-numbered slot that exists, no job holds and no lease covers.
    Free(PathBuf),
    /// None is free, but this one is being trimmed: wait for it rather than start a
    /// new slot from nothing.
    Trimming(PathBuf),
}

fn slot_for(state: &State, live: &[Lease], base: &Path) -> Option<SlotFor> {
    let held = |slot: &PathBuf| state.running.iter().any(|j| j.lane.as_ref() == Some(slot));
    let existing = crate::prune::slots(base);
    if let Some(free) = existing
        .iter()
        .find(|slot| !held(slot) && !live.iter().any(|l| l.covers(slot)))
    {
        return Some(SlotFor::Free(free.clone()));
    }
    if let Some(trimming) = existing.iter().find(|slot| {
        state.running.iter().any(|j| j.returning && j.lane.as_ref() == Some(*slot))
            || (!held(slot) && live.iter().any(|l| l.kind == "prune" && l.covers(slot)))
    }) {
        return Some(SlotFor::Trimming(trimming.clone()));
    }
    // Every slot is in use: a new one, the lowest number free.
    (0..4096u32)
        .map(|i| base.join(i.to_string()))
        .find(|slot| !slot.exists() && !held(slot) && !live.iter().any(|l| l.covers(slot)))
        .map(SlotFor::Free)
}

impl Shared {
    // Count a slot being measured as returning. Otherwise the next run can
    // create a cold slot just because this one is still calculating its budget.
    fn over_budget(&self, slot: &Path) -> bool {
        let lane = slot.parent().unwrap();
        let configured = {
            let mut state = self.lock();
            if let Some(job) = state.running.iter_mut().find(|j| j.lane.as_deref() == Some(slot)) {
                job.returning = true;
            }
            state.config.lane_budget
        };
        let copies = crate::lane::duplicates(&crate::lane::folders(&self.layout.lanes()));
        let budget = crate::lane::budget(
            configured,
            lane,
            machine::disk_total(&self.layout.home),
            crate::lane::is_copy(&copies, lane),
        );
        let total: u64 = crate::prune::slots(lane)
            .iter()
            .map(|s| crate::prune::known_size(s))
            .sum();
        total > budget
    }

    /// Return a lane only if this release must start its worker.
    fn queue_trim(&self, state: &mut State, slot: PathBuf) -> Option<PathBuf> {
        let lane = slot.parent()?.to_path_buf();
        let at = now();
        state.seq += 1;
        let id = format!("p-{at}-{}", state.seq);
        self.store
            .put(&Lease {
                id: id.clone(),
                holder: "pressroom:trim".into(),
                kind: "prune".into(),
                mode: "in-use".into(),
                paths: vec![slot.to_string_lossy().to_string()],
                created: at,
                expires: at + JOB_LEASE_SECS,
                pid: Some(std::process::id()),
            })
            .ok()?;
        if let Some(pending) = state.trimming.get_mut(&lane) {
            pending.push((slot, id));
            return None;
        }
        state.trimming.insert(lane.clone(), vec![(slot, id)]);
        Some(lane)
    }

    /// Recheck at scan time, even if the ticket was ready when selected.
    fn reserved_trim(&self, slot: &Path, id: &str) -> Result<Value, String> {
        let _state = self.lock();
        let (leases, unreadable) = self.store.all();
        if let Some(file) = unreadable.first() {
            return Err(format!("lease file {file} cannot be read"));
        }
        let at = now();
        let mut covering = leases.iter().filter(|l| l.covers(slot) && l.live(at, &lease::pid_alive));
        if !covering.next().is_some_and(|l| l.id == id) || covering.next().is_some() {
            return Err("trim reservation ended or disputed".into());
        }
        Ok(obj(vec![("ok", Value::Bool(true)), ("id", s(id))]))
    }

    /// Rule 41: one lane pass, with each released slot held until its own turn.
    fn trim(self: &Arc<Self>, lane: PathBuf) {
        // Construct before spawn so a failed spawn also drops the reservations.
        struct Pass {
            shared: Arc<Shared>,
            lane: PathBuf,
            active: bool,
        }
        impl Drop for Pass {
            fn drop(&mut self) {
                if self.active {
                    let mut state = self.shared.lock();
                    for (_, id) in state.trimming.remove(&self.lane).unwrap_or_default() {
                        self.shared.store.remove(&id);
                    }
                    self.shared.changed.notify_all();
                }
            }
        }
        let pass = Pass { shared: self.clone(), lane, active: true };
        std::thread::spawn(move || {
            let mut pass = pass;
            let shared = pass.shared.clone();
            let lane = pass.lane.clone();
            let started = Instant::now();
            let name = format!(
                "{}/{}",
                lane.parent().and_then(|r| r.file_name()).unwrap_or_default().to_string_lossy(),
                lane.file_name().unwrap_or_default().to_string_lossy()
            );
            let budget = shared.lock().config.lane_budget;
            let mut rest = crate::prune::slots(&lane);
            let mut freed = 0;
            loop {
                let (slot, reserved) = {
                    let mut state = shared.lock();
                    let pending = &state.trimming[&lane];
                    rest.retain(|s| !pending.iter().any(|(p, _)| p == s));
                    // An earlier inside pass keeps its protection until it ends.
                    // Take other slots meanwhile, in order of release.
                    let live = shared.store.live(now());
                    if let Some((slot, id)) = pending.iter().find(|(p, id)| {
                        !live.iter().any(|l| l.kind == "prune" && l.id != *id && l.covers(p))
                    }) {
                        (slot.clone(), Some(id.clone()))
                    } else if !rest.is_empty() {
                        let free = rest.iter().position(|s| {
                            !state.running.iter().any(|j| j.lane.as_ref() == Some(s))
                        });
                        (rest.remove(free.unwrap_or(0)), None)
                    } else if !pending.is_empty() {
                        let _ = shared.changed.wait_timeout(state, TICK);
                        continue;
                    } else {
                        // No release can join between the empty check and retirement.
                        state.trimming.remove(&lane);
                        pass.active = false;
                        break;
                    }
                };
                freed += crate::client::prune_with(
                    &shared.layout,
                    Prune { only: Some(&name), ..Prune::daemon("pressroom:trim") },
                    Some(&slot),
                    &[],
                    budget,
                    false,
                    &|request| match (request.str("op"), &reserved) {
                        (Some("prune-begin"), Some(id)) => shared.reserved_trim(&slot, id),
                        (Some("prune-begin"), None) => prune_begin(&shared, request),
                        _ => release(&shared, request),
                    },
                );
                // Also release a reservation if its slot vanished before the scan.
                if let Some(id) = reserved {
                    let mut state = shared.lock();
                    state.trimming.get_mut(&lane).unwrap().retain(|(_, ticket)| ticket != &id);
                    shared.store.remove(&id);
                    shared.changed.notify_all();
                }
            }
            shared.event(vec![
                ("event", s("lane_trimmed")),
                ("lane", s(&name)),
                ("freedBytes", n64(freed)),
                ("secs", n64(started.elapsed().as_secs())),
            ]);
        });
    }
}

/// The person says "I need the whole machine" (`hold`), "take it all, I am away" (`give`),
/// or "go back to what you measure" (`auto`). Rules 19 to 21.
fn person_says(shared: &Arc<Shared>, request: &Value) -> Result<Value, String> {
    let holder = text(request, "holder", "unknown", 128)?;
    let said = match request.get("mode") {
        Some(Value::Str(mode)) => Said::parse(mode),
        _ => None,
    }
    .ok_or("mode is hold, give or auto")?;
    let secs = match (said, request.get("forSecs")) {
        (Said::Nothing, None | Some(Value::Null)) => 0,
        (Said::Nothing, _) => return Err("auto takes no forSecs".into()),
        (_, Some(Value::Num(secs)))
            if secs.fract() == 0.0 && *secs >= 60.0 && *secs <= MAX_SAID_SECS as f64 =>
        {
            *secs as u64
        }
        _ => {
            return Err(format!(
                "forSecs must be a whole number from 60 to {MAX_SAID_SECS}"
            ))
        }
    };
    let at = now();
    let until = at + secs;
    let lapsed = {
        let mut state = shared.lock();
        // What was said before may have ended since the last tick: record that first.
        let lapsed = match &state.person {
            Some(p) if state.said(at) == Said::Nothing => Some(p.clone()),
            _ => None,
        };
        state.person = (said != Said::Nothing).then(|| PersonSays {
            said,
            since: at,
            until,
            holder: holder.clone(),
        });
        lapsed
    };
    shared.changed.notify_all();
    if let Some(p) = lapsed {
        shared.event(vec![
            ("event", s("person_says_ended")),
            ("mode", s(p.said.name())),
            ("holder", s(&p.holder)),
        ]);
    }
    shared.event(vec![
        ("event", s("person_says")),
        ("mode", s(said.name())),
        ("holder", s(&holder)),
        (
            "until",
            if said == Said::Nothing {
                Value::Null
            } else {
                n64(until)
            },
        ),
    ]);
    Ok(obj(vec![
        ("ok", Value::Bool(true)),
        ("mode", s(said.name())),
        (
            "until",
            if said == Said::Nothing {
                Value::Null
            } else {
                n64(until)
            },
        ),
    ]))
}

/// The last status, for a client the daemon does not answer in time. Written whole, then
/// renamed into place, so a reader never meets half of one.
fn write_snapshot(path: &std::path::Path, status: &Value) {
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json::write(status)).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn status(shared: &Arc<Shared>) -> Value {
    // Read the lease files before taking the lock: on a busy disk that read takes seconds,
    // and every lease and run would wait behind it.
    let (leases, unreadable) = shared.store.all();
    let state = shared.lock();
    let at = now();
    let said = state.said(at);
    let budget = admit::budget(&state.config.limits, &state.measured, said);
    let in_use = state.in_use();
    let gb = |bytes: u64| n(bytes as f64 / GB as f64);
    let running = state
        .running
        .iter()
        .map(|j| {
            obj(vec![
                ("job", s(&j.id)),
                ("holder", s(&j.holder)),
                ("label", s(&j.label)),
                ("class", s(j.class.name())),
                ("threads", n(j.threads)),
                ("memoryGb", n(j.memory as f64 / GB as f64)),
                (
                    "lane",
                    j.lane
                        .as_ref()
                        .map_or(Value::Null, |p| s(p.to_string_lossy())),
                ),
                ("pid", j.pid.map_or(Value::Null, n)),
                ("forSecs", n64(at.saturating_sub(j.started))),
                (
                    "useThreads",
                    j.used
                        .map_or(Value::Null, |u| n((u.0 * 10.0).round() / 10.0)),
                ),
                (
                    "useMemoryGb",
                    j.used.map_or(Value::Null, |u| {
                        n((u.1 as f64 / GB as f64 * 10.0).round() / 10.0)
                    }),
                ),
                (
                    "over",
                    Value::Bool(admit::over(j.threads, j.memory, j.used)),
                ),
                ("diskGb", j.disk.declared.map_or(Value::Null, gb)),
                ("diskReservedGb", gb(j.reserved())),
                ("diskTookGb", gb(j.took)),
                ("held", Value::Bool(j.held)),
                ("heldSecs", n64(j.held_secs.round() as u64)),
                ("means", j.means.as_ref().map_or(Value::Null, s)),
                ("device", Value::Bool(j.device)),
                ("within", j.within.as_ref().map_or(Value::Null, s)),
                ("line", j.revision.as_ref().map_or(Value::Null, |r| s(&r.line))),
                ("commit", j.revision.as_ref().map_or(Value::Null, |r| s(&r.commit))),
            ])
        })
        .collect();
    let mut order: Vec<&Waiter> = state.waiting.iter().collect();
    order.sort_by_key(|w| (w.request.class, w.request.seq));
    let waiting = order
        .iter()
        .map(|w| {
            obj(vec![
                ("job", s(&w.id)),
                ("line", w.revision.as_ref().map_or(Value::Null, |r| s(&r.line))),
                ("commit", w.revision.as_ref().map_or(Value::Null, |r| s(&r.commit))),
                ("holder", s(&w.holder)),
                ("label", s(&w.label)),
                ("class", s(w.request.class.name())),
                ("threads", n(w.request.threads)),
                ("reason", s(&w.reason)),
                ("forSecs", n64(at.saturating_sub(w.since))),
            ])
        })
        .collect();
    let leases = leases
        .iter()
        .filter(|l| l.live(at, &lease::pid_alive))
        .map(Lease::to_json)
        .collect();
    obj(vec![
        ("protocol", s(PROTOCOL)),
        ("version", s(env!("CARGO_PKG_VERSION"))),
        ("name", s(&state.config.name)),
        ("os", s(&state.os)),
        ("arch", s(std::env::consts::ARCH)),
        (
            "kind",
            s(match state.config.limits.kind {
                admit::Kind::Workstation => "workstation",
                admit::Kind::Worker => "worker",
            }),
        ),
        ("threads", n(state.measured.threads)),
        ("memoryGb", n(state.measured.memory as f64 / GB as f64)),
        ("offeredThreads", n(budget.threads)),
        ("offeredMemoryGb", n(budget.memory as f64 / GB as f64)),
        ("personPresent", Value::Bool(budget.person_present)),
        (
            "personSays",
            match &state.person {
                Some(p) if said != Said::Nothing => obj(vec![
                    ("mode", s(p.said.name())),
                    ("holder", s(&p.holder)),
                    ("since", n64(p.since)),
                    ("until", n64(p.until)),
                ]),
                _ => Value::Null,
            },
        ),
        ("usedThreads", n(in_use.threads)),
        ("usedMemoryGb", n(in_use.memory as f64 / GB as f64)),
        ("load1", n(state.measured.load1)),
        (
            "busyThreads",
            state
                .measured
                .busy
                .map_or(Value::Null, |b| n((b * 10.0).round() / 10.0)),
        ),
        (
            "outsideLoad",
            n(admit::outside_load(&state.measured, in_use)),
        ),
        ("diskFreeGb", n(state.measured.disk_free as f64 / GB as f64)),
        (
            "diskFloorGb",
            n(state.config.limits.disk_floor as f64 / GB as f64),
        ),
        ("diskRealFreeGb", state.measured.disk_real.map_or(Value::Null, gb)),
        ("diskRead", Value::Bool(state.measured.disk_read)),
        ("diskReservedGb", gb(state.reserved())),
        ("diskWriters", writers::to_json(&state.writers)),
        (
            "cleaner",
            state.cleaner.as_ref().map_or(Value::Null, |c| {
                obj(vec![
                    ("needBytes", n64(c.need)),
                    ("forSecs", n64(c.started.elapsed().as_secs())),
                ])
            }),
        ),
        (
            "toolchains",
            Value::Arr(
                state
                    .toolchains
                    .iter()
                    .map(|(name, version)| obj(vec![("name", s(name)), ("version", s(version))]))
                    .collect(),
            ),
        ),
        (
            "managed",
            Value::Arr(
                state
                    .config
                    .managed
                    .iter()
                    .map(|p| s(p.to_string_lossy()))
                    .collect(),
            ),
        ),
        ("cap", s(state.config.cap.name())),
        ("deviceSlots", n(state.config.limits.device_slots)),
        ("devicesInUse", n(in_use.devices)),
        ("running", Value::Arr(running)),
        ("waiting", Value::Arr(waiting)),
        ("leases", Value::Arr(leases)),
        ("unreadableLeases", json::strs(&unreadable)),
    ])
}

/// Text cut to at most `max` bytes at a character boundary, never empty or blank, with
/// control characters replaced, so Galley's checks never refuse a whole report for one label.
/// How passing stands for work held back for room (rule 5), said for a person.
fn passing_said(hold: admit::Hold, at: u64) -> String {
    if !hold.may_be_passed(at) {
        return "; it now holds the queue until it fits".into();
    }
    if hold.passed == 0 {
        return String::new();
    }
    format!(
        "; {} later job{} started past it, it holds the queue after {} more or in {}",
        hold.passed,
        if hold.passed == 1 { "" } else { "s" },
        admit::PASS_LIMIT - hold.passed,
        ago((hold.since + admit::PASS_SECS).saturating_sub(at))
    )
}

/// A span of seconds, said for a person.
fn ago(secs: u64) -> String {
    if secs < 90 {
        format!("{secs} s")
    } else {
        format!("{} min", (secs + 30) / 60)
    }
}

fn clip(text: &str, max: usize) -> Value {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut end = clean.len().min(max);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    let cut = clean[..end].trim();
    s(if cut.is_empty() { "-" } else { cut })
}

/// The report (contracts/report-v1.md): what `status` measures, in whole numbers, without
/// process ids, lane folders or managed folders.
fn report(shared: &Arc<Shared>, max_leases: usize) -> Value {
    // Read the lease files before taking the lock: on a busy disk that read takes seconds,
    // and every lease and run would wait behind it.
    let (leases, unreadable) = shared.store.all();
    let state = shared.lock();
    let at = now();
    let budget = admit::budget(&state.config.limits, &state.measured, state.said(at));
    let in_use = state.in_use();
    let running = state
        .running
        .iter()
        .take(64)
        .map(|j| {
            obj(vec![
                ("job", clip(&j.id, 128)),
                ("holder", clip(&j.holder, 256)),
                ("label", clip(&j.label, 256)),
                ("class", s(j.class.name())),
                ("threads", n(j.threads)),
                ("memoryBytes", n64(j.memory)),
                ("forSecs", n64(at.saturating_sub(j.started))),
            ])
        })
        .collect();
    let mut order: Vec<&Waiter> = state.waiting.iter().collect();
    order.sort_by_key(|w| (w.request.class, w.request.seq));
    let waiting = order
        .iter()
        .take(64)
        .map(|w| {
            obj(vec![
                ("holder", clip(&w.holder, 256)),
                ("label", clip(&w.label, 256)),
                ("class", s(w.request.class.name())),
                ("threads", n(w.request.threads)),
                ("reason", clip(&w.reason, 256)),
                ("forSecs", n64(at.saturating_sub(w.since))),
            ])
        })
        .collect();
    let leases = leases
        .iter()
        .filter(|l| l.live(at, &lease::pid_alive))
        .take(max_leases)
        .map(|l| {
            obj(vec![
                ("id", s(&l.id)),
                ("holder", clip(&l.holder, 256)),
                ("kind", s(&l.kind)),
                ("mode", s(&l.mode)),
                (
                    "paths",
                    Value::Arr(
                        l.paths
                            .iter()
                            // A path cut short would name something else: leave it out.
                            .filter(|p| p.len() <= 1024)
                            .take(32)
                            .map(s)
                            .collect(),
                    ),
                ),
                ("expires", n64(l.expires)),
            ])
        })
        .collect();
    obj(vec![
        ("v", s(REPORT)),
        ("measuredAt", n64(at)),
        ("name", clip(&state.config.name, 128)),
        (
            "kind",
            s(match state.config.limits.kind {
                admit::Kind::Workstation => "workstation",
                admit::Kind::Worker => "worker",
            }),
        ),
        ("os", clip(&state.os, 512)),
        ("arch", s(std::env::consts::ARCH)),
        ("threads", n(state.measured.threads)),
        ("memoryBytes", n64(state.measured.memory)),
        (
            "offeredThreads",
            n(budget.threads.min(state.measured.threads)),
        ),
        ("offeredMemoryBytes", n64(budget.memory)),
        ("personPresent", Value::Bool(budget.person_present)),
        ("usedThreads", n(in_use.threads)),
        ("usedMemoryBytes", n64(in_use.memory)),
        (
            "loadHundredths",
            n64((state.measured.load1.max(0.0) * 100.0).round() as u64),
        ),
        (
            "outsideThreads",
            n(admit::outside_load(&state.measured, in_use)),
        ),
        ("diskFreeBytes", n64(state.measured.disk_free)),
        ("diskFloorBytes", n64(state.config.limits.disk_floor)),
        (
            "toolchains",
            Value::Arr(
                state
                    .toolchains
                    .iter()
                    .take(16)
                    .map(|(name, version)| {
                        obj(vec![("name", s(name)), ("version", clip(version, 512))])
                    })
                    .collect(),
            ),
        ),
        ("running", Value::Arr(running)),
        ("waiting", Value::Arr(waiting)),
        ("leases", Value::Arr(leases)),
        ("unreadableLeases", n64(unreadable.len() as u64)),
    ])
}

/// The report as one line, within `REPORT_BYTES`: leases are left out from the end until it fits.
fn report_line(shared: &Arc<Shared>) -> String {
    let mut max = 256;
    loop {
        let line = json::write(&report(shared, max));
        if line.len() <= REPORT_BYTES || max == 0 {
            return line;
        }
        max /= 2;
    }
}

/// Send one report at once and then one on each tick of a fixed timetable, for as long as the
/// daemon runs. A send that overruns a tick waits for the next one; nothing drifts.
fn report_loop(shared: &Arc<Shared>, galley: &machine::Galley) {
    let every = report_every();
    let mut failing = false;
    let mut due = std::time::Instant::now();
    loop {
        let line = report_line(shared);
        match send_report(galley, &line) {
            Ok(()) if failing => {
                failing = false;
                shared.event(vec![("event", s("report_sent"))]);
            }
            Ok(()) => {}
            Err((exit, why)) if !failing => {
                failing = true;
                shared.event(vec![
                    ("event", s("report_failed")),
                    ("exit", exit.map_or(Value::Null, n)),
                    ("why", clip(&why, 200)),
                ]);
            }
            Err(_) => {}
        }
        let now = std::time::Instant::now();
        while due <= now {
            due += every;
        }
        std::thread::sleep(due - now);
    }
}

fn report_every() -> Duration {
    // Debug builds only, for tests: a shorter interval.
    #[cfg(debug_assertions)]
    {
        if let Some(secs) = std::env::var("PRESSROOM_TEST_REPORT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            return Duration::from_secs(secs.max(1));
        }
    }
    REPORT_EVERY
}

fn sender_limit() -> Duration {
    // Debug builds only, for tests: a shorter deadline.
    #[cfg(debug_assertions)]
    {
        if let Some(secs) = std::env::var("PRESSROOM_TEST_SENDER_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            return Duration::from_secs(secs.max(1));
        }
    }
    SENDER_LIMIT
}

/// Run the sender with the report on its standard input. `Err` carries its exit code (none if
/// it could not start or was killed) and the first line it wrote to standard error.
fn send_report(galley: &machine::Galley, line: &str) -> Result<(), (Option<i32>, String)> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(&galley.sender)
        .arg("--origin")
        .arg(&galley.origin)
        .arg("--identity")
        .arg(&galley.credential)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env(
            "HOME",
            std::env::var_os("HOME").unwrap_or_else(|| "/".into()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| (None, format!("cannot start the sender: {e}")))?;
    // Written beside the deadline, so a sender that never reads cannot hold the daemon past it;
    // killing the sender closes the pipe and ends the write.
    let writer = child.stdin.take().map(|mut stdin| {
        let line = format!("{line}\n");
        std::thread::spawn(move || {
            let _ = stdin.write_all(line.as_bytes());
        })
    });
    let stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut first = String::new();
        if let Some(stderr) = stderr {
            let _ = BufReader::new(stderr).read_line(&mut first);
        }
        first.trim().to_string()
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= sender_limit() => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let Some(status) = status else {
        // A process the sender started may still hold its pipes: leave the two threads to end
        // with it rather than wait on them.
        return Err((None, "the sender did not finish in time".into()));
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let why = reader.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err((status.code(), why))
    }
}
