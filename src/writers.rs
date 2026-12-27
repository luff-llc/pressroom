//! Who wrote when free disk falls (contracts/local-v1.md, rule 46).
//!
//! Every process's own count of bytes written is read each tick. What a process added goes to
//! the pressroom job it belongs to, or to its program and the folder it works in. Only names
//! and folders are kept: never arguments, and never the environment.

use crate::admit::GB;
use crate::cap::{sys, Sample};
use crate::json::{n64, obj, s, Value};
use crate::machine::now;
use std::collections::{HashMap, VecDeque};

/// A fall is recorded each time free disk is this much lower.
pub const FALL: u64 = GB;
const HOUR: u64 = 3600;
/// How many writers a record names.
const NAMED: usize = 5;
/// A process that added less than this in one tick is not looked up.
const WORTH_NAMING: u64 = 1 << 20;
/// Looks a process may go unread and still be known: a minute's.
const MISSED: u32 = 12;
/// More program and folder pairs than this in one fall are counted together.
const MOST_WRITERS: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Writer {
    Job { id: String, holder: String, label: String },
    /// `under` is the outermost program it was started from: a terminal, an app, an agent.
    Program { name: String, folder: Option<String>, under: Option<String> },
    /// Writers too small to look up, or already gone when looked at.
    Unnamed,
}

impl Writer {
    pub fn said(&self) -> String {
        match self {
            Writer::Job { id, label, .. } => format!("job {id} ({label})"),
            Writer::Program { name, folder, under } => {
                let mut text = name.clone();
                if let Some(folder) = folder {
                    text.push_str(&format!(" in {folder}"));
                }
                if let Some(under) = under {
                    text.push_str(&format!(", under {under}"));
                }
                text
            }
            Writer::Unnamed => "small or short-lived programs".into(),
        }
    }

    fn to_json(&self, wrote: u64) -> Value {
        let mut fields = vec![("wroteBytes", n64(wrote))];
        let or_null = |v: &Option<String>| v.as_ref().map_or(Value::Null, s);
        match self {
            Writer::Job { id, holder, label } => {
                fields.extend([("job", s(id)), ("holder", s(holder)), ("label", s(label))]);
            }
            Writer::Program { name, folder, under } => fields.extend([
                ("program", s(name)),
                ("folder", or_null(folder)),
                ("under", or_null(under)),
            ]),
            Writer::Unnamed => fields.push(("program", Value::Null)),
        }
        obj(fields)
    }
}

/// A running job, by what its processes are known by.
pub struct Root {
    pub writer: Writer,
    pub id: String,
    pub pid: Option<u32>,
    pub groups: Vec<i32>,
    pub pids: Vec<i32>,
}

/// Bytes by writer.
pub type Tally = HashMap<Writer, u64>;

/// The largest writers, largest first.
pub fn top(tally: &Tally) -> Vec<(&Writer, u64)> {
    let mut all: Vec<_> = tally.iter().map(|(w, b)| (w, *b)).collect();
    all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    all.truncate(NAMED);
    all
}

pub fn to_json(tally: &Tally) -> Value {
    Value::Arr(top(tally).into_iter().map(|(w, bytes)| w.to_json(bytes)).collect())
}

struct Seen {
    start: u64,
    /// Looks in a row at which it could not be read.
    missed: u32,
    ppid: i32,
    wrote: u64,
    /// Written by children that ended, and still to turn up in this one's own count.
    owed: u64,
    writer: Option<Writer>,
}

/// Free disk fell by `FALL`: how much, over how long, and who wrote meanwhile.
#[derive(Debug, PartialEq)]
pub struct Fall {
    pub lost: u64,
    pub secs: u64,
    pub wrote: Tally,
}

/// What was added since the last look: by job, and by everything else.
#[derive(Default, Debug, PartialEq)]
pub struct Added {
    pub jobs: HashMap<String, u64>,
    pub others: u64,
}

#[derive(Default)]
pub struct Writers {
    seen: HashMap<i32, Seen>,
    looked: bool,
    /// What was written since the mark, by the minute; and before the last hour, together.
    recent: VecDeque<(u64, Tally)>,
    older: Tally,
    /// The highest free disk since the last recorded fall, with purgeable data and by `df`,
    /// and when both were last that high.
    mark: Option<(u64, u64, u64)>,
    /// The minutes of falls recorded within the last hour.
    hour: VecDeque<(u64, Tally)>,
}

/// Add `more` to `all`, keeping no more than `MOST_WRITERS` apart.
fn merge<'a>(all: &mut Tally, more: impl IntoIterator<Item = (&'a Writer, &'a u64)>) {
    for (who, bytes) in more {
        let who = match all.len() < MOST_WRITERS || all.contains_key(who) {
            true => who.clone(),
            false => Writer::Unnamed,
        };
        let sum = all.entry(who).or_default();
        *sum = sum.saturating_add(*bytes);
    }
}

impl Writers {
    /// Read every process and add what each wrote since the last look.
    pub fn look(&mut self, jobs: &[Root]) -> Added {
        if let Some(told) = told_by_a_test() {
            let samples: Vec<Sample> = told.iter().map(|t| t.0.clone()).collect();
            let find = |pid: i32| told.iter().find(|t| t.0.pid == pid);
            let program = |pid: i32| find(pid).map(|t| t.1.clone());
            let folder = |pid: i32| find(pid).map(|t| t.2.clone());
            return self.add(&samples, jobs, now(), false, &program, &folder);
        }
        let samples = sys::all().into_iter().filter_map(sys::sample).collect::<Vec<_>>();
        self.add(&samples, jobs, now(), sys::WROTE_HAS_CHILDREN, &sys::program, &sys::folder)
    }

    fn add(
        &mut self,
        samples: &[Sample],
        jobs: &[Root],
        at: u64,
        with_children: bool,
        program: &dyn Fn(i32) -> Option<String>,
        folder: &dyn Fn(i32) -> Option<String>,
    ) -> Added {
        let live: HashMap<i32, &Sample> = samples.iter().map(|p| (p.pid, p)).collect();
        let mut before = std::mem::take(&mut self.seen);
        if with_children {
            // A parent's count takes in a child it waited for, which was counted already.
            let ended: Vec<(i32, u64)> = before
                .iter()
                .filter(|(pid, was)| was.missed == 0 && live.get(pid).is_none_or(|p| p.start != was.start))
                .map(|(_, was)| (was.ppid, was.wrote))
                .collect();
            for (parent, wrote) in ended {
                if let Some(parent) = before.get_mut(&parent) {
                    parent.owed = parent.owed.saturating_add(wrote);
                }
            }
        }
        let mut added = Added::default();
        let mut tally = Tally::new();
        for p in samples {
            let Some(wrote) = p.wrote else { continue };
            let was = before.remove(&p.pid).filter(|was| was.start == p.start);
            let (last, owed, mut writer) = match was {
                Some(was) => (was.wrote, was.owed, was.writer),
                // What a process wrote before the first look is not from this fall.
                None if !self.looked => (wrote, 0, None),
                None => (0, 0, None),
            };
            let grew = wrote.saturating_sub(last);
            let own = grew.saturating_sub(owed);
            if own > 0 {
                let job = job_of(p, &live, jobs);
                match job {
                    Some(job) => *added.jobs.entry(job.id.clone()).or_default() += own,
                    None => added.others = added.others.saturating_add(own),
                }
                let who = match job {
                    Some(job) => job.writer.clone(),
                    None => {
                        if writer.is_none() && own >= WORTH_NAMING {
                            writer = program(p.pid).map(|name| Writer::Program {
                                name,
                                folder: folder(p.pid),
                                under: outermost(p, &live).and_then(program),
                            });
                        }
                        writer.clone().unwrap_or(Writer::Unnamed)
                    }
                };
                merge(&mut tally, [(&who, &own)]);
            }
            let seen = Seen { start: p.start, missed: 0, ppid: p.ppid, wrote, owed: owed.saturating_sub(grew), writer };
            self.seen.insert(p.pid, seen);
        }
        // One that could not be read this time may be back at the next, and is not new then.
        for (pid, mut was) in before {
            was.missed += 1;
            if was.missed <= MISSED {
                self.seen.entry(pid).or_insert(was);
            }
        }
        self.looked = true;
        match self.recent.back_mut().filter(|(from, _)| at < *from + 60) {
            Some((_, minute)) => merge(minute, &tally),
            None => self.recent.push_back((at, tally)),
        }
        while self.recent.front().is_some_and(|(from, _)| from + HOUR < at) {
            if let Some((_, minute)) = self.recent.pop_front() {
                merge(&mut self.older, &minute);
            }
        }
        added
    }

    /// Free disk was measured: whether it has now fallen by another `FALL`.
    /// `room` counts purgeable data and `real` does not. The larger fall is taken: while macOS
    /// evicts data to make way for what is written, only `room` goes down.
    pub fn measured(&mut self, room: u64, real: u64, at: u64) -> Option<Fall> {
        self.hour.retain(|(from, _)| from + HOUR >= at);
        let (since, high_room, high_real) = *self.mark.get_or_insert((at, room, real));
        let lost = high_room.saturating_sub(room).max(high_real.saturating_sub(real));
        if lost == 0 {
            // Room came back: what was written up to here did not cost any.
            self.mark = Some((at, room, real));
            self.recent.clear();
            self.older.clear();
            return None;
        }
        if lost < FALL {
            self.mark = Some((since, high_room.max(room), high_real.max(real)));
            return None;
        }
        self.mark = Some((at, room, real));
        let mut wrote = std::mem::take(&mut self.older);
        for (from, minute) in std::mem::take(&mut self.recent) {
            merge(&mut wrote, &minute);
            self.hour.push_back((from, minute));
        }
        Some(Fall { lost, secs: at.saturating_sub(since), wrote })
    }

    /// Who wrote while the disk fell in the last hour.
    pub fn last_hour(&self, at: u64) -> Tally {
        let mut all = Tally::new();
        for (from, minute) in self.hour.iter().chain(&self.recent) {
            if from + HOUR >= at {
                merge(&mut all, minute);
            }
        }
        all
    }
}

/// The processes a test says there are, with program and folder: a line each of pid, parent,
/// bytes written, program and folder in `$PRESSROOM_TEST_WRITERS`.
fn told_by_a_test() -> Option<Vec<(Sample, String, String)>> {
    let file = std::env::var_os("PRESSROOM_TEST_WRITERS").filter(|_| cfg!(debug_assertions))?;
    let text = std::fs::read_to_string(file).ok()?;
    let line = |l: &str| {
        let w: Vec<&str> = l.split_whitespace().collect();
        let (pid, ppid) = (w.first()?.parse().ok()?, w.get(1)?.parse().ok()?);
        let (own, children) = (0.0, 0.0);
        let wrote = Some(w.get(2)?.parse().ok()?);
        let p = Sample { pid, ppid, pgid: pid, start: 1, own, children, memory: 0, wrote };
        Some((p, w.get(3)?.to_string(), w.get(4)?.to_string()))
    };
    Some(text.lines().filter_map(line).collect())
}

/// The processes `p` was started from, nearest first, itself included.
fn line_of<'a>(p: &'a Sample, live: &HashMap<i32, &'a Sample>) -> Vec<&'a Sample> {
    let mut line = vec![p];
    while let Some(parent) = live.get(&line[line.len() - 1].ppid) {
        if parent.pid <= 1 || line.len() >= 64 || line.iter().any(|q| q.pid == parent.pid) {
            break;
        }
        line.push(parent);
    }
    line
}

fn outermost(p: &Sample, live: &HashMap<i32, &Sample>) -> Option<i32> {
    line_of(p, live).last().map(|top| top.pid).filter(|pid| *pid != p.pid)
}

fn job_of<'a>(p: &Sample, live: &HashMap<i32, &Sample>, jobs: &'a [Root]) -> Option<&'a Root> {
    let line = line_of(p, live);
    let is_run = |j: &&Root, q: &Sample| j.pid.and_then(|pid| i32::try_from(pid).ok()) == Some(q.pid);
    // By descent first: two jobs may share a process group, but a process has one parent.
    line.iter().find_map(|q| jobs.iter().find(|j| is_run(j, q))).or_else(|| {
        line.iter().find_map(|q| jobs.iter().find(|j| j.groups.contains(&q.pgid) || j.pids.contains(&q.pid)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: i32, ppid: i32, wrote: u64) -> Sample {
        Sample { pid, ppid, pgid: pid, start: pid as u64, own: 0.0, children: 0.0, memory: 0, wrote: Some(wrote) }
    }

    fn add(w: &mut Writers, samples: &[Sample], jobs: &[Root], with_children: bool) -> Added {
        let program = |pid: i32| Some(format!("p{pid}"));
        let folder = |pid: i32| (pid != 9).then(|| format!("/w/{pid}"));
        w.add(samples, jobs, 100, with_children, &program, &folder)
    }

    /// A machine with no purgeable data: both figures the same.
    fn both(w: &mut Writers, free: u64, at: u64) -> Option<Fall> {
        w.measured(free, free, at)
    }

    fn job(pid: u32) -> Root {
        let writer = Writer::Job { id: "j-1".into(), holder: "agent:a".into(), label: "build".into() };
        Root { writer, id: "j-1".into(), pid: Some(pid), groups: vec![], pids: vec![] }
    }

    fn named(w: &Tally) -> Vec<(String, u64)> {
        top(w).into_iter().map(|(who, bytes)| (who.said(), bytes)).collect()
    }

    #[test]
    fn a_fall_names_who_wrote_since_the_disk_was_last_that_free() {
        let mut w = Writers::default();
        assert_eq!(both(&mut w, 50 * GB, 100), None);
        // 30 is the job's `run`; 31 builds under it. 40 is an agent's shell, 41 a copy in it.
        let at = |a: u64, b: u64| [p(30, 1, 0), p(31, 30, a), p(40, 1, 7 * GB), p(41, 40, b)];
        assert_eq!(add(&mut w, &at(5 * GB, 5 * GB), &[job(30)], false), Added::default(), "before the first look");
        let added = add(&mut w, &at(6 * GB, 8 * GB), &[job(30)], false);
        assert_eq!((added.jobs["j-1"], added.others), (GB, 3 * GB));
        assert_eq!(both(&mut w, 50 * GB - 1, 105), None, "less than a GB");
        let fall = both(&mut w, 47 * GB, 160).unwrap();
        assert_eq!((fall.lost, fall.secs), (3 * GB, 60));
        let who = [("p41 in /w/41, under p40".to_string(), 3 * GB), ("job j-1 (build)".into(), GB)];
        assert_eq!(named(&fall.wrote), who);
        // The next fall counts from there, and the hour keeps both.
        add(&mut w, &at(8 * GB, 8 * GB), &[job(30)], false);
        assert_eq!(named(&both(&mut w, 45 * GB, 170).unwrap().wrote), [("job j-1 (build)".to_string(), 2 * GB)]);
        assert_eq!(w.last_hour(170).values().sum::<u64>(), 6 * GB);
        assert!(w.last_hour(100 + HOUR + 1).is_empty());
    }

    #[test]
    fn writes_that_cost_no_room_are_not_blamed_for_a_later_fall() {
        let mut w = Writers::default();
        both(&mut w, 50 * GB, 0);
        add(&mut w, &[p(9, 1, 0), p(8, 1, 0)], &[], false);
        add(&mut w, &[p(9, 1, 30 * GB), p(8, 1, 0)], &[], false);
        assert_eq!(both(&mut w, 50 * GB, 5), None);
        add(&mut w, &[p(9, 1, 30 * GB), p(8, 1, 2 * GB)], &[], false);
        assert_eq!(named(&both(&mut w, 48 * GB, 10).unwrap().wrote), [("p8 in /w/8".to_string(), 2 * GB)]);
    }

    #[test]
    fn a_child_is_counted_once_where_its_parent_takes_in_its_count() {
        let mut w = Writers::default();
        both(&mut w, 50 * GB, 0);
        add(&mut w, &[p(40, 1, 0)], &[], true);
        add(&mut w, &[p(40, 1, 0), p(41, 40, 3 * GB)], &[], true);
        // 41 ended but is not waited for yet; then it is, and 40 wrote 1 GB of its own.
        assert_eq!(add(&mut w, &[p(40, 1, 0)], &[], true).others, 0);
        assert_eq!(add(&mut w, &[p(40, 1, 4 * GB)], &[], true).others, GB);
        assert_eq!(w.last_hour(100).values().sum::<u64>(), 4 * GB);
    }

    #[test]
    fn a_slow_fall_names_all_who_wrote_and_the_hour_only_the_last_hours() {
        let mut w = Writers::default();
        both(&mut w, 50 * GB, 0);
        let look = |w: &mut Writers, a: u64, b: u64, at: u64| {
            w.add(&[p(5, 1, a), p(6, 1, b)], &[], at, false, &|pid| Some(format!("p{pid}")), &|_| None);
            both(w, 50 * GB - (a + b) / 10, at)
        };
        look(&mut w, 0, 0, 10);
        look(&mut w, 9 * GB, 0, 20);
        let at = 3 * HOUR;
        assert_eq!(look(&mut w, 9 * GB, GB / 2, at), None);
        assert_eq!(named(&w.last_hour(at)), [("p6".to_string(), GB / 2)], "not what was hours ago");
        let fall = look(&mut w, 9 * GB, GB, at + 90).unwrap();
        assert_eq!(fall.secs, at + 80, "since it was last that free");
        assert_eq!(named(&fall.wrote), [("p5".to_string(), 9 * GB), ("p6".into(), GB)]);
        assert_eq!(named(&w.last_hour(at + 90)), [("p6".to_string(), GB)]);
        assert_eq!(named(&w.last_hour(at + HOUR + 60)), [("p6".to_string(), GB / 2)]);
    }

    #[test]
    fn a_process_that_could_not_be_read_once_is_not_counted_from_the_start_again() {
        for with_children in [false, true] {
            let mut w = Writers::default();
            add(&mut w, &[p(5, 1, 9 * GB)], &[], with_children);
            assert_eq!(add(&mut w, &[], &[], with_children).others, 0);
            assert_eq!(add(&mut w, &[p(5, 1, 10 * GB)], &[], with_children).others, GB);
        }
    }

    #[test]
    fn a_process_is_its_own_runs_even_in_a_group_two_jobs_share() {
        let mut first = job(30);
        first.groups = vec![7];
        let second = Root { id: "j-2".into(), ..job(40) };
        let mut w = Writers::default();
        add(&mut w, &[], &[], false);
        let child = Sample { pgid: 7, ..p(41, 40, GB) };
        let added = add(&mut w, &[p(30, 1, 0), p(40, 1, 0), child], &[first, second], false);
        assert_eq!(added.jobs.get("j-2"), Some(&GB));
    }

    #[test]
    fn a_fall_shows_while_macos_evicts_and_df_only_hovers() {
        let mut w = Writers::default();
        w.measured(60 * GB, 2 * GB, 0);
        add(&mut w, &[p(5, 1, 0)], &[], false);
        for (k, real) in [(1, 2 * GB + 5), (2, 2 * GB - 5), (3, 2 * GB + 9)] {
            add(&mut w, &[p(5, 1, k * GB / 2)], &[], false);
            let fall = w.measured(60 * GB - k * GB / 2, real, 100 + k);
            assert_eq!(fall.map(|f| (f.lost, named(&f.wrote))), (k == 2).then(|| (GB, vec![("p5 in /w/5".to_string(), GB)])));
        }
    }

    #[test]
    fn a_small_write_is_not_looked_up_and_a_new_process_counts_whole() {
        let mut w = Writers::default();
        both(&mut w, 50 * GB, 0);
        add(&mut w, &[], &[], false);
        add(&mut w, &[p(7, 1, WORTH_NAMING - 1), p(9, 1, WORTH_NAMING)], &[], false);
        let who = [("p9".to_string(), WORTH_NAMING), ("small or short-lived programs".into(), WORTH_NAMING - 1)];
        assert_eq!(named(&w.last_hour(100)), who);
    }

    #[test]
    fn this_process_is_seen_with_its_program_and_folder() {
        let me = std::process::id() as i32;
        assert!(sys::all().contains(&me));
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(sys::folder(me), Some(here.to_string_lossy().to_string()));
        assert!(sys::program(me).unwrap().starts_with("pressroom"), "{:?}", sys::program(me));
        assert_eq!(sys::folder(0), None);
    }
}
