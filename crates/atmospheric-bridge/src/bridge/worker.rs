//! Spawn the unchanged `atmospheric::worker` and connect it to a journal.
//!
//! This is the HTTP counterpart of the stdio binary's main loop: commands go
//! into the worker's std channel, and a dedicated pump thread moves every
//! emitted event into the [`Journal`]. When the worker thread ends (after
//! `Shutdown`, or on a startup failure) its event sender drops, the pump
//! marks the journal stopped, and the HTTP server shuts down.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use atmospheric::worker::{WorkerOptions, spawn};
use atmospheric::{Command, Event};

use crate::journal::buffer::Journal;

/// Why a command could not be queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The worker has shut down; no further commands are accepted.
    Stopped,
}

/// Correlation metadata returned when a command is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub cursor: u64,
    pub request_id: String,
}

/// A running worker plus its event journal.
#[derive(Debug)]
pub struct Bridge {
    /// `None` once `Shutdown` has been queued: dropping the sender also ends
    /// the worker's internal command thread.
    commands: Mutex<Option<Sender<Command>>>,
    journal: Arc<Journal>,
    worker: Mutex<Option<JoinHandle<()>>>,
    instance: String,
    request_counter: AtomicU64,
    active_request: Arc<Mutex<Option<String>>>,
}

impl Bridge {
    /// Spawn the worker with `options` and a journal of `capacity` events.
    pub fn start(options: WorkerOptions, capacity: usize) -> std::io::Result<Arc<Self>> {
        let (command_tx, command_rx) = channel::<Command>();
        let (event_tx, event_rx) = channel::<Event>();
        let journal = Arc::new(Journal::new(capacity));

        let pump_journal = Arc::clone(&journal);
        let active_request = Arc::new(Mutex::new(None::<String>));
        let pump_active = Arc::clone(&active_request);
        std::thread::Builder::new()
            .name("atmospheric-bridge-events".into())
            .spawn(move || {
                for event in event_rx {
                    let request_id = pump_active
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .clone();
                    pump_journal.push_with_request_id(&event, request_id);
                }
                pump_journal.stop();
            })?;
        let worker = spawn(command_rx, event_tx, options);

        Ok(Arc::new(Self {
            commands: Mutex::new(Some(command_tx)),
            journal,
            worker: Mutex::new(Some(worker)),
            instance: instance_id(),
            request_counter: AtomicU64::new(0),
            active_request,
        }))
    }

    /// The journal the HTTP handlers read.
    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// An identifier unique to this bridge process. Sequence numbers restart
    /// at 1 in every process, so a client that sees a different instance
    /// must reset its cursor to 0.
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// Whether the worker is still accepting commands.
    pub fn is_running(&self) -> bool {
        !self.journal.is_stopped() && self.lock_commands().is_some()
    }

    /// Queue one command. Returns the journal cursor taken just before it was
    /// queued and a bridge-generated request id. The request id is unique for
    /// this bridge instance and is echoed on journal entries as a best-effort
    /// correlation hint. `client_request_id` is accepted from HTTP callers and
    /// echoed back but does not change the worker wire protocol.
    pub fn send(
        &self,
        command: Command,
        client_request_id: Option<String>,
    ) -> Result<Accepted, SendError> {
        if self.journal.is_stopped() {
            return Err(SendError::Stopped);
        }
        let mut commands = self.lock_commands();
        let sender = commands.as_ref().ok_or(SendError::Stopped)?;
        let cursor = self.journal.latest();
        let request_id = self.next_request_id(client_request_id);
        *self
            .active_request
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(request_id.clone());
        let shutdown = matches!(command, Command::Shutdown);
        let send_result = sender.send(command).map_err(|_| SendError::Stopped);
        if send_result.is_err() {
            *self
                .active_request
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = None;
        }
        send_result?;
        if shutdown {
            *commands = None;
        }
        // Best-effort correlation: keep the request id active briefly so events
        // emitted by the serial worker can be tagged. Unsolicited events may
        // still be tagged during this window; clients should correlate using
        // cursor + seq and treat request_id as a hint.
        let active = Arc::clone(&self.active_request);
        let clear_id = request_id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let mut guard = active.lock().unwrap_or_else(|poison| poison.into_inner());
            if guard.as_deref() == Some(clear_id.as_str()) {
                *guard = None;
            }
        });
        Ok(Accepted { cursor, request_id })
    }

    fn next_request_id(&self, client_request_id: Option<String>) -> String {
        let n = self.request_counter.fetch_add(1, Ordering::Relaxed) + 1;
        match client_request_id {
            Some(id) if !id.trim().is_empty() => {
                format!("{}:{n}:{}", self.instance, sanitize_request_id(&id))
            }
            _ => format!("{}:{n}", self.instance),
        }
    }

    /// Ask the worker to shut down (a no-op once it has).
    pub fn shutdown(&self) {
        let _ = self.send(Command::Shutdown, Some("shutdown".into()));
    }

    /// Wait for the worker thread to finish. Call after [`Bridge::shutdown`]
    /// or once the journal is stopped.
    pub fn join(&self) {
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn lock_commands(&self) -> std::sync::MutexGuard<'_, Option<Sender<Command>>> {
        self.commands
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Process id plus start time: unique enough to tell bridge restarts apart,
/// and carries no secret.
fn instance_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{:x}-{:x}", std::process::id(), nanos)
}

fn sanitize_request_id(input: &str) -> String {
    let mut out: String = input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        .take(80)
        .collect();
    if out.is_empty() {
        out.push_str("client");
    }
    out
}
