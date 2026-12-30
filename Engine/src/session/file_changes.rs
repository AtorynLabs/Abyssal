//! Counts are content, not a timestamp or an arithmetic stamp. One publisher
//! serialises settled writes, external refreshes and restore results through Bus.
use super::{Runtime, SessionState};
use crate::{checkpoint::FileChange, error::Result, panic, proto::Event};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};

pub struct Publisher {
    shown: Mutex<Vec<FileChange>>,
    writing: Mutex<()>,
    last_error: Mutex<Option<String>>,
    watcher: Mutex<Option<Watcher>>,
}

struct Watcher {
    stop: std::sync::mpsc::Sender<()>,
    stopping: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Default for Publisher {
    fn default() -> Self {
        Self {
            shown: Mutex::new(Vec::new()),
            writing: Mutex::new(()),
            last_error: Mutex::new(None),
            watcher: Mutex::new(None),
        }
    }
}

impl Publisher {
    pub fn write(&self) -> std::sync::MutexGuard<'_, ()> {
        panic::lock(&self.writing)
    }

    pub fn refresh(&self, rt: &Runtime, st: &SessionState) -> Result<Vec<FileChange>> {
        let _writes = self.write();
        self.refresh_locked(rt, st, false, true)
    }

    pub fn force_refresh(&self, rt: &Runtime, st: &SessionState) -> Result<Vec<FileChange>> {
        let _writes = self.write();
        self.refresh_locked(rt, st, true, true)
    }

    fn refresh_locked(
        &self,
        rt: &Runtime,
        st: &SessionState,
        force: bool,
        bypass_stat_cache: bool,
    ) -> Result<Vec<FileChange>> {
        // Keep this hold through publication: an older tally can never arrive
        // after a newer restore, regardless of which thread started first.
        let mut shown = panic::lock(&self.shown);
        let changes = if bypass_stat_cache {
            st.checkpoints.session_changes_fresh(st.id, &st.jail())?
        } else {
            st.checkpoints.session_changes(st.id, &st.jail())?
        };
        if force || *shown != changes {
            let _ = rt.events.send(Event::FileChanges {
                session: st.id,
                changes: changes.clone(),
            });
            *shown = changes.clone();
        }
        *panic::lock(&self.last_error) = None;
        Ok(changes)
    }

    fn failed(&self, rt: &Runtime, st: &SessionState, error: crate::Error) {
        let reason = error.to_string();
        let mut last = panic::lock(&self.last_error);
        if last.as_ref() != Some(&reason) {
            super::log::warn(
                rt,
                st.id,
                "checkpoint",
                error.code(),
                format!("Could not tally session file changes: {reason}"),
            );
            *last = Some(reason);
        }
    }

    pub fn settled(&self, rt: &Runtime, st: &SessionState) {
        if let Err(error) = self.refresh(rt, st) {
            self.failed(rt, st, error);
        }
    }

    pub fn watch(&self, rt: &Runtime, state: &Arc<SessionState>) {
        let mut watcher = panic::lock(&self.watcher);
        if watcher.is_some() {
            return;
        }
        let (stop, receiver) = std::sync::mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopping);
        let weak: Weak<SessionState> = Arc::downgrade(state);
        let rt = rt.clone();
        let thread = std::thread::spawn(move || {
            // Content checks are portable and bounded to the session ledger;
            // no platform watcher or project-wide file inventory is assumed.
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                receiver.recv_timeout(rt.limits.config.duration("checkpoint.refresh_interval"))
            {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let Some(st) = weak.upgrade() else {
                    break;
                };
                // A read never opens a busy period, clears cancel, or resumes tasks.
                // Known writes hold this barrier; external changes are sampled boundedly.
                if let Ok(_writes) = st.files.writing.try_lock() {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Err(error) = st.files.refresh_locked(&rt, &st, false, false) {
                        st.files.failed(&rt, &st, error);
                    }
                };
            }
        });
        *watcher = Some(Watcher {
            stop,
            stopping,
            thread,
        });
    }

    pub fn stop(&self) {
        let watcher = panic::lock(&self.watcher).take();
        if let Some(watcher) = watcher {
            watcher.stopping.store(true, Ordering::Relaxed);
            let _ = watcher.stop.send(());
            if watcher.thread.thread().id() != std::thread::current().id() {
                let _ = watcher.thread.join();
            }
        }
    }

    /// Signal the read-only watcher to exit without blocking CLI shutdown on
    /// an in-flight checkpoint scan.
    pub fn stop_now(&self) {
        let watcher = panic::lock(&self.watcher).take();
        if let Some(watcher) = watcher {
            watcher.stopping.store(true, Ordering::Relaxed);
            let _ = watcher.stop.send(());
            drop(watcher.thread);
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop();
    }
}
