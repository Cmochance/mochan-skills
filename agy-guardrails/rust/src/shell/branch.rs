//! Shared `Start` / `&&` / `||` / `;` / `|` / subshell conditional branch state merger
//! (`NavMerge`, `merge_states`, `BranchTracker`).

use std::path::{Path, PathBuf};

use super::{Connector, VarMap};

pub(crate) const MAX_CANDIDATE_STATES: usize = 4;

pub(crate) trait NavMerge: Clone + Eq {
    type NavKey: Eq;
    fn nav_key(&self) -> Self::NavKey;
    fn shell_vars(&self) -> &VarMap;
    fn merge_same_nav(&mut self, other: &Self);
    fn fold_into_overflow(&mut self, dropped: &Self);
    fn overflow_fallback(cwd: &Path) -> Self;
    fn inherit_subshell_side_effects(&mut self, _sub_exits: &[Self]) {}
}

pub(crate) fn merge_states<S: NavMerge>(states: Vec<S>, cwd: &Path) -> Vec<S> {
    let mut merged: Vec<S> = Vec::new();
    for st in states {
        let key = st.nav_key();
        if let Some(existing) = merged.iter_mut().find(|m| m.nav_key() == key) {
            existing.merge_same_nav(&st);
        } else {
            merged.push(st);
        }
    }
    if merged.len() > MAX_CANDIDATE_STATES {
        let mut sentinel = S::overflow_fallback(cwd);
        for dropped in merged.drain(MAX_CANDIDATE_STATES - 1..) {
            sentinel.fold_into_overflow(&dropped);
        }
        let s_key = sentinel.nav_key();
        if let Some(existing) = merged.iter_mut().find(|m| m.nav_key() == s_key) {
            existing.merge_same_nav(&sentinel);
        } else {
            merged.push(sentinel);
        }
    }
    merged
}

/// Shared `Start` / `&&` / `||` / `;` / `|` / subshell branch state tracker.
pub(crate) struct BranchTracker<S: NavMerge> {
    cwd: PathBuf,
    started: bool,
    pub active: Vec<S>,
    pub bypass_ok: Vec<S>,
    pub bypass_fail: Vec<S>,
    pub last_succ: Vec<S>,
    pub last_fail: Vec<S>,
    stack: Vec<(Vec<S>, Vec<S>, Vec<S>)>,
}

impl<S: NavMerge> BranchTracker<S> {
    pub(crate) fn new(initial: &[S], cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            started: false,
            active: initial.to_vec(),
            bypass_ok: Vec::new(),
            bypass_fail: Vec::new(),
            last_succ: Vec::new(),
            last_fail: Vec::new(),
            stack: Vec::new(),
        }
    }

    pub(crate) fn on_connector(&mut self, conn: Connector) {
        if !self.started {
            self.started = true;
            return;
        }
        match conn {
            Connector::Start => {}
            Connector::Pipe => {
                if !self.last_succ.is_empty() {
                    self.active = self.last_succ.clone();
                }
            }
            Connector::And => {
                let mut next_active = std::mem::take(&mut self.last_succ);
                next_active.append(&mut self.bypass_ok);
                self.active = merge_states(next_active, &self.cwd);

                let mut next_fail = std::mem::take(&mut self.last_fail);
                next_fail.append(&mut self.bypass_fail);
                self.bypass_fail = merge_states(next_fail, &self.cwd);
            }
            Connector::Or => {
                let mut next_active = std::mem::take(&mut self.last_fail);
                next_active.append(&mut self.bypass_fail);
                self.active = merge_states(next_active, &self.cwd);

                let mut next_ok = std::mem::take(&mut self.last_succ);
                next_ok.append(&mut self.bypass_ok);
                self.bypass_ok = merge_states(next_ok, &self.cwd);
            }
            Connector::Seq => {
                let mut all = std::mem::take(&mut self.last_succ);
                all.append(&mut self.last_fail);
                all.append(&mut self.bypass_ok);
                all.append(&mut self.bypass_fail);
                self.active = merge_states(all, &self.cwd);
            }
        }
    }

    pub(crate) fn open_subshells(&mut self, count: usize) {
        for _ in 0..count {
            self.stack.push((
                self.active.clone(),
                std::mem::take(&mut self.bypass_ok),
                std::mem::take(&mut self.bypass_fail),
            ));
        }
    }

    pub(crate) fn finish_segment(&mut self, succ: Vec<S>, fail: Vec<S>, negated: bool) {
        let (s, f) = if negated { (fail, succ) } else { (succ, fail) };
        self.last_succ = merge_states(s, &self.cwd);
        self.last_fail = merge_states(f, &self.cwd);
    }

    pub(crate) fn close_subshells(&mut self, count: usize) {
        for _ in 0..count {
            if let Some((saved_active, saved_ok, saved_fail)) = self.stack.pop() {
                let mut sub_succ = std::mem::take(&mut self.last_succ);
                sub_succ.append(&mut self.bypass_ok);
                let sub_succ = merge_states(sub_succ, &self.cwd);

                let mut sub_fail = std::mem::take(&mut self.last_fail);
                sub_fail.append(&mut self.bypass_fail);
                let sub_fail = merge_states(sub_fail, &self.cwd);

                self.last_succ = if sub_succ.is_empty() {
                    Vec::new()
                } else {
                    let mut out = saved_active.clone();
                    for st in &mut out {
                        st.inherit_subshell_side_effects(&sub_succ);
                    }
                    out
                };
                self.last_fail = if sub_fail.is_empty() {
                    Vec::new()
                } else {
                    let mut out = saved_active;
                    for st in &mut out {
                        st.inherit_subshell_side_effects(&sub_fail);
                    }
                    out
                };
                self.bypass_ok = saved_ok;
                self.bypass_fail = saved_fail;
            }
        }
    }
}
