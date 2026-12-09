//! Mismatch detection and confirmation in the coordinator (plan.md E8.2–E8.6).
//!
//! Every session reports a fingerprint in `hello_ack`, and again in `fingerprint_changed` when the
//! worker notices an upgrade. The first fingerprint of a run becomes its baseline. A worker is
//! given tasks only once its fingerprint is approved:
//! - equal to the baseline, or different only in OS, kernel or CPU (logged);
//! - or accepted earlier in the run (the `approvals` table), or by `--accept-mismatch <id>`;
//! - or accepted at the prompt. Without a terminal, a worker that would need the prompt is excluded
//!   instead, and its fingerprint ID is printed for `--accept-mismatch`.
//!
//! A blocking difference (another protocol, a missing encoder or decoder) excludes the worker.
//! Tasks that finish while their worker's fingerprint awaits a decision are held, not accepted.
//! Before an archive is packed, chunks from fingerprints with different calibration output are
//! either kept or encoded again on baseline-like workers (E8.6), as the operator chose once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, IsTerminal, Write};
use std::thread;

use serde_json::Value;
use xdis_jobs::TaskError;
use xdis_ledger::{AttemptEnd, Decision, Ledger, MixedPolicy, TaskState};

use super::{remove_dir, Driver, Event, InFlight, Phase, Ready};
use crate::fingerprint::{compare, table, worst, Fingerprint, Severity};

/// Every worker was excluded: nothing can run (exit code 3, E8.4).
#[derive(Debug, thiserror::Error)]
#[error("no worker is left to run tasks: every worker was excluded")]
pub struct NoWorkers;

#[derive(Debug, Clone)]
enum Question {
    /// Worker `worker`'s fingerprint `id` differs from the baseline.
    Mismatch { worker: usize, id: String },
    /// The baseline changed; open archives have chunks from `old`.
    Rebaseline { old: Fingerprint },
    /// Some archive mixes chunks with different calibration output.
    Mixed,
}

#[derive(Debug)]
enum Asking {
    Choice(Question),
    /// `a` or `b` was chosen for a calibration difference: waiting for `yes`.
    Confirm {
        worker: usize,
        id: String,
        decision: Decision,
    },
}

pub(super) struct State {
    pub(super) baseline: Option<Fingerprint>,
    known: HashMap<String, Fingerprint>,
    interactive: bool,
    questions: VecDeque<Question>,
    asking: Option<Asking>,
    /// Lines typed before a question was open (or stdin's end, `None`), oldest first.
    typed: VecDeque<Option<String>>,
    reader: bool,
    mixed: Option<MixedPolicy>,
    mixed_noted: bool,
    /// `q` was answered: the run stops.
    pub(super) quit: bool,
}

impl State {
    pub(super) fn load(ledger: &Ledger, run_id: &str) -> anyhow::Result<State> {
        let baseline = ledger
            .baseline(run_id)?
            .and_then(|j| Fingerprint::from_str_json(&j));
        let interactive =
            std::io::stdin().is_terminal() || std::env::var("XDIS_TEST_ASSUME_TTY").is_ok_and(|v| v == "1");
        Ok(State {
            baseline,
            known: HashMap::new(),
            interactive,
            questions: VecDeque::new(),
            asking: None,
            typed: VecDeque::new(),
            reader: false,
            mixed: ledger.mixed_policy(run_id)?,
            mixed_noted: false,
            quit: false,
        })
    }
}

impl<W: Write> Driver<'_, W> {
    /// A session reported its fingerprint: in `hello_ack` (`changed` false) or later.
    pub(super) fn on_fingerprint(&mut self, wi: usize, value: &Value, changed: bool) -> anyhow::Result<()> {
        let name = self.workers[wi].name.clone();
        let Some(fp) = Fingerprint::from_json(value) else {
            let _ = writeln!(
                self.out,
                "Worker {name} sent no usable fingerprint; it is not used."
            );
            return self.exclude(wi);
        };
        if let Some(s) = &self.workers[wi].session {
            self.ledger
                .set_session_fingerprint(&s.id, &fp.id, &fp.to_json().to_string())?;
        }
        if changed {
            if self.workers[wi]
                .fingerprint
                .as_ref()
                .is_some_and(|f| f.id == fp.id)
            {
                return Ok(());
            }
            let _ = writeln!(
                self.out,
                "Worker {name}'s fingerprint changed to {}: it gets no new tasks, and the tasks it finishes are \
                 held, until it is checked.",
                fp.id
            );
        }
        self.mismatch.known.insert(fp.id.clone(), fp.clone());
        let w = &mut self.workers[wi];
        w.fingerprint = Some(fp);
        w.approved = false;
        self.evaluate(wi)
    }

    /// Compares worker `wi`'s fingerprint with the baseline and approves, excludes or asks.
    fn evaluate(&mut self, wi: usize) -> anyhow::Result<()> {
        let w = &self.workers[wi];
        let (name, fp) = (
            w.name.clone(),
            w.fingerprint.clone().expect("evaluated after a fingerprint"),
        );
        let run = self.layout.run_id.clone();
        let Some(baseline) = self.mismatch.baseline.clone() else {
            self.ledger.set_baseline(&run, &fp.to_json().to_string())?;
            self.ledger
                .set_approval(&run, &fp.id, &name, Decision::Baseline)?;
            self.out
                .info(format_args!("Baseline fingerprint: {} (worker {name}).", fp.id));
            self.mismatch.baseline = Some(fp);
            return self.approve(wi);
        };
        let diffs = compare(&baseline, &fp);
        match worst(&diffs) {
            None => self.approve(wi),
            Some(Severity::Info) => {
                let fields: Vec<&str> = diffs.iter().map(|d| d.field.as_str()).collect();
                let _ = writeln!(
                    self.out,
                    "Worker {name} differs from the baseline only in {}.",
                    fields.join(", ")
                );
                self.approve(wi)
            }
            Some(Severity::Blocking) => {
                let _ = write!(
                    self.out,
                    "Worker {name} cannot be used: its fingerprint {} differs from the baseline {} in a way \
                     xdis cannot work with:\n{}",
                    fp.id,
                    baseline.id,
                    table(&diffs)
                );
                self.exclude(wi)
            }
            Some(Severity::Confirm) => match self.ledger.approval(&run, &fp.id)? {
                Some(Decision::Accept | Decision::Baseline) => self.approve(wi),
                Some(Decision::Exclude) => {
                    let _ = writeln!(
                        self.out,
                        "Worker {name} was excluded from this run earlier; not using it."
                    );
                    self.exclude(wi)
                }
                None if self.opts.accept_mismatch.contains(&fp.id) => {
                    self.ledger.set_approval(&run, &fp.id, &name, Decision::Accept)?;
                    let _ = writeln!(
                        self.out,
                        "Worker {name}'s fingerprint {} is accepted (--accept-mismatch).",
                        fp.id
                    );
                    self.approve(wi)
                }
                None if self.opts.exclude_workers.contains(&name) => {
                    let _ = writeln!(
                        self.out,
                        "Worker {name} differs from the baseline; excluded (--exclude-worker)."
                    );
                    self.exclude(wi)
                }
                None => self.queue(Question::Mismatch {
                    worker: wi,
                    id: fp.id.clone(),
                }),
            },
        }
    }

    fn approve(&mut self, wi: usize) -> anyhow::Result<()> {
        self.workers[wi].approved = true;
        for f in std::mem::take(&mut self.workers[wi].held) {
            self.on_task_result(f, wi, Ok(()))?;
        }
        Ok(())
    }

    /// Takes worker `wi` out of this invocation: its session ends and it is not restarted.
    fn exclude(&mut self, wi: usize) -> anyhow::Result<()> {
        let w = &mut self.workers[wi];
        w.excluded = true;
        w.approved = false;
        w.restart_at = None;
        self.requeue_held(wi, "worker excluded")?;
        self.lose_worker(wi, "excluded")?;
        if self.workers.iter().all(|w| w.excluded) {
            return Err(NoWorkers.into());
        }
        Ok(())
    }

    /// Returns held results to the queue: they are encoded again.
    pub(super) fn requeue_held(&mut self, wi: usize, reason: &str) -> anyhow::Result<()> {
        for f in std::mem::take(&mut self.workers[wi].held) {
            self.ledger.end_attempt(
                f.lease,
                &AttemptEnd::Requeued {
                    reason: reason.into(),
                },
            )?;
            remove_dir(&self.layout.incoming(f.unit, f.idx))?;
            if let Some(unit) = self.open.get_mut(&f.unit) {
                unit.in_flight -= 1;
                if unit.failed.is_none() {
                    self.ready.insert(Ready {
                        ordinal: unit.record.ordinal,
                        unit: f.unit,
                        idx: f.idx,
                    });
                }
                self.after_task(f.unit)?;
            }
        }
        Ok(())
    }

    /// A task's result from worker `wi`: held while the worker's fingerprint awaits a decision.
    pub(super) fn deliver(
        &mut self,
        wi: usize,
        f: InFlight,
        result: Result<(), TaskError>,
    ) -> anyhow::Result<()> {
        if result.is_ok() && !self.workers[wi].approved && f.cancelled.is_none() {
            self.ledger.advance(f.lease, TaskState::Verifying)?;
            self.workers[wi].held.push(f);
            return Ok(());
        }
        self.on_task_result(f, wi, result)
    }

    /// True if worker `wi` produces the baseline's bytes (or there is no baseline yet).
    pub(super) fn baseline_like(&self, wi: usize) -> bool {
        match (&self.mismatch.baseline, &self.workers[wi].fingerprint) {
            (None, _) => true,
            (Some(b), Some(f)) => b.same_output(f),
            (Some(_), None) => false,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Questions

    fn queue(&mut self, q: Question) -> anyhow::Result<()> {
        self.mismatch.questions.push_back(q);
        self.ask_next()
    }

    fn still_open(&self, q: &Question) -> bool {
        match q {
            Question::Mismatch { worker, id } => {
                let w = &self.workers[*worker];
                !w.approved && !w.excluded && w.fingerprint.as_ref().is_some_and(|f| &f.id == id)
            }
            Question::Rebaseline { .. } => true,
            Question::Mixed => self.mismatch.mixed.is_none(),
        }
    }

    fn ask_next(&mut self) -> anyhow::Result<()> {
        while self.mismatch.asking.is_none() {
            let Some(q) = self.mismatch.questions.pop_front() else {
                return Ok(());
            };
            if !self.still_open(&q) {
                continue;
            }
            if !self.mismatch.interactive {
                self.default_answer(q)?;
                continue;
            }
            let Some(text) = self.question_text(&q)? else {
                continue;
            };
            let _ = write!(self.out, "{text}");
            let _ = self.out.flush();
            self.mismatch.asking = Some(Asking::Choice(q));
            self.start_reader();
        }
        Ok(())
    }

    fn question_text(&mut self, q: &Question) -> anyhow::Result<Option<String>> {
        Ok(Some(match q {
            Question::Mismatch { worker, .. } => {
                let w = &self.workers[*worker];
                let fp = w.fingerprint.as_ref().expect("still open");
                let baseline = self.mismatch.baseline.as_ref().expect("compared with it");
                let diffs = compare(baseline, fp);
                let note = if fp.same_output(baseline) {
                    ""
                } else {
                    "Its calibration output differs: pages it encodes are not byte-identical to the baseline's.\n"
                };
                format!(
                    "\nWorker {} differs from the baseline (fingerprint {} against {}):\n{}{note}\
                     [a] accept for this run   [e] exclude this worker for this run   \
                     [b] use this worker as the new baseline   [q] quit\n> ",
                    w.name,
                    fp.id,
                    baseline.id,
                    table(&diffs)
                )
            }
            Question::Rebaseline { old } => {
                let units = self.units_from(&old.id)?;
                if units.is_empty() {
                    return Ok(None);
                }
                let mut text = format!(
                    "\n{} open archives have chunks encoded under the old baseline ({}):\n",
                    units.len(),
                    old.id
                );
                for (id, _) in &units {
                    text.push_str(&format!("  {}\n", self.open[id].record.path.display()));
                }
                text.push_str("[r] encode those chunks again on the new baseline   [k] keep them\n> ");
                text
            }
            Question::Mixed => {
                let first = self
                    .open
                    .values()
                    .find(|u| u.awaiting_mixed)
                    .map_or_else(String::new, |u| format!(" (first: {})", u.record.path.display()));
                format!(
                    "\nAn archive mixes chunks from workers whose calibration output differs{first}.\n\
                     [k] keep mixed archives   [r] encode the chunks that differ from the baseline again\n\
                     The answer holds for the rest of this run.\n> "
                )
            }
        }))
    }

    /// What happens without a terminal (or once stdin is closed).
    fn default_answer(&mut self, q: Question) -> anyhow::Result<()> {
        match q {
            Question::Mismatch { worker, id } => {
                let w = &self.workers[worker];
                let fp = w.fingerprint.as_ref().expect("still open");
                let baseline = self.mismatch.baseline.as_ref().expect("compared with it");
                let _ = write!(
                    self.out,
                    "Worker {} is excluded: its fingerprint {id} differs from the baseline {}:\n{}\
                     To use it, rerun with --accept-mismatch {id}.\n",
                    w.name,
                    baseline.id,
                    table(&compare(baseline, fp))
                );
                self.exclude(worker)
            }
            Question::Rebaseline { .. } => Ok(()),
            Question::Mixed => {
                let _ = writeln!(
                    self.out,
                    "Archives that mix chunks with different calibration output are kept as they are."
                );
                self.set_mixed(MixedPolicy::Keep, false)
            }
        }
    }

    fn start_reader(&mut self) {
        // At the full-screen view, its key reader reads lines until the questions are answered.
        if let Some(keys) = &self.keys {
            keys.lines(true);
            return;
        }
        if self.mismatch.reader {
            return;
        }
        self.mismatch.reader = true;
        let tx = self.events_tx.clone();
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.send(Event::Answer(Some(line))).is_err() {
                    return;
                }
            }
            let _ = tx.send(Event::Answer(None));
        });
    }

    /// Questions asked or waiting to be (E10.1).
    pub(super) fn waiting(&self) -> usize {
        self.mismatch.questions.len() + usize::from(self.mismatch.asking.is_some())
    }

    /// A line typed at the prompt, or `None` when stdin closed. Lines typed ahead wait for the
    /// next question, as at a terminal; [`Driver::take_typed`] answers with them.
    pub(super) fn on_answer(&mut self, line: Option<String>) {
        self.mismatch.typed.push_back(line);
    }

    /// Answers open questions with lines typed so far; called after every event.
    pub(super) fn take_typed(&mut self) -> anyhow::Result<()> {
        while !self.mismatch.quit {
            match self.mismatch.typed.front() {
                None => break,
                Some(Some(_)) if self.mismatch.asking.is_none() => break,
                Some(_) => {}
            }
            let line = self.mismatch.typed.pop_front().expect("a typed line");
            self.answer(line)?;
        }
        Ok(())
    }

    fn answer(&mut self, line: Option<String>) -> anyhow::Result<()> {
        let Some(line) = line else {
            self.mismatch.interactive = false;
            if let Some(asking) = self.mismatch.asking.take() {
                let q = match asking {
                    Asking::Choice(q) => q,
                    Asking::Confirm { worker, id, .. } => Question::Mismatch { worker, id },
                };
                let _ = writeln!(self.out);
                if self.still_open(&q) {
                    self.default_answer(q)?;
                }
            }
            return self.ask_next();
        };
        let answer = line.trim().to_ascii_lowercase();
        let Some(asking) = self.mismatch.asking.take() else {
            return Ok(());
        };
        match asking {
            Asking::Confirm { worker, id, decision } => {
                if answer == "yes" {
                    self.decide(worker, &id, decision)?;
                } else {
                    let _ = writeln!(self.out, "Not confirmed.");
                    self.mismatch
                        .questions
                        .push_front(Question::Mismatch { worker, id });
                }
            }
            Asking::Choice(q) => match (q.clone(), answer.as_str()) {
                (Question::Mismatch { worker, id }, "a" | "b") => {
                    let decision = if answer == "a" {
                        Decision::Accept
                    } else {
                        Decision::Baseline
                    };
                    if self.still_open(&q) {
                        if self.baseline_like(worker) {
                            self.decide(worker, &id, decision)?;
                        } else {
                            let _ = write!(
                                self.out,
                                "Its calibration output differs from the baseline's. Type yes to confirm: "
                            );
                            let _ = self.out.flush();
                            self.mismatch.asking = Some(Asking::Confirm { worker, id, decision });
                            return Ok(());
                        }
                    }
                }
                (Question::Mismatch { worker, id }, "e") => {
                    if self.still_open(&q) {
                        self.decide(worker, &id, Decision::Exclude)?;
                    }
                }
                (Question::Mismatch { .. }, "q") => {
                    self.mismatch.quit = true;
                    return Ok(());
                }
                (Question::Rebaseline { old }, "r") => {
                    for (unit, idxs) in self.units_from(&old.id)? {
                        self.reencode(unit, &idxs)?;
                    }
                }
                (Question::Rebaseline { .. }, "k") => {}
                (Question::Mixed, "k") => self.set_mixed(MixedPolicy::Keep, true)?,
                (Question::Mixed, "r") => self.set_mixed(MixedPolicy::Reencode, true)?,
                _ => {
                    let _ = write!(self.out, "Answer with one of the letters in brackets.\n> ");
                    let _ = self.out.flush();
                    self.mismatch.asking = Some(Asking::Choice(q));
                    return Ok(());
                }
            },
        }
        self.ask_next()
    }

    fn decide(&mut self, wi: usize, id: &str, decision: Decision) -> anyhow::Result<()> {
        let name = self.workers[wi].name.clone();
        self.ledger
            .set_approval(&self.layout.run_id, id, &name, decision)?;
        match decision {
            Decision::Accept => {
                let _ = writeln!(self.out, "Worker {name} accepted for this run.");
                self.approve(wi)
            }
            Decision::Exclude => {
                let _ = writeln!(self.out, "Worker {name} excluded for this run.");
                self.exclude(wi)
            }
            Decision::Baseline => self.rebaseline(wi),
        }
    }

    /// E8.3 `b`: worker `wi`'s fingerprint becomes the baseline. Other workers are checked again
    /// against it, and the operator chooses what happens to chunks from the old baseline.
    fn rebaseline(&mut self, wi: usize) -> anyhow::Result<()> {
        let run = self.layout.run_id.clone();
        let w = &self.workers[wi];
        let (name, fp) = (
            w.name.clone(),
            w.fingerprint.clone().expect("rebaselined after a fingerprint"),
        );
        let old = self.mismatch.baseline.replace(fp.clone());
        self.ledger.set_baseline(&run, &fp.to_json().to_string())?;
        self.ledger
            .set_approval(&run, &fp.id, &name, Decision::Baseline)?;
        let _ = writeln!(self.out, "Worker {name} is the new baseline ({}).", fp.id);
        self.approve(wi)?;
        let Some(old) = old else { return Ok(()) };
        if self.ledger.approval(&run, &old.id)? == Some(Decision::Baseline) {
            self.ledger.drop_approval(&run, &old.id)?;
        }
        for j in 0..self.workers.len() {
            let w = &mut self.workers[j];
            if j != wi && !w.excluded && w.fingerprint.is_some() {
                w.approved = false;
                self.evaluate(j)?;
            }
        }
        if !old.same_output(&fp) {
            self.mismatch.questions.push_back(Question::Rebaseline { old });
        }
        Ok(())
    }

    /// Open units with chunks done under fingerprint `id`, and those chunks.
    fn units_from(&self, id: &str) -> anyhow::Result<Vec<(i64, Vec<u32>)>> {
        let mut units = Vec::new();
        let mut open: Vec<i64> = self
            .open
            .iter()
            .filter(|(_, u)| u.phase == Phase::Encoding && u.failed.is_none())
            .map(|(id, _)| *id)
            .collect();
        open.sort_by_key(|u| self.open[u].record.ordinal);
        for unit in open {
            let idxs: Vec<u32> = self
                .ledger
                .tasks(unit)?
                .into_iter()
                .filter(|t| t.state == TaskState::Done && t.fingerprint_id.as_deref() == Some(id))
                .map(|t| t.idx)
                .collect();
            if !idxs.is_empty() {
                units.push((unit, idxs));
            }
        }
        Ok(units)
    }

    /// Encodes the given done chunks of `unit` again, on baseline-like workers only.
    fn reencode(&mut self, unit: i64, idxs: &[u32]) -> anyhow::Result<()> {
        let mut redone = 0;
        for &idx in idxs {
            let u = self.open.get(&unit).expect("open");
            let task_id = u.task_ids[idx as usize];
            self.ledger.redo_task(task_id)?;
            remove_dir(&self.layout.done(unit, idx))?;
            let u = self.open.get_mut(&unit).expect("open");
            u.remaining += 1;
            u.baseline_only.insert(idx);
            self.ready.insert(Ready {
                ordinal: u.record.ordinal,
                unit,
                idx,
            });
            redone += 1;
        }
        let name = self.open[&unit].record.path.display().to_string();
        let _ = writeln!(
            self.out,
            "Encoding {redone} chunks of {name} again on the baseline."
        );
        Ok(())
    }

    fn known_fingerprint(&mut self, id: &str) -> anyhow::Result<Option<Fingerprint>> {
        if let Some(fp) = self.mismatch.known.get(id) {
            return Ok(Some(fp.clone()));
        }
        let fp = self
            .ledger
            .fingerprint_json(&self.layout.run_id, id)?
            .and_then(|j| Fingerprint::from_str_json(&j));
        if let Some(fp) = &fp {
            self.mismatch.known.insert(id.to_string(), fp.clone());
        }
        Ok(fp)
    }

    /// E8.6, before unit `id` is packed: true if packing must wait (for an answer, or for chunks
    /// encoded again).
    pub(super) fn mixed_hold(&mut self, id: i64) -> anyhow::Result<bool> {
        let Some(baseline) = self.mismatch.baseline.clone() else {
            return Ok(false);
        };
        let mut outputs = HashSet::new();
        let mut differing = Vec::new();
        for t in self.ledger.tasks(id)? {
            let Some(fid) = &t.fingerprint_id else { continue };
            let Some(fp) = self.known_fingerprint(fid)? else {
                continue;
            };
            outputs.insert(format!("{:?}", fp.calibration()));
            if !fp.same_output(&baseline) {
                differing.push(t.idx);
            }
        }
        if outputs.len() <= 1 || differing.is_empty() {
            return Ok(false);
        }
        let name = self.open[&id].record.path.display().to_string();
        match self.mismatch.mixed {
            Some(MixedPolicy::Keep) => Ok(false),
            Some(MixedPolicy::Reencode) => {
                if !(0..self.workers.len()).any(|i| !self.workers[i].excluded && self.baseline_like(i)) {
                    let _ = writeln!(
                        self.out,
                        "No worker with the baseline's output is available, so {name} keeps its mixed chunks."
                    );
                    return Ok(false);
                }
                self.reencode(id, &differing)?;
                Ok(true)
            }
            None if !self.mismatch.interactive => {
                if !self.mismatch.mixed_noted {
                    self.mismatch.mixed_noted = true;
                    let _ = writeln!(
                        self.out,
                        "{name} mixes chunks with different calibration output; kept as it is (no terminal to ask)."
                    );
                }
                Ok(false)
            }
            None => {
                let unit = self.open.get_mut(&id).expect("open");
                if !unit.awaiting_mixed {
                    unit.awaiting_mixed = true;
                    let asked = self
                        .mismatch
                        .questions
                        .iter()
                        .any(|q| matches!(q, Question::Mixed))
                        || matches!(self.mismatch.asking, Some(Asking::Choice(Question::Mixed)));
                    if !asked {
                        self.queue(Question::Mixed)?;
                    }
                }
                Ok(true)
            }
        }
    }

    fn set_mixed(&mut self, policy: MixedPolicy, store: bool) -> anyhow::Result<()> {
        self.mismatch.mixed = Some(policy);
        if store {
            self.ledger.set_mixed_policy(&self.layout.run_id, policy)?;
        }
        let waiting: Vec<i64> = self
            .open
            .iter()
            .filter(|(_, u)| u.awaiting_mixed)
            .map(|(id, _)| *id)
            .collect();
        for id in waiting {
            self.open.get_mut(&id).expect("open").awaiting_mixed = false;
            self.after_task(id)?;
        }
        Ok(())
    }
}
