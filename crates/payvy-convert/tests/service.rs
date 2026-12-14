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
        .route("/redir", get(redir).put(redir))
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
    rig_with(converter, Scanner::rule(scan_rule), true).await
}

async fn rig_with(converter: Fake, scanner: Scanner, allow_private: bool) -> Rig {
    let storage = Arc::new(FakeStorage::default());
    let storage_addr = storage_server(storage.clone()).await;
    let service = Arc::new(
        Service::new(
            Settings {
                token: "test-token-0123456789".into(),
                storage_host: storage_addr.clone(),
                concurrency: 2,
                allow_private_storage: allow_private,
            },
            Arc::new(converter),
            Some(scanner),
        )
        .unwrap(),
    );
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
        // A refused link is an infrastructure fault, never a bad file.
        assert_eq!(verdict["status"], "unavailable", "{input}");
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::SERVICE_UNAVAILABLE,
            "{input}: {status}"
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
    assert_eq!(verdict["status"], "unavailable");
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
async fn health_names_converters_and_the_scanner() {
    let rig = rig(Fake::pdf(blank_pdf("x"))).await;
    let res = reqwest::get(format!("{}/health", rig.service))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["vwrite"], true);
    assert_eq!(body["libreoffice"], true);
    assert_eq!(body["scanner"], true);
}

#[tokio::test]
async fn health_is_degraded_when_either_converter_program_is_missing() {
    use payvy_convert::convert::{ByKind, LibreOffice, Vwrite};

    for (vwrite_path, soffice_path, want_vwrite, want_lo) in [
        ("/nonexistent/vwrite", "/bin/sh", false, true),
        ("/bin/sh", "/nonexistent/soffice", true, false),
    ] {
        let storage = Arc::new(FakeStorage::default());
        let storage_addr = storage_server(storage).await;
        let converter = ByKind::new(
            Arc::new(Vwrite::new(vwrite_path)),
            Arc::new(LibreOffice::new(soffice_path)),
        );
        let service = Arc::new(
            Service::new(
                Settings {
                    token: "test-token-0123456789".into(),
                    storage_host: storage_addr,
                    concurrency: 2,
                    allow_private_storage: true,
                },
                Arc::new(converter),
                Some(Scanner::rule(scan_rule)),
            )
            .unwrap(),
        );
        let addr = serve(router(service)).await;
        let res = reqwest::get(format!("http://{addr}/health")).await.unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["vwrite"], want_vwrite);
        assert_eq!(body["libreoffice"], want_lo);
        assert_eq!(body["scanner"], true);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn service_routes_docx_to_vwrite_and_xlsx_to_libreoffice_without_leaking_stderr() {
    use payvy_convert::convert::{ByKind, TempDir, Vwrite};
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().await.unwrap();
    let docx_pdf_path = dir.path().join("docx.pdf");
    std::fs::write(&docx_pdf_path, blank_pdf("from-vwrite")).unwrap();
    let pdf_src = docx_pdf_path.display().to_string();

    // Script driven by the contents of the input file so one service tests
    // multiple vwrite outcomes end to end over HTTP.
    let script_path = dir.path().join("fake-vwrite.sh");
    let script = format!(
        "#!/bin/sh\n\
         in=\"$2\"\n\
         out=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"-o\" ]; then out=\"$2\"; shift 2; else shift; fi\n\
         done\n\
         mode=$(/bin/cat \"$in\")\n\
         case \"$mode\" in\n\
           ok)\n\
             /bin/cp \"{pdf_src}\" \"$out\"\n\
             printf '[{{\"code\":\"font_substituted\",\"detail\":\"SECRET-SVC-OK\"}}]\\n' >&2\n\
             exit 0\n\
             ;;\n\
           exit3)\n\
             printf '{{\"ok\":false,\"error\":\"damaged\",\"detail\":\"SECRET-SVC-3\"}}\\n' >&2\n\
             exit 3\n\
             ;;\n\
           max_pages)\n\
             printf '{{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"max_pages\",\"detail\":\"SECRET-SVC-PAGES\"}}\\n' >&2\n\
             exit 4\n\
             ;;\n\
           other_limit)\n\
             printf '{{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"max_input_bytes\",\"detail\":\"SECRET-SVC-BYTES\"}}\\n' >&2\n\
             exit 4\n\
             ;;\n\
           timeout)\n\
             printf '{{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"timeout\",\"detail\":\"SECRET-SVC-TO\"}}\\n' >&2\n\
             exit 4\n\
             ;;\n\
           no_output)\n\
             echo 'SECRET-SVC-NOOUT' >&2\n\
             exit 0\n\
             ;;\n\
         esac\n\
         exit 3\n"
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let storage = Arc::new(FakeStorage::default());
    let storage_addr = storage_server(storage.clone()).await;
    let converter = ByKind::new(
        Arc::new(Vwrite::new(script_path.to_string_lossy())),
        Arc::new(Fake::pdf(blank_pdf("from-libreoffice"))),
    );
    let service = Arc::new(
        Service::new(
            Settings {
                token: "test-token-0123456789".into(),
                storage_host: storage_addr.clone(),
                concurrency: 2,
                allow_private_storage: true,
            },
            Arc::new(converter),
            Some(Scanner::rule(scan_rule)),
        )
        .unwrap(),
    );
    let service_addr = serve(router(service)).await;
    let rig = Rig {
        service: format!("http://{service_addr}"),
        storage,
        storage_addr,
    };

    for (mode, want_status) in [
        ("ok", "converted"),
        ("exit3", "failed"),
        ("max_pages", "too_many_pages"),
        ("other_limit", "failed"),
        ("timeout", "timed_out"),
        ("no_output", "failed"),
    ] {
        rig.storage
            .objects
            .lock()
            .unwrap()
            .insert("input".into(), mode.as_bytes().to_vec());
        let (_, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
        assert_eq!(verdict["status"], want_status, "mode={mode}: {verdict}");
        assert!(
            !verdict.to_string().contains("SECRET-SVC"),
            "stderr leaked into verdict for mode={mode}: {verdict}"
        );
    }

    // `.xlsx` routes to the LibreOffice side, not `vwrite`.
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"exit3".to_vec());
    let mut xlsx_req = rig.request(&rig.url("/obj/input"));
    xlsx_req["kind"] = json!("xlsx");
    let (_, verdict) = rig.call(xlsx_req).await;
    assert_eq!(verdict["status"], "converted");
    let stored = rig
        .storage
        .objects
        .lock()
        .unwrap()
        .get("output")
        .cloned()
        .unwrap();
    assert!(
        stored.windows(16).any(|w| w == b"from-libreoffice"),
        "expected xlsx to route to LibreOffice backend"
    );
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

#[tokio::test]
async fn timed_out_and_too_many_pages_are_their_own_verdicts() {
    use payvy_convert::convert::ConvertError;
    for (error, want) in [
        (ConvertError::TimedOut, "timed_out"),
        (ConvertError::TooManyPages(200), "too_many_pages"),
        (ConvertError::Busy, "busy"),
    ] {
        let rig = rig(Fake::failing(error)).await;
        rig.storage
            .objects
            .lock()
            .unwrap()
            .insert("input".into(), b"word bytes".to_vec());
        let (_, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
        assert_eq!(verdict["status"], want);
    }
}

#[tokio::test]
async fn a_scanner_error_is_unavailable_never_failed() {
    // A clamd address nothing listens on: the scan cannot answer.
    let rig = rig_with(
        Fake::pdf(blank_pdf("never")),
        Scanner::clamd("127.0.0.1:1").unwrap(),
        true,
    )
    .await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let (status, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
    assert_eq!(verdict["status"], "unavailable");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!rig.storage.objects.lock().unwrap().contains_key("output"));
}

#[tokio::test]
async fn a_refused_output_link_and_a_port_mismatch_are_unavailable() {
    let rig = rig(Fake::pdf(blank_pdf("x"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let mut request = rig.request(&rig.url("/obj/input"));
    request["output_url"] = json!("https://other.example.com/obj/output");
    let (_, verdict) = rig.call(request).await;
    assert_eq!(verdict["status"], "unavailable");
    // The configured host names a port; a link on another port refuses.
    let mut request = rig.request(&rig.url("/obj/input"));
    let wrong_port = rig
        .url("/obj/input")
        .replace(&rig.storage_addr, "127.0.0.1:1");
    request["input_url"] = json!(wrong_port);
    let (_, verdict) = rig.call(request).await;
    assert_eq!(verdict["status"], "unavailable");
}

#[tokio::test]
async fn a_private_address_is_refused_without_the_setting() {
    let rig = rig_with(
        Fake::pdf(blank_pdf("never")),
        Scanner::rule(scan_rule),
        false,
    )
    .await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let before = *rig.storage.hits.lock().unwrap();
    let (_, verdict) = rig.call(rig.request(&rig.url("/obj/input"))).await;
    assert_eq!(verdict["status"], "unavailable");
    assert_eq!(*rig.storage.hits.lock().unwrap(), before);
}

#[tokio::test]
async fn a_redirect_on_upload_is_refused() {
    let rig = rig(Fake::pdf(blank_pdf("x"))).await;
    rig.storage
        .objects
        .lock()
        .unwrap()
        .insert("input".into(), b"word bytes".to_vec());
    let mut request = rig.request(&rig.url("/obj/input"));
    request["output_url"] = json!(rig.url("/redir"));
    let (_, verdict) = rig.call(request).await;
    assert_eq!(verdict["status"], "unavailable");
    assert!(!rig.storage.objects.lock().unwrap().contains_key("output"));
}

#[tokio::test]
async fn a_streamed_oversize_download_is_cut_off() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // A raw chunked storage server: no Content-Length to pre-check,
    // so the service must stop while streaming.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let mut head = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_string();
                for _ in 0..8 {
                    head += &format!("400\r\n{}\r\n", "a".repeat(1024));
                }
                head += "0\r\n\r\n";
                let _ = socket.write_all(head.as_bytes()).await;
            });
        }
    });
    let service = Arc::new(
        Service::new(
            Settings {
                token: "test-token-0123456789".into(),
                storage_host: addr.clone(),
                concurrency: 2,
                allow_private_storage: true,
            },
            Arc::new(Fake::pdf(blank_pdf("never"))),
            Some(Scanner::rule(scan_rule)),
        )
        .unwrap(),
    );
    let service_addr = serve(router(service)).await;
    let client = reqwest::Client::new();
    let res = client
        .post(format!("http://{service_addr}/convert"))
        .bearer_auth("test-token-0123456789")
        .json(&json!({
            "kind": "docx",
            "input_url": format!("http://{addr}/obj/input"),
            "output_url": format!("http://{addr}/obj/output"),
            "max_bytes": 1024,
            "max_pages": 200,
        }))
        .send()
        .await
        .unwrap();
    let verdict: Value = res.json().await.unwrap();
    assert_eq!(verdict["status"], "failed");
}

#[tokio::test]
async fn an_unauthenticated_bad_body_is_401_and_a_big_body_is_refused() {
    let rig = rig(Fake::pdf(blank_pdf("never"))).await;
    let client = reqwest::Client::new();
    let res = client
        .post(format!("{}/convert", rig.service))
        .body("not json at all")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let big = format!("{{\"kind\":\"docx\",\"pad\":\"{}\"}}", "a".repeat(9000));
    let res = client
        .post(format!("{}/convert", rig.service))
        .bearer_auth("test-token-0123456789")
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn an_empty_token_is_refused_at_start_up() {
    let result = Service::new(
        Settings {
            token: "  ".into(),
            storage_host: "127.0.0.1:1".into(),
            concurrency: 1,
            allow_private_storage: true,
        },
        Arc::new(Fake::pdf(blank_pdf("x"))),
        None,
    );
    assert!(result.is_err());
}
