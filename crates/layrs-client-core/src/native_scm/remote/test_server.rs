//! What the tests of the remote client share: a loopback HTTPS service, one
//! request per connection, and the v3 records it serves.
use super::*;
use serde_json::{json, Value};
use std::{
    cell::Cell,
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

#[path = "../../../tests/temp_dir/mod.rs"]
mod temp_dir;
pub(super) use temp_dir::TempDir;

pub(super) type Pause = Box<dyn Fn() + Send>;
pub(super) struct Request {
    /// Where the service itself answers, for the URLs it hands out.
    pub origin: String,
    pub path: String,
    pub body: Vec<u8>,
    /// Whether it was there before the previous one had its answer.
    pub beside: bool,
    /// Runs before each quarter of the body of its answer.
    pub pause: Cell<Option<Pause>>,
    headers: String,
}
impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }
}

/// The status, the headers it adds, and the body.
pub(super) type Answer = (&'static str, String, Vec<u8>);
pub(super) fn ok(body: Vec<u8>) -> Answer {
    ("200 OK", String::new(), body)
}
pub(super) fn refused(status: &'static str, code: &str) -> Answer {
    let body = json!({"error":{"code":code}});
    (status, String::new(), body.to_string().into_bytes())
}

/// Stopped and joined at the end of its test, which a panic of the service
/// fails too.
pub(super) struct TestServer {
    pub origin: String,
    pub ca: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl TestServer {
    /// `may_hang_up`: the client can leave before its answer arrives.
    pub fn start(
        may_hang_up: bool,
        mut answer: impl FnMut(&Request) -> Answer + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("https://{}/", listener.local_addr().unwrap());
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
        let config = Arc::new(config);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = stop.clone();
            let origin = origin.clone();
            thread::spawn(move || {
                let mut waiting = None;
                while !stop.load(Ordering::Relaxed) {
                    let beside = waiting.is_some();
                    let (socket, _) = match waiting.take().map_or_else(|| listener.accept(), Ok) {
                        Ok(value) => value,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(e) => panic!("fixture accept: {e}"),
                    };
                    // Windows accepted sockets inherit the listener's mode.
                    socket.set_nonblocking(false).unwrap();
                    let timeout = Some(Duration::from_secs(5));
                    socket.set_read_timeout(timeout).unwrap();
                    socket.set_write_timeout(timeout).unwrap();
                    let mut stream = rustls::StreamOwned::new(
                        rustls::ServerConnection::new(config.clone()).unwrap(),
                        socket,
                    );
                    let mut request = read_request(&mut stream, &origin);
                    request.beside = beside;
                    let (status, headers, body) = answer(&request);
                    waiting = listener.accept().ok();
                    let sent = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
                        body.len()
                    )
                    .and_then(|_| {
                        let pause = request.pause.take().unwrap_or_else(|| Box::new(|| ()));
                        let mut quarters = body.chunks(body.len().div_ceil(4).max(1));
                        quarters.try_for_each(|quarter| {
                            pause();
                            stream.write_all(quarter)?;
                            stream.flush()
                        })
                    });
                    if !may_hang_up {
                        sent.unwrap();
                    }
                }
            })
        };
        Self {
            origin,
            ca: cert.cert.pem(),
            stop,
            worker: Some(worker),
        }
    }
    pub fn remote(&self, token: &str) -> NativeRemote {
        NativeRemote::with_trusted_ca(&self.origin, token, self.ca.as_bytes()).unwrap()
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let joined = self.worker.take().unwrap().join();
        if !thread::panicking() {
            joined.unwrap();
        }
    }
}

fn read_request(stream: &mut impl Read, origin: &str) -> Request {
    let mut bytes = vec![];
    let mut buffer = [0; 8192];
    let mut more = |bytes: &mut Vec<u8>| {
        let n = stream.read(&mut buffer).unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
        assert!(bytes.len() < 2 * 1024 * 1024);
    };
    let end = loop {
        more(&mut bytes);
        if let Some(i) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let mut request = Request {
        origin: origin.into(),
        path: headers.split_whitespace().nth(1).unwrap().into(),
        body: vec![],
        beside: false,
        pause: Cell::default(),
        headers,
    };
    let length = request
        .header("content-length")
        .map_or(0, |v| v.parse::<usize>().unwrap());
    while bytes.len() < end + length {
        more(&mut bytes);
    }
    request.body = bytes[end..end + length].to_vec();
    request
}

/// The bootstrap of the v3 examples.
pub(super) fn example_bootstrap() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/contracts/sync-v3/examples/bootstrap.json"
    )))
    .unwrap()
}
/// The same with `view` and one Layer, `layer:test`, on `head`.
pub(super) fn bootstrap(view: &RepositoryView, head: &StepId) -> Value {
    let mut base = example_bootstrap();
    base["currentRepositoryView"] = json!({"repositoryViewId":view.id(),"record":view});
    let record = Layer::new(
        LayerId::parse("layer:test").unwrap(),
        SpaceId::parse("space:demo").unwrap(),
        "Test",
        LayerKind::Base,
        LayerStatus::Active,
        vec![],
        LayerSettings::new(false, 0).unwrap(),
        Timestamp::parse("2026-01-01T00:00:00Z").unwrap(),
        Metadata::empty(),
    )
    .unwrap();
    let envelope = ProductEnvelope::Layer {
        product_id: record.id().clone(),
        product_object_id: ObjectId::parse(head.as_str()).unwrap(),
        depends_on_step_ids: vec![],
        depends_on_product_ids: vec![],
        previous_product_object_id: Nullable::null(),
        record: record.clone(),
    };
    base["layers"] = serde_json::to_value([LayerProjection {
        product_object_id: envelope.computed_object_id().unwrap(),
        record,
        head_step_ids: vec![head.clone()],
    }])
    .unwrap();
    base
}
/// A view whose only Layer head is `step`.
pub(super) fn view(space: &SpaceId, layer: &LayerId, step: &StepId) -> RepositoryView {
    let heads = LayerHeadSet::new(layer.clone(), vec![step.clone()]).unwrap();
    RepositoryView::new(space.clone(), vec![heads], vec![], vec![], vec![]).unwrap()
}
/// All that `workspace` holds. Its chunks are only named.
pub(super) fn whole_graph(workspace: &NativeWorkspace) -> GraphObjects {
    let state = workspace.state().unwrap();
    let view = RepositoryView::new(state.space.id().clone(), vec![], vec![], vec![], vec![]);
    let view = view.unwrap();
    let mut empty = example_bootstrap();
    empty["currentRepositoryView"] = json!({"repositoryViewId": view.id(), "record": view});
    let empty = serde_json::from_value(empty).unwrap();
    let (_, graph) = GraphObjects::unpublished(workspace, &state, &[], &empty).unwrap();
    graph
}
/// Moves the only Layer of `base` to `step`.
pub(super) fn move_head(base: &mut SpaceBootstrap, step: &StepId) {
    let record = view(&base.space_id, base.layers[0].record.id(), step);
    base.graph_root_step_ids = vec![step.clone()];
    base.layers[0].head_step_ids = vec![step.clone()];
    base.current_repository_view = RepositoryViewProjection {
        repository_view_id: record.id().clone(),
        record,
    };
}
pub(super) fn by_id(
    objects: impl IntoIterator<Item = CanonicalObject>,
) -> impl Iterator<Item = (ObjectId, CanonicalObject)> {
    objects.into_iter().map(|object| {
        let id = ObjectId::parse(object.object_id().as_str()).unwrap();
        (id, object)
    })
}

pub(super) fn never() -> Timestamp {
    Timestamp::parse("2999-01-01T00:00:00Z").unwrap()
}
/// The answer to `request` before any claim is planned.
pub(super) fn empty_plan(
    base: &SpaceBootstrap,
    request: &FetchPlanRequest,
    plan_id: PlanId,
) -> FetchPlanResponse {
    FetchPlanResponse {
        protocol: SyncV3Protocol::V3,
        message_type: FetchPlanResponseType::Response,
        principal_id: base.principal_id.clone(),
        authorization_epoch: base.authorization_epoch,
        space_id: request.space_id.clone(),
        client_id: request.client_id.clone(),
        request_id: request.request_id.clone(),
        plan_id,
        file_manifest_selections: vec![],
        download_capabilities: vec![],
        denied_claims: vec![],
        next_page_cursor: Nullable::null(),
        has_more: false,
        expires_at: never(),
    }
}
/// What `token` lets the client download, whole, as part of `plan`.
pub(super) fn capability(
    plan: &FetchPlanResponse,
    claim: &FetchClaim,
    descriptor: ObjectDescriptor,
    token: &str,
    origin: &str,
) -> DownloadCapability {
    DownloadCapability {
        principal_id: plan.principal_id.clone(),
        authorization_epoch: plan.authorization_epoch,
        space_id: plan.space_id.clone(),
        client_id: plan.client_id.clone(),
        request_id: plan.request_id.clone(),
        plan_id: plan.plan_id.clone(),
        claim: claim.clone(),
        claim_digest: ObjectId::parse(format!(
            "blake3:{}",
            blake3::hash(&canonical_json(claim).unwrap())
        ))
        .unwrap(),
        descriptor,
        method: DownloadMethod::Get,
        download_url: format!("{origin}v3/transfers/downloads"),
        token: token.into(),
        expires_at: plan.expires_at.clone(),
        resume_token: "fixture-resume-token".into(),
        accept_ranges: false,
    }
}
/// The manifest of `file_id` among `objects`.
pub(super) fn manifest_of<'a>(
    objects: &'a BTreeMap<ObjectId, CanonicalObject>,
    file_id: &FileId,
) -> &'a FileManifest {
    let manifest = objects.values().find_map(|object| match object {
        CanonicalObject::FileManifest(m) if m.file_id() == file_id => Some(m),
        _ => None,
    });
    manifest.unwrap()
}
