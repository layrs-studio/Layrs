//! JSON calls to a router in process, as one caller. Each test binary uses
//! only a part of it.
#![allow(dead_code)]
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
};
use serde_json::Value;
use tower::ServiceExt;

/// A caller of `router`, with or without a bearer token.
#[derive(Clone)]
pub struct Api {
    router: Router,
    token: Option<String>,
}

impl Api {
    pub fn new(router: &Router, token: &str) -> Self {
        Self {
            router: router.clone(),
            token: Some(token.to_owned()),
        }
    }
    pub fn anonymous(router: &Router) -> Self {
        Self {
            router: router.clone(),
            token: None,
        }
    }
    pub fn token(&self) -> &str {
        self.token.as_deref().unwrap()
    }
    /// The same caller on another router.
    pub fn on(&self, router: &Router) -> Self {
        Self {
            router: router.clone(),
            token: self.token.clone(),
        }
    }
    /// The same router called with another token.
    pub fn with_token(&self, token: &str) -> Self {
        Self::new(&self.router, token)
    }
    pub async fn get(&self, path: &str) -> Reply {
        self.send("GET", path, Value::Null).await
    }
    pub async fn post(&self, path: &str, body: Value) -> Reply {
        self.send("POST", path, body).await
    }
    pub async fn put(&self, path: &str, body: Value) -> Reply {
        self.send("PUT", path, body).await
    }
    /// A null body sends nothing.
    pub async fn send(&self, method: &str, path: &str, body: Value) -> Reply {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = &self.token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        respond(&self.router, request.body(body).unwrap()).await
    }
}

/// Sends a request built by the caller. A reply has no body or a JSON one,
/// except the plain text of a 422, which the JSON extractor answers.
pub async fn respond(router: &Router, request: Request<Body>) -> Reply {
    let label = format!("{} {}", request.method(), request.uri());
    let response = router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
    let text = parts.status == StatusCode::UNPROCESSABLE_ENTITY
        && parts
            .headers
            .get("content-type")
            .is_some_and(|kind| kind.as_bytes().starts_with(b"text/plain"));
    let shown = String::from_utf8_lossy(&bytes);
    let body = if bytes.is_empty() {
        Value::Null
    } else if text {
        Value::String(shown.into_owned())
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("{label}: {} {error}: {shown}", parts.status))
    };
    Reply {
        request: label,
        status: parts.status,
        headers: parts.headers,
        body,
    }
}

pub struct Reply {
    request: String,
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl Reply {
    /// The body of a success.
    #[track_caller]
    pub fn ok(self) -> Value {
        assert!(
            self.status.is_success(),
            "{}: {} {}",
            self.request,
            self.status,
            self.body
        );
        self.body
    }
    /// The body of a reply that has exactly this status.
    #[track_caller]
    pub fn expect(self, status: StatusCode) -> Value {
        assert_eq!(self.status, status, "{}: {}", self.request, self.body);
        self.body
    }
}
