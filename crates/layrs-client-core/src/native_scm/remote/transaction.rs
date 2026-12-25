//! Sends one transaction and waits for its receipt, however long the server
//! works on it.
use super::*;
use reqwest::StatusCode;

/// How soon the server is asked to say that it still works: a cancel is seen
/// between two answers, and a proxy never finds the connection silent.
const ANSWER_SECONDS: u64 = 10;
/// For a server that does not know the question, and only sends the receipt.
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(120);
/// The slowest link on which a request is still expected to arrive.
const BYTES_PER_SECOND: u64 = 16 * 1024;

impl NativeRemote {
    /// The caller keeps the request until this returns the receipt: sent
    /// again, it finds the running or finished transaction.
    pub(in crate::native_scm) fn transact(
        &self,
        request: &SyncTransactionRequest,
    ) -> RemoteResult<SyncTransactionReceipt> {
        let path = format!("v3/spaces/{}/transactions", request.space_id);
        let body = serde_json::to_vec(request)?;
        let reference = serde_json::to_vec(&TransactionReference::from(request))?;
        let mut response = self.ask(&path, &body)?;
        while response.status() == StatusCode::ACCEPTED {
            if self.transfer.as_ref().is_some_and(|t| t.is_abandoned()) {
                return Err(NativeRemoteError::PublicationPending);
            }
            response = self.ask(&format!("{path}/receipt"), &reference)?;
            if response.status() == StatusCode::NOT_FOUND {
                // The server that worked on it stopped, or another one answers.
                response = self.ask(&path, &body)?;
            }
        }
        let receipt: SyncTransactionReceipt = json(response)?;
        receipt
            .validate_v3()
            .map_err(|_| NativeRemoteError::Invalid("invalid transaction receipt"))?;
        if receipt.space_id != request.space_id
            || receipt.client_id != request.client_id
            || receipt.request_digest != request.request_digest
            || receipt.idempotency_key != request.idempotency_key
        {
            return Err(NativeRemoteError::Invalid(
                "transaction receipt binding mismatch",
            ));
        }
        Ok(receipt)
    }

    fn ask(&self, path: &str, body: &[u8]) -> RemoteResult<Response> {
        let sending = Duration::from_secs(body.len() as u64 / BYTES_PER_SECOND);
        Ok(self
            .http
            .post(self.url(path)?)
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .header("prefer", format!("wait={ANSWER_SECONDS}"))
            .body(body.to_vec())
            .timeout(RECEIPT_TIMEOUT + sending)
            .send()?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_server::*;
    use super::*;
    use std::sync::mpsc;

    fn request() -> SyncTransactionRequest {
        const EXAMPLE: &str =
            include_str!("../../../../../docs/contracts/sync-v3/examples/transaction.json");
        let mut request: SyncTransactionRequest = serde_json::from_str(EXAMPLE).unwrap();
        request.request_digest = request.computed_request_digest().unwrap();
        request
    }
    fn receipt(request: &SyncTransactionRequest) -> Vec<u8> {
        const EXAMPLE: &str =
            include_str!("../../../../../docs/contracts/sync-v3/examples/receipt.json");
        let mut receipt: SyncTransactionReceipt = serde_json::from_str(EXAMPLE).unwrap();
        receipt.space_id = request.space_id.clone();
        receipt.client_id = request.client_id.clone();
        receipt.idempotency_key = request.idempotency_key.clone();
        receipt.request_digest = request.request_digest.clone();
        serde_json::to_vec(&receipt).unwrap()
    }
    fn running() -> Answer {
        ("202 Accepted", String::new(), b"{}".to_vec())
    }

    #[test]
    fn a_running_transaction_is_asked_about_and_only_sent_again_when_unknown() {
        let request = request();
        let (seen, asked) = mpsc::channel();
        let answers = [
            running(),
            running(),
            refused("404 Not Found", "transaction_unknown"),
            running(),
            ok(receipt(&request)),
        ];
        let mut answers = answers.into_iter();
        let service = TestServer::start(false, move |request| {
            assert!(request.header("prefer").unwrap().starts_with("wait="));
            let whole = serde_json::from_slice::<SyncTransactionRequest>(&request.body).is_ok();
            seen.send((request.path.ends_with("/receipt"), whole))
                .unwrap();
            answers.next().unwrap()
        });
        let applied = service.remote("fixture-bearer").transact(&request).unwrap();
        assert_eq!(applied.request_digest, request.request_digest);
        let sent = (false, true);
        let question = (true, false);
        let asked: Vec<_> = asked.try_iter().collect();
        assert_eq!(asked, [sent, question, question, sent, question]);
    }

    #[test]
    fn a_late_cancel_leaves_a_running_transaction_pending() {
        let control = NativeTransferControl::new();
        let user = control.clone();
        let service = TestServer::start(false, move |_| {
            assert_eq!(user.request_cancel(), NativeTransferCancelStatus::TooLate);
            running()
        });
        let mut remote = service.remote("fixture-bearer");
        remote.transfer = Some(control.clone());
        control.begin_commit().unwrap();
        assert!(matches!(
            remote.transact(&request()),
            Err(NativeRemoteError::PublicationPending)
        ));
    }
}
