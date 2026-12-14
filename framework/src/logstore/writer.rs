//! Asynchronous batched writer (Bifrost `plugins/logging/writer.go`).
//!
//! Hooks enqueue rows into a bounded channel and return immediately; a single
//! background task drains the queue and commits rows in batches (one
//! transaction per batch). When the queue is full the row is dropped and
//! counted (`GET /api/logs/dropped`), so logging never back-pressures traffic.
//! Committed rows are published on a broadcast channel for live views.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};

use super::model::{Log, McpToolLog};
use super::store::LogStore;

/// Writer tuning.
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Bounded queue capacity (rows waiting to be written).
    pub queue_capacity: usize,
    /// Max rows per transaction.
    pub batch_size: usize,
    /// Max time a row waits in a partial batch.
    pub flush_interval: Duration,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 10_000,
            batch_size: 256,
            flush_interval: Duration::from_millis(250),
        }
    }
}

/// A committed row, published after it is durable.
#[derive(Debug, Clone)]
pub enum LogEvent {
    Log(Arc<Log>),
    Mcp(Arc<McpToolLog>),
}

enum Op {
    Log(Box<Log>),
    Mcp(Box<McpToolLog>),
    Flush(oneshot::Sender<()>),
}

/// Handle to the background writer. Cheap to clone.
#[derive(Clone)]
pub struct LogWriter {
    tx: mpsc::Sender<Op>,
    dropped: Arc<AtomicU64>,
    events: broadcast::Sender<LogEvent>,
}

impl LogWriter {
    /// Spawn the writer task on the current tokio runtime.
    pub fn spawn(store: LogStore, cfg: WriterConfig) -> Self {
        let (tx, rx) = mpsc::channel(cfg.queue_capacity.max(1));
        let (events, _) = broadcast::channel(1024);
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(run(store, cfg, rx, events.clone(), dropped.clone()));
        Self {
            tx,
            dropped,
            events,
        }
    }

    /// Queue a log row. Never blocks; drops (and counts) when the queue is full.
    pub fn enqueue(&self, log: Log) {
        if self.tx.try_send(Op::Log(Box::new(log))).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Queue an MCP tool log row.
    pub fn enqueue_mcp(&self, log: McpToolLog) {
        if self.tx.try_send(Op::Mcp(Box::new(log))).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Wait until everything queued before this call is committed.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Op::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Rows dropped because the queue was full or a write failed.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Subscribe to committed rows.
    pub fn subscribe(&self) -> broadcast::Receiver<LogEvent> {
        self.events.subscribe()
    }
}

async fn run(
    store: LogStore,
    cfg: WriterConfig,
    mut rx: mpsc::Receiver<Op>,
    events: broadcast::Sender<LogEvent>,
    dropped: Arc<AtomicU64>,
) {
    let mut logs: Vec<Log> = Vec::new();
    let mut mcp: Vec<McpToolLog> = Vec::new();
    let mut waiters: Vec<oneshot::Sender<()>> = Vec::new();
    loop {
        // Wait for the first item of a batch.
        let Some(first) = rx.recv().await else {
            break;
        };
        let mut closed = false;
        push(first, &mut logs, &mut mcp, &mut waiters);
        let deadline = tokio::time::Instant::now() + cfg.flush_interval;
        while waiters.is_empty() && logs.len() + mcp.len() < cfg.batch_size {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(op)) => push(op, &mut logs, &mut mcp, &mut waiters),
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        // Drain whatever else is immediately available, up to the batch size.
        while logs.len() + mcp.len() < cfg.batch_size {
            match rx.try_recv() {
                Ok(op) => push(op, &mut logs, &mut mcp, &mut waiters),
                Err(_) => break,
            }
        }
        commit(&store, &mut logs, &mut mcp, &events, &dropped).await;
        for w in waiters.drain(..) {
            let _ = w.send(());
        }
        if closed {
            break;
        }
    }
    commit(&store, &mut logs, &mut mcp, &events, &dropped).await;
}

fn push(
    op: Op,
    logs: &mut Vec<Log>,
    mcp: &mut Vec<McpToolLog>,
    waiters: &mut Vec<oneshot::Sender<()>>,
) {
    match op {
        Op::Log(l) => logs.push(*l),
        Op::Mcp(m) => mcp.push(*m),
        Op::Flush(w) => waiters.push(w),
    }
}

async fn commit(
    store: &LogStore,
    logs: &mut Vec<Log>,
    mcp: &mut Vec<McpToolLog>,
    events: &broadcast::Sender<LogEvent>,
    dropped: &AtomicU64,
) {
    if logs.is_empty() && mcp.is_empty() {
        return;
    }
    let mut result = store.write_batch(logs, mcp).await;
    if result.is_err() {
        // One retry covers transient SQLITE_BUSY under heavy concurrent reads.
        tokio::time::sleep(Duration::from_millis(50)).await;
        result = store.write_batch(logs, mcp).await;
    }
    match result {
        Ok(()) => {
            if events.receiver_count() > 0 {
                for l in logs.drain(..) {
                    let _ = events.send(LogEvent::Log(Arc::new(l)));
                }
                for m in mcp.drain(..) {
                    let _ = events.send(LogEvent::Mcp(Arc::new(m)));
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, rows = logs.len() + mcp.len(), "failed to write log batch");
            dropped.fetch_add((logs.len() + mcp.len()) as u64, Ordering::Relaxed);
        }
    }
    logs.clear();
    mcp.clear();
}

/// Spawn the retention cleaner: deletes rows older than `days` once at start
/// and then every `every` (Bifrost `cleaner.go`).
pub fn spawn_retention(store: LogStore, days: u32, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            let cutoff = chrono::Utc::now() - chrono::Duration::days(days as i64);
            match store.delete_older_than(cutoff).await {
                Ok(n) if n > 0 => tracing::info!(deleted = n, days, "log retention cleanup"),
                Ok(_) => {}
                Err(err) => tracing::warn!(%err, "log retention cleanup failed"),
            }
        }
    })
}
