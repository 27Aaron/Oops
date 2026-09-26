use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::tools::bash::kill_process_tree;

const MAX_CONCURRENT_BG_TASKS: usize = 8;
const MAX_BG_RING_BYTES: usize = 64 * 1024;
const COMPLETION_TAIL_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BgTaskOp {
    List,
    Status(String),
    Output(String),
    Kill(String),
}

#[derive(Debug, Clone)]
pub(crate) struct BgTaskDone {
    pub(crate) task_id: String,
    pub(crate) command: String,
    pub(crate) ok: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) output_tail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BgTaskState {
    Running,
    Exited(Option<i32>),
    Killed,
}

impl BgTaskState {
    fn label(self) -> String {
        match self {
            Self::Running => "running".to_string(),
            Self::Exited(Some(code)) => format!("exited ({code})"),
            Self::Exited(None) => "exited (signal)".to_string(),
            Self::Killed => "killed".to_string(),
        }
    }
}

struct RingBuffer {
    buf: VecDeque<u8>,
    total_written: usize,
    read_cursor: usize,
}

impl RingBuffer {
    fn new() -> Self {
        Self {
            buf: VecDeque::new(),
            total_written: 0,
            read_cursor: 0,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= MAX_BG_RING_BYTES {
            self.buf.clear();
            self.buf.extend(&bytes[bytes.len() - MAX_BG_RING_BYTES..]);
        } else {
            let overflow = self
                .buf
                .len()
                .saturating_add(bytes.len())
                .saturating_sub(MAX_BG_RING_BYTES);
            if overflow > 0 {
                self.buf.drain(..overflow);
            }
            self.buf.extend(bytes);
        }
        self.total_written = self.total_written.saturating_add(bytes.len());
    }

    /// Reads newly arrived bytes since the previous read call.
    /// Returns `(text, dropped_bytes_before_window)`.
    fn read_incremental(&mut self) -> (String, usize) {
        let oldest_available = self.total_written.saturating_sub(self.buf.len());
        let dropped = oldest_available.saturating_sub(self.read_cursor);
        let start_in_buf = self.read_cursor.saturating_sub(oldest_available);
        let raw: Vec<u8> = self.buf.iter().skip(start_in_buf).copied().collect();
        self.read_cursor = self.total_written;
        (String::from_utf8_lossy(&raw).into_owned(), dropped)
    }

    fn tail_string(&self, max_bytes: usize) -> String {
        let skip = self.buf.len().saturating_sub(max_bytes);
        let raw: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        String::from_utf8_lossy(&raw).into_owned()
    }
}

struct BgTaskEntry {
    command: String,
    started_at: Instant,
    cancel: CancellationToken,
    ring: Arc<Mutex<RingBuffer>>,
    state: Arc<Mutex<BgTaskState>>,
    handle: Option<JoinHandle<()>>,
}

/// Session-owned manager for asynchronous background `bash` tasks.
///
/// Enforces bounded concurrency, bounded output ring buffers, explicit cancellation,
/// and deterministic process-group cleanup on kill or session shutdown.
pub(crate) struct BackgroundTaskManager {
    parent_cancel: CancellationToken,
    done_tx: mpsc::Sender<BgTaskDone>,
    next_id: u64,
    tasks: BTreeMap<String, BgTaskEntry>,
}

impl BackgroundTaskManager {
    #[must_use]
    pub(crate) fn new(parent_cancel: CancellationToken, done_tx: mpsc::Sender<BgTaskDone>) -> Self {
        Self {
            parent_cancel,
            done_tx,
            next_id: 1,
            tasks: BTreeMap::new(),
        }
    }

    pub(crate) fn spawn_with_sandbox(
        &mut self,
        workspace_root: PathBuf,
        writable_dirs: &[PathBuf],
        sandbox: &oops_proto::SandboxConfig,
        unsandboxed: bool,
        command: String,
    ) -> Result<String, String> {
        let running_count = self
            .tasks
            .values()
            .filter(|t| *t.state.lock().expect("lock state") == BgTaskState::Running)
            .count();
        if running_count >= MAX_CONCURRENT_BG_TASKS {
            return Err(format!(
                "background task limit reached (max {MAX_CONCURRENT_BG_TASKS} concurrent tasks); kill or wait for an existing task"
            ));
        }

        let mut cmd = crate::sandbox::build_bash_with_sandbox(
            &workspace_root,
            writable_dirs,
            sandbox,
            unsandboxed,
            &command,
        )?;
        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn background bash command: {err}"))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let task_id = format!("bg-{}", self.next_id);
        self.next_id += 1;

        let cancel = self.parent_cancel.child_token();
        let task_cancel = cancel.clone();
        let session_cancel = self.parent_cancel.clone();
        let ring = Arc::new(Mutex::new(RingBuffer::new()));
        let state = Arc::new(Mutex::new(BgTaskState::Running));

        let ring_clone = Arc::clone(&ring);
        let state_clone = Arc::clone(&state);
        let done_tx = self.done_tx.clone();
        let tid_clone = task_id.clone();
        let cmd_clone = command.clone();

        let handle = tokio::spawn(async move {
            let stdout_ring = Arc::clone(&ring_clone);
            let stderr_ring = Arc::clone(&ring_clone);

            let stdout_task = stdout.map(|s| tokio::spawn(pump_stream_to_ring(s, stdout_ring)));
            let stderr_task = stderr.map(|s| tokio::spawn(pump_stream_to_ring(s, stderr_ring)));

            let final_state = tokio::select! {
                () = task_cancel.cancelled() => {
                    kill_process_tree(pid);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    BgTaskState::Killed
                }
                wait_res = child.wait() => {
                    match wait_res {
                        Ok(status) => BgTaskState::Exited(status.code()),
                        Err(_) => BgTaskState::Exited(None),
                    }
                }
            };

            let killed = final_state == BgTaskState::Killed;
            tokio::join!(
                finish_pump_task(stdout_task, killed),
                finish_pump_task(stderr_task, killed),
            );

            {
                let mut guard = state_clone.lock().expect("lock state");
                *guard = final_state;
            }
            let output_tail = ring_clone
                .lock()
                .expect("lock ring")
                .tail_string(COMPLETION_TAIL_BYTES);
            let (ok, exit_code) = match final_state {
                BgTaskState::Exited(Some(0)) => (true, Some(0)),
                BgTaskState::Exited(code) => (false, code),
                BgTaskState::Killed | BgTaskState::Running => (false, None),
            };
            tokio::select! {
                () = task_cancel.cancelled() => {}
                () = session_cancel.cancelled() => {}
                _ = done_tx.send(BgTaskDone {
                    task_id: tid_clone,
                    command: cmd_clone,
                    ok,
                    exit_code,
                    output_tail,
                }) => {}
            }
        });

        self.tasks.insert(
            task_id.clone(),
            BgTaskEntry {
                command,
                started_at: Instant::now(),
                cancel,
                ring,
                state,
                handle: Some(handle),
            },
        );

        Ok(task_id)
    }

    pub(crate) async fn execute_op(&mut self, op: BgTaskOp) -> Result<String, String> {
        match op {
            BgTaskOp::List => Ok(self.list()),
            BgTaskOp::Status(id) => self.status(&id),
            BgTaskOp::Output(id) => self.read_output(&id),
            BgTaskOp::Kill(id) => self.kill(&id).await,
        }
    }

    #[must_use]
    pub(crate) fn list(&self) -> String {
        if self.tasks.is_empty() {
            return "No background bash tasks in this session.".to_string();
        }
        let mut lines = vec!["Background tasks:".to_string()];
        for (id, entry) in &self.tasks {
            let state = entry.state.lock().expect("lock state").label();
            let elapsed_ms = entry.started_at.elapsed().as_millis();
            lines.push(format!(
                "  {id} [{state}] ({elapsed_ms}ms) — {}",
                entry.command
            ));
        }
        lines.join("\n")
    }

    pub(crate) fn status(&self, task_id: &str) -> Result<String, String> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| format!("unknown background task `{task_id}`"))?;
        let state = entry.state.lock().expect("lock state").label();
        let elapsed_ms = entry.started_at.elapsed().as_millis();
        Ok(format!(
            "task_id: {task_id}\nstatus: {state}\nelapsed_ms: {elapsed_ms}\ncommand: {}",
            entry.command
        ))
    }

    pub(crate) fn read_output(&self, task_id: &str) -> Result<String, String> {
        let entry = self
            .tasks
            .get(task_id)
            .ok_or_else(|| format!("unknown background task `{task_id}`"))?;
        let state = entry.state.lock().expect("lock state").label();
        let (chunk, dropped) = entry.ring.lock().expect("lock ring").read_incremental();
        let mut out = format!("task_id: {task_id}\nstatus: {state}\n");
        if dropped > 0 {
            out.push_str(&format!("[ring buffer dropped {dropped} earlier bytes]\n"));
        }
        if chunk.is_empty() {
            out.push_str("(no new output since last read)");
        } else {
            out.push_str(&chunk);
        }
        Ok(out)
    }

    pub(crate) async fn kill(&mut self, task_id: &str) -> Result<String, String> {
        let entry = self
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| format!("unknown background task `{task_id}`"))?;
        entry.cancel.cancel();
        if let Some(handle) = entry.handle.take() {
            let _ = handle.await;
        }
        let state = entry.state.lock().expect("lock state").label();
        Ok(format!(
            "terminated background task `{task_id}` (status: {state})"
        ))
    }

    /// Cancels and reaps every running background process group before session shutdown completes.
    pub(crate) async fn shutdown_all(&mut self) {
        for entry in self.tasks.values() {
            entry.cancel.cancel();
        }
        for entry in self.tasks.values_mut() {
            if let Some(handle) = entry.handle.take() {
                let _ = handle.await;
            }
        }
    }
}

async fn finish_pump_task(task: Option<JoinHandle<()>>, killed: bool) {
    let Some(mut handle) = task else {
        return;
    };
    if killed {
        handle.abort();
        let _ = handle.await;
        return;
    }
    tokio::select! {
        _ = &mut handle => {}
        () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
            handle.abort();
            let _ = handle.await;
        }
    }
}

async fn pump_stream_to_ring<R: AsyncRead + Unpin>(mut reader: R, ring: Arc<Mutex<RingBuffer>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                ring.lock().expect("lock ring").push_bytes(&chunk[..n]);
            }
        }
    }
}
