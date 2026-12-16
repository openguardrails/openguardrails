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

use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot};

use super::model::{Log, McpToolLog};
use super::store::LogStore;

/// Writer tuning.
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Bounded queue capacity (rows waiting to be written).
    pub queue_capacity: usize,
    /// Shared serialized byte limit for pending LLM and MCP rows, including the current batch.
    pub queue_bytes: u32,
    /// Max rows per transaction.
    pub batch_size: usize,
    /// Max time a row waits in a partial batch.
    pub flush_interval: Duration,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 10_000,
            queue_bytes: 64 * 1024 * 1024,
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

#[derive(serde::Serialize, serde::Deserialize)]
enum Row {
    Log(Box<Log>),
    Mcp(Box<McpToolLog>),
}

enum Op {
    Row(Box<[u8]>, OwnedSemaphorePermit),
    Flush(oneshot::Sender<()>),
}

/// Handle to the background writer. Cheap to clone.
#[derive(Clone)]
pub struct LogWriter {
    tx: mpsc::Sender<Op>,
    bytes: Arc<Semaphore>,
    dropped: Arc<AtomicU64>,
    events: broadcast::Sender<LogEvent>,
}

impl LogWriter {
    /// Spawn the writer task on the current tokio runtime.
    pub fn spawn(store: LogStore, cfg: WriterConfig) -> Self {
        let (tx, rx) = mpsc::channel(cfg.queue_capacity.max(1));
        let (events, _) = broadcast::channel(1024);
        let dropped = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(Semaphore::new(cfg.queue_bytes as usize));
        tokio::spawn(run(store, cfg, rx, events.clone(), dropped.clone()));
        Self {
            tx,
            bytes,
            dropped,
            events,
        }
    }

    /// Queue a log row. Never blocks; drops (and counts) when the queue is full.
    pub fn enqueue(&self, log: Log) {
        self.enqueue_row(Row::Log(Box::new(log)));
    }

    pub fn enqueue_mcp(&self, log: McpToolLog) {
        self.enqueue_row(Row::Mcp(Box::new(log)));
    }

    fn enqueue_row(&self, row: Row) {
        // Reserve a slot first so a full queue never pays serialization cost.
        if let Ok(slot) = self.tx.try_reserve()
            && let Ok(data) = serde_json::to_vec(&row)
            && let Ok(size) = u32::try_from(data.len())
            && let Ok(permit) = self.bytes.clone().try_acquire_many_owned(size)
        {
            slot.send(Op::Row(data.into_boxed_slice(), permit));
        } else {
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
    let mut batch = Batch::default();
    loop {
        // Wait for the first item of a batch.
        let Some(first) = rx.recv().await else {
            break;
        };
        let mut closed = false;
        batch.push(first, &dropped);
        let deadline = tokio::time::Instant::now() + cfg.flush_interval;
        while batch.waiters.is_empty() && batch.logs.len() + batch.mcp.len() < cfg.batch_size {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(op)) => batch.push(op, &dropped),
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        // Drain whatever else is immediately available, up to the batch size.
        while batch.logs.len() + batch.mcp.len() < cfg.batch_size {
            match rx.try_recv() {
                Ok(op) => batch.push(op, &dropped),
                Err(_) => break,
            }
        }
        commit(&store, &mut batch.logs, &mut batch.mcp, &events, &dropped).await;
        batch.permits.clear();
        for w in batch.waiters.drain(..) {
            let _ = w.send(());
        }
        if closed {
            break;
        }
    }
}

#[derive(Default)]
struct Batch {
    logs: Vec<Log>,
    mcp: Vec<McpToolLog>,
    permits: Vec<OwnedSemaphorePermit>,
    waiters: Vec<oneshot::Sender<()>>,
}

impl Batch {
    fn push(&mut self, op: Op, dropped: &AtomicU64) {
        match op {
            Op::Row(bytes, permit) => {
                match serde_json::from_slice(&bytes) {
                    Ok(Row::Log(l)) => self.logs.push(*l),
                    Ok(Row::Mcp(m)) => self.mcp.push(*m),
                    Err(_) => {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                }
                self.permits.push(permit);
            }
            Op::Flush(w) => self.waiters.push(w),
        }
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

// Bifrost #11068: a handful of large rows can exhaust the byte budget.
#[tokio::test]
async fn bifrost_writer_byte_limit() {
    let w = LogWriter::spawn(
        LogStore::open_memory().await.unwrap(),
        WriterConfig {
            queue_bytes: 4096,
            ..Default::default()
        },
    );
    let row = Log {
        id: "a".into(),
        raw_request: "x".repeat(2400),
        ..Default::default()
    };
    let mcp = McpToolLog {
        id: "b".into(),
        tool_name: "y".repeat(2000),
        ..Default::default()
    };
    let mut events = w.subscribe();
    w.enqueue(row);
    w.enqueue_mcp(mcp.clone());
    assert_eq!(w.dropped(), 1);
    w.flush().await;
    assert!(matches!(events.try_recv(), Ok(LogEvent::Log(_))));
    w.enqueue_mcp(mcp);
    w.flush().await;
    assert!(matches!(events.try_recv(), Ok(LogEvent::Mcp(_))));
    assert_eq!(w.dropped(), 1);
}
