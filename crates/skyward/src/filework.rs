//! Copying, moving, deleting and relabeling on a thread of its own, telling
//! the screen how far it has come.

use crate::relabel;
use anyhow::Result;
use skyward_files::{Cancelled, Clash, Ownership, Progress, Relabeling};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most often how far the work has come is told.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

pub enum Task {
    Copy { from: Vec<PathBuf>, into: PathBuf, clash: Clash, ownership: Ownership },
    Move { from: Vec<PathBuf>, into: PathBuf, clash: Clash, ownership: Ownership },
    Delete { paths: Vec<PathBuf> },
    /// Give the data partition's files the labels the rules in `rules`
    /// give them.
    Relabel { rules: Vec<PathBuf> },
}

#[derive(Clone)]
pub enum End {
    Done,
    /// Stopped as asked.
    Stopped,
    Failed(String),
}

#[derive(Clone)]
pub enum Event {
    Progress(Progress),
    Relabeling(Relabeling),
    Ended(End),
}

pub struct Worker {
    cancel: Arc<AtomicBool>,
    /// The screen lets it go once the work has ended.
    worker: skyward_sys::worker::Worker<Event>,
}

impl Worker {
    pub fn start(task: Task) -> Result<Worker> {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = skyward_sys::worker::Worker::start("files", move |tell| {
            let mut told = Instant::now() - PROGRESS_EVERY;
            let mut last = None;
            let mut report = |event: Event| {
                if told.elapsed() >= PROGRESS_EVERY {
                    told = Instant::now();
                    tell.tell(event.clone());
                }
                last = Some(event);
            };
            let mut progress = |p: Progress| report(Event::Progress(p));
            let ended = match task {
                Task::Copy { from, into, clash, ownership } => skyward_files::copy(&from, &into, clash, ownership, &stop, &mut progress),
                Task::Move { from, into, clash, ownership } => {
                    skyward_files::move_into(&from, &into, clash, ownership, &stop, &mut progress)
                }
                Task::Delete { paths } => delete_or_hide(&paths, &stop, &mut progress),
                Task::Relabel { rules } => relabel::run(&rules, &stop, &mut |r| report(Event::Relabeling(r))),
            };
            // Work that stops or fails shows how far it came in the end.
            if let Some(event) = last {
                tell.tell(event);
            }
            tell.tell(Event::Ended(match ended {
                Ok(()) => End::Done,
                Err(e) if e.is::<Cancelled>() => End::Stopped,
                Err(e) => End::Failed(format!("{e:#}")),
            }));
        })?;
        Ok(Worker { cancel, worker })
    }

    /// Readable while events wait.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// The events since the last call.
    pub fn events(&self) -> Vec<Event> {
        self.worker.events()
    }

    /// Ask the work to stop; it does between two chunks of a file.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Stock system folders are read-only EROFS images. They cannot be written
/// here, so hide the entry with the small root module instead; entries on
/// writable filesystems still go through the ordinary recursive delete.
fn delete_or_hide(paths: &[PathBuf], stop: &AtomicBool, progress: &mut dyn FnMut(Progress)) -> Result<()> {
    let mut writable = Vec::new();
    let mut hidden = 0u64;
    let total_given = paths.len() as u64;
    for path in paths {
        if crate::guard::readonly(path) {
            if stop.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            // Emit one step per protected entry; a writable remainder, if
            // any, reports its own measured totals below.
            progress(Progress { finished: hidden, total_entries: total_given, ..Progress::default() });
            crate::guard::hide(path)?;
            hidden += 1;
            progress(Progress { finished: hidden, total_entries: total_given, ..Progress::default() });
        } else {
            writable.push(path.clone());
        }
    }
    if writable.is_empty() {
        return Ok(());
    }
    if hidden == 0 {
        return skyward_files::delete(&writable, stop, progress);
    }
    let mut add_hidden = |p: Progress| {
        progress(Progress {
            finished: p.finished + hidden,
            total_entries: p.total_entries + hidden,
            ..p
        });
    };
    skyward_files::delete(&writable, stop, &mut add_hidden)
}
