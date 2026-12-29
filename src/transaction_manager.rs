//! Tracks active transactions and chains their log records.
//!
//! Commit is durable. Rollback, recovery and isolation are not implemented.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    errors::{DbError, Result},
    wal::log_manager::LogManager,
    wal::log_record::{INVALID_LSN, LogBody, Lsn, TxnId},
};

/// The table of active transactions.
///
/// Lock order: the table, then the log.
pub struct TransactionManager {
    pub transactions: Mutex<HashMap<TxnId, Transaction>>,
    next_txn_id: AtomicU64,
    log_manager: Arc<LogManager>,
}

/// State of one active transaction.
pub struct Transaction {
    id: TxnId,
    /// Head of this transaction's chain of log records.
    last_lsn: Lsn,
}

impl TransactionManager {
    /// Creates a manager whose IDs continue after those already in the log.
    pub fn new(log_manager: Arc<LogManager>) -> Self {
        Self {
            transactions: Mutex::new(HashMap::new()),
            next_txn_id: AtomicU64::new(log_manager.first_txn_id()),
            log_manager,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TxnId, Transaction>> {
        self.transactions
            .lock()
            .expect("transaction table poisoned")
    }

    /// Starts a transaction and logs `Begin`.
    pub fn begin_transaction(&self) -> Result<TxnId> {
        // 1. Lock the table and take an ID.
        let mut transactions = self.lock();

        let id = self.next_txn_id.fetch_add(1, Ordering::Relaxed);

        // 2. Log Begin.
        let lsn = self.log_manager.append(id, INVALID_LSN, LogBody::Begin)?;

        // 3. Register the transaction.
        transactions.insert(id, Transaction { id, last_lsn: lsn });

        Ok(id)
    }

    /// Logs `body` as the transaction's next record.
    ///
    /// # Errors
    ///
    /// `TransactionNotFound` if `id` is not active, or a log error.
    pub fn update_transaction(&self, id: TxnId, body: LogBody) -> Result<Lsn> {
        // 1. Find the transaction.
        let mut transactions = self.lock();

        let txn = transactions
            .get_mut(&id)
            .ok_or(DbError::TransactionNotFound)?;

        // 2. Append, linked to its last record.
        let lsn = self.log_manager.append(id, txn.last_lsn, body)?;

        // 3. Advance the chain.
        txn.last_lsn = lsn;

        Ok(lsn)
    }

    /// Logs `Commit` and waits until it is durable.
    ///
    /// # Errors
    ///
    /// `TransactionNotFound`, or a log error. If the flush fails, whether the
    /// commit survived is unknown.
    pub fn commit_transaction(&self, id: TxnId) -> Result<Lsn> {
        // 1. Remove the entry first, so only one caller can commit it.
        let txn = self
            .lock()
            .remove(&id)
            .ok_or(DbError::TransactionNotFound)?;

        // 2. Append the commit record. The table is already unlocked.
        let lsn = self.log_manager.append(id, txn.last_lsn, LogBody::Commit)?;

        // 3. Wait until it is durable.
        self.flush_wal_up_to(lsn)?;

        Ok(lsn)
    }

    /// Makes the log durable up to `lsn`.
    pub fn flush_wal_up_to(&self, lsn: Lsn) -> Result<()> {
        self.log_manager.flush_up_to(lsn)
    }
}
