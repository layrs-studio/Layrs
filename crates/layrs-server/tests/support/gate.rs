//! Holds one request of a client at the server while its drill acts.
use axum::{
    Router,
    extract::Request,
    http::Method,
    middleware::{self, Next},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[derive(Default)]
pub struct Gate {
    expected: Mutex<Option<(Method, &'static str)>>,
    hit: AtomicBool,
    /// One per held request, so that a cancelled one leaves nothing behind.
    release: Mutex<Arc<Notify>>,
}

impl Gate {
    /// Holds the next request with this method and end of path.
    pub fn arm(&self, method: Method, path: &'static str) {
        self.reset();
        *self.expected.lock().unwrap() = Some((method, path));
    }

    /// Forgets the previous request, so that `wait` expects a new one.
    pub fn reset(&self) {
        *self.release.lock().unwrap() = Arc::default();
        self.hit.store(false, Ordering::Release);
    }

    fn expects(&self, request: &Request) -> bool {
        let path = request.uri().path();
        let mut expected = self.expected.lock().unwrap();
        expected
            .take_if(|(method, end)| request.method() == *method && path.ends_with(*end))
            .is_some()
    }

    /// Reports the request, then keeps it until `resume`, 25 seconds at most.
    pub async fn hold(&self) {
        let release = self.release.lock().unwrap().clone();
        self.hit.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(25), release.notified()).await;
    }

    pub fn held(&self) -> bool {
        self.hit.load(Ordering::Acquire)
    }

    /// Waits until a request is held, or fails with `missing`.
    #[track_caller]
    pub fn wait(&self, missing: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.held() {
            assert!(Instant::now() < deadline, "{missing}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn resume(&self) {
        self.release.lock().unwrap().notify_one();
    }
}

/// `app` behind a gate that stays open until it is armed.
pub fn wrap(app: Router) -> (Router, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    let state = gate.clone();
    let app = app.layer(middleware::from_fn(move |request: Request, next: Next| {
        let state = state.clone();
        async move {
            if state.expects(&request) {
                state.hold().await;
            }
            next.run(request).await
        }
    }));
    (app, gate)
}
