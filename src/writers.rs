//! Who wrote when free disk falls (contracts/local-v1.md, rule 46).
//!
//! Every process's own count of bytes written is read each tick. What a process added goes to
//! the pressroom job it belongs to, or to its program and the folder it works in. Only names
//! and folders are kept: never arguments, and never the environment.

use crate::admit::GB;
use crate::cap::{sys, Sample};
use crate::json::{n64, obj, s, Value};
use std::collections::{HashMap, VecDeque};

/// A fall is recorded each time free disk is this much lower.
pub const FALL: u64 = GB;
const HOUR: u64 = 3600;
/// How many writers a record names.
const NAMED: usize = 5;
/// A process that added less than this in one tick is not looked up.
const WORTH_NAMING: u64 = 1 << 20;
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
    now: Tally,
    /// The highest free disk since the last recorded fall, and when it was that.
    mark: Option<(u64, u64)>,
    hour: VecDeque<(u64, Tally)>,
}

impl Writers {
    /// Read every process and add what each wrote since the last look.
    pub fn look(&mut self, jobs: &[Root]) -> Added {
        let samples = sys::all().into_iter().filter_map(sys::sample).collect::<Vec<_>>();
        self.add(&samples, jobs, sys::WROTE_HAS_CHILDREN, &sys::program, &sys::folder)
    }

    fn add(
        &mut self,
        samples: &[Sample],
        jobs: &[Root],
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
                .filter(|(pid, was)| live.get(pid).is_none_or(|p| p.start != was.start))
                .map(|(_, was)| (was.ppid, was.wrote))
                .collect();
            for (parent, wrote) in ended {
                if let Some(parent) = before.get_mut(&parent) {
                    parent.owed = parent.owed.saturating_add(wrote);
                }
            }
        }
        let mut added = Added::default();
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
                let who = match self.now.len() < MOST_WRITERS || self.now.contains_key(&who) {
                    true => who,
                    false => Writer::Unnamed,
                };
                *self.now.entry(who).or_default() += own;
            }
            let seen = Seen { start: p.start, ppid: p.ppid, wrote, owed: owed.saturating_sub(grew), writer };
            self.seen.insert(p.pid, seen);
        }
        self.looked = true;
        added
    }

    /// Free disk was measured: whether it has now fallen by another `FALL`.
    pub fn measured(&mut self, free: u64, at: u64) -> Option<Fall> {
        while self.hour.front().is_some_and(|(then, _)| then + HOUR < at) {
            self.hour.pop_front();
        }
        let (since, high) = *self.mark.get_or_insert((at, free));
        if free >= high {
            // Room came back: what was written up to here did not cost any.
            self.mark = Some((at, free));
            self.now.clear();
            return None;
        }
        let lost = high - free;
        if lost < FALL {
            return None;
        }
        self.mark = Some((at, free));
        let wrote = std::mem::take(&mut self.now);
        self.hour.push_back((at, wrote.clone()));
        Some(Fall { lost, secs: at.saturating_sub(since), wrote })
    }

    /// Who wrote while the disk fell in the last hour.
    pub fn last_hour(&self) -> Tally {
        let mut all = self.now.clone();
        for (_, wrote) in &self.hour {
            for (who, bytes) in wrote {
                *all.entry(who.clone()).or_default() += bytes;
            }
        }
        all
    }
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
    line_of(p, live).iter().find_map(|q| {
        jobs.iter().find(|j| {
            j.pid.and_then(|pid| i32::try_from(pid).ok()) == Some(q.pid)
                || j.groups.contains(&q.pgid)
                || j.pids.contains(&q.pid)
        })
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
        w.add(samples, jobs, with_children, &program, &folder)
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
        assert_eq!(w.measured(50 * GB, 100), None);
        // 30 is the job's `run`; 31 builds under it. 40 is an agent's shell, 41 a copy in it.
        let at = |a: u64, b: u64| [p(30, 1, 0), p(31, 30, a), p(40, 1, 7 * GB), p(41, 40, b)];
        assert_eq!(add(&mut w, &at(5 * GB, 5 * GB), &[job(30)], false), Added::default(), "before the first look");
        let added = add(&mut w, &at(6 * GB, 8 * GB), &[job(30)], false);
        assert_eq!((added.jobs["j-1"], added.others), (GB, 3 * GB));
        assert_eq!(w.measured(50 * GB - 1, 105), None, "less than a GB");
        let fall = w.measured(47 * GB, 160).unwrap();
        assert_eq!((fall.lost, fall.secs), (3 * GB, 60));
        let who = [("p41 in /w/41, under p40".to_string(), 3 * GB), ("job j-1 (build)".into(), GB)];
        assert_eq!(named(&fall.wrote), who);
        // The next fall counts from there, and the hour keeps both.
        add(&mut w, &at(8 * GB, 8 * GB), &[job(30)], false);
        assert_eq!(named(&w.measured(45 * GB, 170).unwrap().wrote), [("job j-1 (build)".to_string(), 2 * GB)]);
        assert_eq!(w.last_hour().values().sum::<u64>(), 6 * GB);
        assert_eq!(w.measured(45 * GB, 170 + HOUR + 1), None);
        assert!(w.last_hour().is_empty());
    }

    #[test]
    fn writes_that_cost_no_room_are_not_blamed_for_a_later_fall() {
        let mut w = Writers::default();
        w.measured(50 * GB, 0);
        add(&mut w, &[p(9, 1, 0), p(8, 1, 0)], &[], false);
        add(&mut w, &[p(9, 1, 30 * GB), p(8, 1, 0)], &[], false);
        assert_eq!(w.measured(50 * GB, 5), None);
        add(&mut w, &[p(9, 1, 30 * GB), p(8, 1, 2 * GB)], &[], false);
        assert_eq!(named(&w.measured(48 * GB, 10).unwrap().wrote), [("p8 in /w/8".to_string(), 2 * GB)]);
    }

    #[test]
    fn a_child_is_counted_once_where_its_parent_takes_in_its_count() {
        let mut w = Writers::default();
        w.measured(50 * GB, 0);
        add(&mut w, &[p(40, 1, 0)], &[], true);
        add(&mut w, &[p(40, 1, 0), p(41, 40, 3 * GB)], &[], true);
        // 41 ended but is not waited for yet; then it is, and 40 wrote 1 GB of its own.
        assert_eq!(add(&mut w, &[p(40, 1, 0)], &[], true).others, 0);
        assert_eq!(add(&mut w, &[p(40, 1, 4 * GB)], &[], true).others, GB);
        assert_eq!(w.now.values().sum::<u64>(), 4 * GB);
    }

    #[test]
    fn a_small_write_is_not_looked_up_and_a_new_process_counts_whole() {
        let mut w = Writers::default();
        w.measured(50 * GB, 0);
        add(&mut w, &[], &[], false);
        add(&mut w, &[p(7, 1, WORTH_NAMING - 1), p(9, 1, WORTH_NAMING)], &[], false);
        let who = [("p9".to_string(), WORTH_NAMING), ("small or short-lived programs".into(), WORTH_NAMING - 1)];
        assert_eq!(named(&w.now), who);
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
