// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! One-shot background jobs (LVS overlay, DC adjoint) that run on worker threads
//! and wake the event loop on completion, so the UI thread never blocks on a
//! subprocess.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustschem_sim::DcAdjointEntry;

use crate::cross_probe::LvsRunReport;

/// Callback that wakes the host event loop (e.g. via `EventLoopProxy`).
pub type JobWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Kind of background job; at most one of each kind runs at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobKind {
    Ams,
    Lvs,
    Adjoint,
}

impl JobKind {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ams => "rusteda-ams",
            Self::Lvs => "LVS",
            Self::Adjoint => "Adjoint",
        }
    }
}

/// Completed background job payload, consumed on the UI thread.
#[derive(Debug)]
pub enum JobOutcome {
    Ams {
        path: PathBuf,
        revision: String,
        result: Result<Box<rustschem_sim::SimDataset>, String>,
    },
    Lvs {
        layout: PathBuf,
        result: Result<Box<LvsRunReport>, String>,
    },
    Adjoint {
        target: String,
        /// Root sheet revision the job simulated; stale results are dropped.
        revision: Option<String>,
        result: Result<Vec<DcAdjointEntry>, String>,
        elapsed_ms: u64,
    },
    /// The worker thread died (panic) before reporting.
    Lost { kind: JobKind },
}

impl JobOutcome {
    #[must_use]
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Ams { .. } => JobKind::Ams,
            Self::Lvs { .. } => JobKind::Lvs,
            Self::Adjoint { .. } => JobKind::Adjoint,
            Self::Lost { kind } => *kind,
        }
    }
}

struct RunningJob {
    rx: mpsc::Receiver<JobOutcome>,
    started: Instant,
}

/// Registry of in-flight background jobs.
#[derive(Default)]
pub struct BackgroundJobs {
    running: BTreeMap<JobKind, RunningJob>,
}

impl fmt::Debug for BackgroundJobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundJobs")
            .field("running", &self.running.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl BackgroundJobs {
    #[must_use]
    pub fn is_running(&self, kind: JobKind) -> bool {
        self.running.contains_key(&kind)
    }

    #[must_use]
    pub fn any_running(&self) -> bool {
        !self.running.is_empty()
    }

    /// Seconds since `kind` started, if it is running.
    #[must_use]
    pub fn elapsed(&self, kind: JobKind) -> Option<Duration> {
        self.running.get(&kind).map(|job| job.started.elapsed())
    }

    /// Start `work` on a worker thread. Refuses a second job of the same kind.
    pub fn spawn(
        &mut self,
        kind: JobKind,
        wake: Option<JobWakeFn>,
        work: impl FnOnce() -> JobOutcome + Send + 'static,
    ) -> Result<(), String> {
        if self.is_running(kind) {
            return Err(format!("{} is already running", kind.label()));
        }
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name(format!("rustschem-{}", kind.label().to_ascii_lowercase()))
            .spawn(move || {
                let outcome = work();
                if tx.send(outcome).is_ok()
                    && let Some(wake) = wake
                {
                    wake();
                }
            })
            .map_err(|e| format!("could not start {} worker: {e}", kind.label()))?;
        self.running.insert(
            kind,
            RunningJob {
                rx,
                started: Instant::now(),
            },
        );
        Ok(())
    }

    /// Drain every finished job without blocking.
    pub fn poll(&mut self) -> Vec<JobOutcome> {
        let mut done = Vec::new();
        self.running.retain(|&kind, job| match job.rx.try_recv() {
            Ok(outcome) => {
                done.push(outcome);
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => {
                done.push(JobOutcome::Lost { kind });
                false
            }
        });
        done
    }

    /// Block until `kind` finishes or `timeout` elapses (headless tests/CLI).
    pub fn wait(&mut self, kind: JobKind, timeout: Duration) -> Option<JobOutcome> {
        let job = self.running.get(&kind)?;
        let outcome = match job.rx.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
            Err(mpsc::RecvTimeoutError::Disconnected) => JobOutcome::Lost { kind },
        };
        self.running.remove(&kind);
        Some(outcome)
    }
}
