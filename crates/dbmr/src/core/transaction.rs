//! Transactions with savepoint nesting and buffered change events (§26, D11).
//!
//! ```no_run
//! # async fn demo(db: std::sync::Arc<dyn dbmr::DatabaseAdapter>, users: dbmr::Model) -> dbmr::Result<()> {
//! use dbmr::{Context, Transaction, core::types::row};
//! let tx = Transaction::begin(db.as_ref()).await?;
//! let users_tx = users.with_tx(&tx);
//! users_tx.insert(row([("name", "Ann".into())]), &Context::new()).await?;
//! let inner = tx.savepoint().await?;      // SAVEPOINT sp_1
//! inner.rollback().await?;                // ROLLBACK TO sp_1, drops its buffered events
//! tx.commit().await?;                     // COMMIT, then emits buffered events
//! # Ok(()) }
//! ```

use crate::core::adapter::{DatabaseAdapter, TransactionAdapter};
use crate::core::error::{AppError, Result};
use crate::core::events::EventSink;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(crate) struct PendingEvent {
    pub sink: Arc<dyn EventSink>,
    pub table: String,
    pub operation: &'static str,
    pub data: Value,
}

pub(crate) struct TxShared {
    adapter: Arc<dyn TransactionAdapter>,
    events: Mutex<Vec<PendingEvent>>,
    /// Ids of the open savepoints, outermost first; position `i` is `sp_<i + 1>`.
    open: Mutex<Vec<u64>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl TxShared {
    pub(crate) fn push(&self, e: PendingEvent) {
        if let Ok(mut g) = self.events.lock() {
            g.push(e);
        }
    }
}

/// Handle to an open transaction (or a savepoint inside one). Dropping it without
/// `commit` rolls back once every model bound via `with_tx` is dropped too.
pub struct Transaction {
    shared: Arc<TxShared>,
    /// 0 for the transaction itself, else the savepoint's `sp_<depth>` number.
    depth: usize,
    /// Identity of this savepoint: a later one may reuse the depth, never the id.
    id: u64,
    mark: usize,
}

impl Transaction {
    /// Begin a top-level transaction.
    ///
    /// # Errors
    /// `"Active database adapter does not support transactions."` for adapters other than
    /// SQLite, PostgreSQL/CockroachDB, MySQL/MariaDB, MSSQL and Oracle, or a database error.
    pub async fn begin(db: &dyn DatabaseAdapter) -> Result<Self> {
        let adapter = db.begin_tx().await?;
        Ok(Self {
            shared: Arc::new(TxShared {
                adapter,
                events: Mutex::new(Vec::new()),
                open: Mutex::new(Vec::new()),
                next_id: std::sync::atomic::AtomicU64::new(1),
            }),
            depth: 0,
            id: 0,
            mark: 0,
        })
    }

    /// Adapter whose operations run inside this transaction.
    #[must_use]
    pub fn adapter(&self) -> Arc<dyn DatabaseAdapter> {
        self.shared.adapter.clone().as_adapter()
    }

    pub(crate) fn shared(&self) -> Arc<TxShared> {
        self.shared.clone()
    }

    fn buffered(&self) -> usize {
        self.shared.events.lock().map_or(0, |g| g.len())
    }

    fn ended(&self) -> AppError {
        AppError::Internal(format!("Savepoint sp_{} is no longer active.", self.depth))
    }

    /// Give up this handle's place among the open savepoints (and every one after it).
    fn close(&self) {
        if let Ok(mut open) = self.shared.open.lock() {
            if let Some(i) = open.iter().position(|id| *id == self.id) {
                open.truncate(i);
            }
        }
    }

    /// Whether this handle's savepoint is still open (the transaction itself always is).
    fn active(&self) -> bool {
        self.depth == 0
            || self
                .shared
                .open
                .lock()
                .is_ok_and(|open| open.contains(&self.id))
    }

    /// Open a savepoint (`SAVEPOINT sp_<n>`); it shares the event buffer. `n` counts the
    /// savepoints open on the transaction, so two taken from the same handle nest
    /// (`sp_1`, `sp_2`) instead of sharing a name. Committing or rolling back one ends
    /// every savepoint opened after it.
    ///
    /// # Errors
    /// Database error, or this handle's savepoint has already ended.
    pub async fn savepoint(&self) -> Result<Transaction> {
        if !self.active() {
            return Err(self.ended());
        }
        let id = self
            .shared
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The place is taken before the query runs, so concurrent calls get their own name.
        let depth = {
            let mut open = self
                .shared
                .open
                .lock()
                .map_err(|_| AppError::Internal("Transaction state is poisoned.".into()))?;
            open.push(id);
            open.len()
        };
        let sp = Self {
            shared: self.shared.clone(),
            depth,
            id,
            mark: self.buffered(),
        };
        if let Err(e) = self
            .shared
            .adapter
            .query(&format!("SAVEPOINT sp_{depth}"), &[])
            .await
        {
            sp.close();
            return Err(e);
        }
        Ok(sp)
    }

    /// Commit. Top level: `COMMIT`, then emit every buffered event. Savepoint: `RELEASE`.
    ///
    /// # Errors
    /// Database error (buffered events are then discarded).
    pub async fn commit(self) -> Result<()> {
        if self.depth > 0 {
            if !self.active() {
                return Err(self.ended());
            }
            self.shared
                .adapter
                .query(&format!("RELEASE SAVEPOINT sp_{}", self.depth), &[])
                .await?;
            self.close();
            return Ok(());
        }
        let res = self.shared.adapter.commit().await;
        let events: Vec<PendingEvent> = self
            .shared
            .events
            .lock()
            .map(|mut g| g.drain(..).collect())
            .unwrap_or_default();
        res?;
        for e in events {
            spawn_emit(e);
        }
        Ok(())
    }

    /// Roll back. Top level: `ROLLBACK`; savepoint: `ROLLBACK TO`. Events buffered since
    /// this level began are discarded.
    ///
    /// # Errors
    /// Database error.
    pub async fn rollback(self) -> Result<()> {
        if !self.active() {
            return Err(self.ended());
        }
        if let Ok(mut g) = self.shared.events.lock() {
            g.truncate(self.mark);
        }
        if self.depth > 0 {
            self.shared
                .adapter
                .query(&format!("ROLLBACK TO SAVEPOINT sp_{}", self.depth), &[])
                .await?;
            self.close();
            return Ok(());
        }
        self.shared.adapter.rollback().await
    }
}

pub(crate) fn spawn_emit(e: PendingEvent) {
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(async move { e.sink.emit(&e.table, e.operation, e.data).await });
    } else {
        tracing::warn!(
            "[db-model-router] no Tokio runtime; event for {} dropped",
            e.table
        );
    }
}
