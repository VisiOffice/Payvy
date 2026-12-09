//! The converter service against a fake storage server and a fake
//! scanner/converter: each verdict, refused links, cut-off downloads,
//! token auth, and that no file or tool output is in any response.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use axum::routing::get;
use payvy_convert::convert::Fake;
use payvy_convert::scan::{Scanner, Verdict};
use payvy_convert::service::{Service, Settings, router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn blank_pdf(marker: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_owned(),
    ];
    let mut out = format!("%PDF-1.4\n% {marker}\n");
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{o}\nendobj\n", i + 1);
    }
    let xref = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for o in offsets {
        out += &format!("{o:010} 00000 n \n");
    }
    out += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

#[derive(Default)]
struct FakeStorage {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    hits: Mutex<usize>,
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("{addr}")
}

async fn storage_server(storage: Arc<FakeStorage>) -> String {
    async fn get_obj(
        State(s): State<Arc<FakeStorage>>,
        Path(name): Path<String>,
    ) -> impl IntoResponse {
        *s.hits.lock().unwrap() += 1;
        match s.objects.lock().unwrap().get(&name).cloned() {
            Some(bytes) => (StatusCode::OK, bytes).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
    async fn put_obj(
        State(s): State<Arc<FakeStorage>>,
        Path(name): Path<String>,
        body: axum::body::Bytes,
    ) -> impl IntoResponse {
        *s.hits.lock().unwrap() += 1;
        s.objects.lock().unwrap().insert(name, body.to_vec());
        StatusCode::OK
    }
    async fn redir(State(s): State<Arc<FakeStorage>>) -> impl IntoResponse {
        *s.hits.lock().unwrap() += 1;
        Redirect::temporary("/obj/input")
    }
    let app = Router::new()
        .route("/obj/{name}", get(get_obj).put(put_obj))
        .route("/redir", get(redir))
        .with_state(storage);
    serve(app).await
}

fn scan_rule(bytes: &[u8]) -> Verdict {
    if bytes.windows(5).any(|w| w == b"EICAR") {
        Verdict::Infected("Eicar-Test-Signature".into())
    } else {
        Verdict::Clean
    }
}

struct Rig {
    service: String,
    storage: Arc<FakeStorage>,
    storage_addr: String,
}

async fn rig(converter: Fake) -> Rig {
    let storage = Arc::new(FakeStorage::default());
    let storage_addr = storage_server(storage.clone()).await;
    let service = Arc::new(Service::new(
        Settings {
            token: "test-token-0123456789".into(),
            storage_host: storage_addr.clone(),
            concurrency: 2,
        },
        Arc::new(converter),
        Some(Scanner::rule(scan_rule)),
    ));
    let service_addr = serve(router(service)).await;
    Rig {
        service: format!("http://{service_addr}"),
        storage,
        storage_addr,
    }
}

impl Rig {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.storage_addr)
    }

    async fn call(&self, body: Value) -> (StatusCode, Value) {
        self.call_token(body, Some("test-token-0123456789")).await
    }

    async fn call_token(&self, body: Value, token: Option<&str>) -> (StatusCode, Value) {
        let client = reqwest::Client::new();
        let mut req = client.post(format!("{}/convert", self.service)).json(&body);
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let res = req.send().await.unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(json!(text)))
    }

    fn request(&self, input: &str) -> Value {
        json!({
            "kind": "docx",
            "input_url": input,
            "output_url": self.url("/obj/output"),
            "max_bytes": 25 * 1024 * 1024,
            "max_pages": 200,
        })
    }
}

#[tokio::test]
async fn converted_uploads_the_pdf_and_answers_only_a_verdict() {
    let rig = rig(Fake::pdf(blank_pdf("converted"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let (status, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(verdict["status"], "converted");
    assert_eq!(verdict["page_count"], 1);
    let stored = rig
        .storage
        .objects
        .lock()
        .unwrap()
        .get("output")
        .cloned()
        .unwrap();
    assert!(stored.starts_with(b"%PDF-"));
    assert_eq!(verdict["sha256"], hex::encode(Sha256::digest(&stored)));
    assert_eq!(verdict["size_bytes"], stored.len());
    // Nothing of the file is in the response.
    assert!(!verdict.to_string().contains("%PDF"));
}

#[tokio::test]
async fn infected_is_a_verdict_without_the_signature() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"has EICAR inside".to_vec());
    let (_, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
    assert_eq!(verdict["status"], "infected");
    assert!(!verdict.to_string().contains("Eicar"), "{verdict}");
    assert!(
        !rig.storage.objects.lock().unwrap().contains_key("output"),
        "an infected file produced output"
    );
}

#[tokio::test]
async fn bad_links_are_refused_without_a_request() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    for input in [
        "https://other.example.com/obj/input".to_string(),
        "http://storage.example.com/obj/input".to_string(),
        rig.url("/obj/input").replace("http://", "https://"),
    ] {
        let before = *rig.storage.hits.lock().unwrap();
        let (status, verdict) = rig.call(rig.request(&input)).await;
        assert_eq!(verdict["status"], "failed", "{input}");
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::OK,
            "{status}"
        );
        assert_eq!(
            *rig.storage.hits.lock().unwrap(),
            before,
            "a refused link was fetched: {input}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let (_, verdict) = rig.call(rig.request(&rig.url("/redir"))).await;
    assert_eq!(verdict["status"], "failed");
    assert!(!rig.storage.objects.lock().unwrap().contains_key("output"));
}

#[tokio::test]
async fn an_oversize_download_is_cut_off() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), vec![b'a'; 4096]);
    let mut request = rig.request(&rig.url("/obj/input"));
    request["max_bytes"] = json!(1024);
    let (_, verdict) = rig.call(request).await;
    assert_eq!(verdict["status"], "failed");
    assert!(!rig.storage.objects.lock().unwrap().contains_key("output"));
}

#[tokio::test]
async fn a_missing_or_wrong_token_is_401() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    let (status, _) = rig
        .call_token(rig.request(&rig.url("/obj/input")), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = rig
        .call_token(rig.request(&rig.url("/obj/input")), Some("wrong-token"))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn health_names_libreoffice_and_the_scanner() {
    let rig = rig(Fake::pdf(blank_pdf("x"))).await;
    let body: Value = reqwest::get(format!("{}/health", rig.service))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["libreoffice"], true);
    assert_eq!(body["scanner"], true);
}

#[tokio::test]
async fn the_service_refuses_to_start_without_a_token_or_a_storage_host() {
    // SAFETY: these variables are unset for this test process.
    unsafe {
        std::env::remove_var("PAYVY_CONVERTER_TOKEN");
        std::env::remove_var("PAYVY_CONVERTER_STORAGE_HOST");
    }
    assert!(payvy_convert::service::settings_from_env().is_err());
}
