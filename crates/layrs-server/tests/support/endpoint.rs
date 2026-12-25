//! The HTTPS server under test, as one signed-in account reaches it.
use layrs_client_core::native_scm::{NativeRemote, NativeRemoteError};
use layrs_core::scm::{ObjectId, SpaceId};
use layrs_sync::v3::*;
use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Clone)]
pub struct Endpoint {
    pub origin: String,
    pub token: String,
    pub ca: String,
    pub http: Client,
}

impl Endpoint {
    pub fn new(origin: &str, token: &str, ca: &str) -> Self {
        let http = Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(ca.as_bytes()).unwrap())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            origin: origin.into(),
            token: token.into(),
            ca: ca.into(),
            http,
        }
    }

    pub fn remote(&self) -> NativeRemote {
        NativeRemote::with_trusted_ca(&self.origin, &self.token, self.ca.as_bytes()).unwrap()
    }

    /// An authorized request, to complete and send.
    pub fn request(&self, method: &str, path: &str) -> RequestBuilder {
        self.http
            .request(method.parse().unwrap(), format!("{}{path}", self.origin))
            .bearer_auth(&self.token)
    }

    pub fn get(&self, path: &str) -> Response {
        self.request("GET", path).send().unwrap()
    }

    pub fn post(&self, path: &str, body: impl Serialize) -> Response {
        self.request("POST", path).json(&body).send().unwrap()
    }

    pub fn put(&self, path: &str, body: impl Serialize) -> Response {
        self.request("PUT", path).json(&body).send().unwrap()
    }

    /// Creates an account.
    pub fn account(&self, login: &str, password: &str, name: &str) -> Value {
        let request = json!({"login":login,"password":password,"displayName":name});
        ok(self.post("/v3/auth/accounts", request))
    }

    /// The same server, reached with another token.
    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.into(),
            ..self.clone()
        }
    }

    /// Signs an account in.
    pub fn login(&self, login: &str, password: &str) -> Self {
        let request = json!({"login":login,"password":password});
        let session: Value = ok(self.post("/v3/auth/login", request));
        self.with_token(session["access_token"].as_str().unwrap())
    }

    /// Gives an account a role in a Space.
    pub fn grant(&self, space: &SpaceId, account: &Value, role: &str) {
        let request = json!({"principalId":account["principalId"],"role":role});
        ok::<Value>(self.post(&format!("/v3/spaces/{space}/members"), request));
    }

    /// Plans then uploads one object. False when the server already holds it.
    pub fn upload(
        &self,
        space: &SpaceId,
        client: &ClientId,
        kind: ObjectKind,
        id: &str,
        bytes: Vec<u8>,
    ) -> bool {
        let request = ObjectPlanRequest {
            protocol: SyncV3Protocol::V3,
            message_type: ObjectPlanRequestType::Request,
            space_id: space.clone(),
            client_id: client.clone(),
            request_id: RequestId::parse(format!("request:{}", uuid::Uuid::new_v4())).unwrap(),
            objects: vec![ObjectDescriptor {
                kind,
                object_id: ObjectId::parse(id).unwrap(),
                canonical_byte_len: bytes.len() as u64,
                encoded_byte_len: bytes.len() as u64,
                compression: Compression::Identity,
            }],
        };
        let path = format!("/v3/spaces/{space}/object-plans");
        let plan: ObjectPlanResponse = ok(self.post(&path, request));
        let Some(capability) = plan.upload_capabilities.first() else {
            assert!(plan.missing_objects.is_empty());
            return false;
        };
        assert_eq!(plan.upload_capabilities.len(), 1);
        let upload = self.http.put(&capability.upload_url);
        let response = upload.bearer_auth(&capability.token).body(bytes).send();
        let status = response.unwrap().status();
        assert!(status.is_success(), "upload HTTP {status}");
        true
    }

    pub fn download(&self, capability: &DownloadCapability) -> Response {
        let download = self.http.get(&capability.download_url);
        download.bearer_auth(&capability.token).send().unwrap()
    }

    pub fn transact(&self, request: &SyncTransactionRequest) -> Response {
        let path = format!("/v3/spaces/{}/transactions", request.space_id);
        self.post(&path, request)
    }

    /// Completes the digest of `request`, and checks that the server refuses it
    /// with a receipt it then repeats byte for byte.
    pub fn refused(
        &self,
        request: &mut SyncTransactionRequest,
        context: &str,
    ) -> SyncTransactionReceipt {
        request.request_digest = request.computed_request_digest().unwrap();
        let response = self.transact(request);
        let status = response.status();
        assert!(status.is_success(), "{context}: HTTP {status}");
        let bytes = response.bytes().unwrap();
        let receipt: SyncTransactionReceipt = serde_json::from_slice(&bytes).unwrap();
        let rejections = &receipt.rejections;
        assert_eq!(
            receipt.status,
            ReceiptStatus::Rejected,
            "{context}: {rejections:?}"
        );
        assert!(receipt.accepted_products.is_empty() && receipt.accepted_step_ids.is_empty());
        let replay = self.transact(request).bytes().unwrap();
        assert_eq!(bytes, replay, "{context}: exact replay of the receipt");
        receipt
    }
}

/// The receipt of a transaction the server applied.
#[track_caller]
pub fn applied(
    receipt: Result<SyncTransactionReceipt, NativeRemoteError>,
) -> SyncTransactionReceipt {
    let receipt = receipt.unwrap();
    let rejections = &receipt.rejections;
    assert_eq!(receipt.status, ReceiptStatus::Applied, "{rejections:?}");
    receipt
}

/// The JSON body of a success.
#[track_caller]
pub fn ok<T: DeserializeOwned>(response: Response) -> T {
    let (status, url) = (response.status(), response.url().clone());
    let body = response.text().unwrap();
    assert!(status.is_success(), "{url}: {status} {body}");
    serde_json::from_str(&body).unwrap()
}
