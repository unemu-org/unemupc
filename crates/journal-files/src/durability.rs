// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host-only coalesced durability; persistent-media.md § Background durability.
//! Appends may extend the file during a sync, but only the requested complete
//! prefix is confirmed. Destructive operations must drain the worker first.

use journal::{DeferredSync, SinkFailure};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// Host durability operation that never changes journal bytes.
/// After a drained replacement it must sync the new authoritative file.
pub(crate) trait SyncHandle: Send + 'static {
    fn sync(&mut self) -> io::Result<()>;
}

/// The current inode's cloned descriptor, replaced only at drained publication.
#[derive(Clone, Default)]
pub(crate) struct SyncTarget(Arc<Mutex<Option<Arc<std::fs::File>>>>);
impl SyncTarget {
    pub(crate) fn file(&self) -> io::Result<Arc<std::fs::File>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| io::Error::other("journal has no sync descriptor"))
    }

    pub(crate) fn install(&self, file: std::fs::File) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(file));
    }
}
impl SyncHandle for SyncTarget {
    fn sync(&mut self) -> io::Result<()> {
        let file = self.file()?;
        crate::journal_file::platform_sync(&file)
    }
}

#[derive(Debug, Default)]
struct State {
    pending: Option<u64>,
    running: bool,
    stopping: bool,
    confirmed: u64,
    failure: Option<SinkFailure>,
    #[cfg(test)]
    observer: Option<std::sync::mpsc::Sender<&'static str>>,
}

#[derive(Debug, Default)]
pub(crate) struct Progress {
    state: Mutex<State>,
    changed: Condvar,
}

impl Progress {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn observe_wait(&self, observer: std::sync::mpsc::Sender<&'static str>) {
        self.lock().observer = Some(observer);
    }

    #[cfg(test)]
    pub(crate) fn await_failure(&self) {
        let mut state = self.lock();
        while state.failure.is_none() {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn snapshot(&self) -> (u64, Option<SinkFailure>) {
        let state = self.lock();
        (state.confirmed, state.failure.clone())
    }
}

pub(crate) struct BackgroundSync {
    progress: Arc<Progress>,
    worker: Option<JoinHandle<()>>,
}

impl BackgroundSync {
    pub(crate) fn start(mut handle: Box<dyn SyncHandle>, confirmed: u64) -> io::Result<Self> {
        let progress = Arc::new(Progress::default());
        progress.lock().confirmed = confirmed;
        let shared = progress.clone();
        let worker = thread::Builder::new()
            .name("journal-sync".into())
            .spawn(move || loop {
                let mut state = shared.lock();
                while state.pending.is_none() && !state.stopping {
                    state = shared
                        .changed
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                let Some(sequence) = state.pending.take() else {
                    return;
                };
                state.running = true;
                drop(state);
                // A faulty host adapter must not leave barriers waiting forever.
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle.sync()))
                        .unwrap_or_else(|_| Err(io::Error::other("journal sync worker panicked")));
                let mut state = shared.lock();
                state.running = false;
                match result {
                    Ok(()) => state.confirmed = sequence,
                    Err(error) => {
                        state.failure = Some(SinkFailure {
                            operation: "command/end sync",
                            message: error.to_string(),
                            last_confirmed_sequence: state.confirmed,
                        });
                        state.pending = None;
                        state.stopping = true;
                    }
                }
                shared.changed.notify_all();
            })?;
        Ok(Self {
            progress,
            worker: Some(worker),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }
}

#[derive(Debug)]
struct ProgressView(Arc<Progress>);
impl journal::SyncProgress for ProgressView {
    fn snapshot(&self) -> (u64, Option<SinkFailure>) {
        self.0.snapshot()
    }
}

impl journal::DeferredSync for BackgroundSync {
    fn progress(&self) -> std::rc::Rc<dyn journal::SyncProgress> {
        std::rc::Rc::new(ProgressView(self.progress.clone()))
    }
    fn request(&self, sequence: u64) {
        let mut state = self.progress.lock();
        if state.failure.is_none() {
            state.pending = Some(sequence);
            self.progress.changed.notify_one();
        }
    }

    fn drain(&self) {
        let mut state = self.progress.lock();
        while state.running || state.pending.is_some() {
            #[cfg(test)]
            if let Some(observer) = &state.observer {
                let _ = observer.send("wait");
            }
            state = self
                .progress
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn reset(&self, confirmed: u64) {
        self.drain();
        self.progress.lock().confirmed = confirmed;
    }
}

impl Drop for BackgroundSync {
    fn drop(&mut self) {
        self.drain();
        self.progress.lock().stopping = true;
        self.progress.changed.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
