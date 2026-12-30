//! A transaction goes on when the connection that brought it ends: the same
//! request sent again joins it instead of starting over.
use layrs_sync::v3::{PrincipalId, SyncTransactionRequest, TransactionReference};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::watch;

use super::state::{AuthenticatedPrincipal, StoredTransactionReceipt, V3Facade, V3ServiceError};

/// Nothing else bounds the work of clients that hang up.
const MAX_RUNNING: usize = 64;

/// So that one principal leaves room to the others.
const MAX_RUNNING_PER_PRINCIPAL: usize = 16;

pub type TransactionOutcome = Result<StoredTransactionReceipt, V3ServiceError>;
type Key = (PrincipalId, TransactionReference);

#[derive(Clone, Default)]
pub struct RunningTransactions(Arc<Mutex<BTreeMap<Key, RunningTransaction>>>);

impl RunningTransactions {
    /// Starts a transaction, or joins the same one when it runs already.
    pub fn start(
        &self,
        facade: Arc<dyn V3Facade>,
        principal: AuthenticatedPrincipal,
        request: SyncTransactionRequest,
    ) -> Result<RunningTransaction, V3ServiceError> {
        let key = (principal.principal_id.clone(), (&request).into());
        let mut running = self.lock();
        if let Some(transaction) = running.get(&key) {
            return Ok(transaction.clone());
        }
        let own = running.keys().filter(|(owner, _)| *owner == key.0).count();
        if running.len() >= MAX_RUNNING || own >= MAX_RUNNING_PER_PRINCIPAL {
            return Err(V3ServiceError::Unavailable);
        }
        let (sender, receiver) = watch::channel(None);
        let transaction = RunningTransaction(receiver);
        running.insert(key.clone(), transaction.clone());
        let entry = Entry {
            transactions: self.clone(),
            key,
        };
        tokio::spawn(async move {
            let outcome = facade.transact(&principal, request).await;
            drop(entry);
            sender.send_replace(Some(outcome));
        });
        Ok(transaction)
    }

    pub fn find(
        &self,
        principal: &AuthenticatedPrincipal,
        transaction: &TransactionReference,
    ) -> Option<RunningTransaction> {
        let key = (principal.principal_id.clone(), transaction.clone());
        self.lock().get(&key).cloned()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<Key, RunningTransaction>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Leaves the list when its transaction ends, even by a panic.
struct Entry {
    transactions: RunningTransactions,
    key: Key,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.transactions.lock().remove(&self.key);
    }
}

#[derive(Clone)]
pub struct RunningTransaction(watch::Receiver<Option<TransactionOutcome>>);

impl RunningTransaction {
    /// How the transaction ended, or `None` when it still runs after `wait`.
    pub async fn outcome(mut self, wait: Option<Duration>) -> Option<TransactionOutcome> {
        let ended = async {
            match self.0.wait_for(Option::is_some).await {
                Ok(outcome) => outcome.clone().expect("an ended transaction"),
                Err(_) => Err(V3ServiceError::Internal),
            }
        };
        match wait {
            Some(wait) => tokio::time::timeout(wait, ended).await.ok(),
            None => Some(ended.await),
        }
    }
}
