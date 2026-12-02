mod common;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use http_body_util::BodyExt;
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PUBLIC_URL: &str = "https://app.payvy.test";
const RESOURCE: &str = "https://app.payvy.test/mcp";
const REDIRECT_URI: &str = "https://client.example.com/oauth/callback";

fn with_oauth(db: &mut TestDb) {
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(PUBLIC_URL, Mailer::Log));
}

fn pkce_pair(seed: &str) -> (String, String) {
    // 43+ chars of RFC 7636 unreserved characters.
    let verifier = format!("{seed}-0123456789abcdefghijklmnopqrstuvwxyzABCDEFG");
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

async fn send(
    state: &payvy_server::AppState,
    req: Request<Body>,
) -> (StatusCode, HeaderMap, Value) {
    let res = payvy_server::router(state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

async fn register_client(
    state: &payvy_server::AppState,
    name: &str,
    redirect_uris: &[&str],
) -> (StatusCode, HeaderMap, Value) {
    send(
        state,
        Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "client_name": name,
                    "redirect_uris": redirect_uris,
                    "token_endpoint_auth_method": "none",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await
}

async fn exchange_token(
    state: &payvy_server::AppState,
    form: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut u = reqwest::Url::parse("http://x/").unwrap();
    {
        let mut pairs = u.query_pairs_mut();
        for (k, v) in form {
            pairs.append_pair(k, v);
        }
    }
    let body = u.query().unwrap_or_default().to_owned();
    send(
        state,
        Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

async fn revoke_token(
    state: &payvy_server::AppState,
    token: &str,
) -> (StatusCode, HeaderMap, Value) {
    let mut u = reqwest::Url::parse("http://x/").unwrap();
    u.query_pairs_mut().append_pair("token", token);
    let body = u.query().unwrap_or_default().to_owned();
    send(
        state,
        Request::builder()
            .method("POST")
            .uri("/oauth/revoke")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

async fn mcp_call(
    state: &payvy_server::AppState,
    bearer: Option<&str>,
    origin: Option<&str>,
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(tok) = bearer {
        b = b.header("authorization", format!("Bearer {tok}"));
    }
    if let Some(o) = origin {
        b = b.header("origin", o);
    }
    send(state, b.body(Body::from(body.to_string())).unwrap()).await
}

fn extract_code(redirect_url: &str) -> String {
    let url = reqwest::Url::parse(redirect_url).unwrap();
    url.query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .unwrap()
}

#[tokio::test]
async fn full_oauth_flow_discovery_register_approve_token_mcp_refresh_revoke() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    with_oauth(&mut db);
    let admin = person("robert");

    // 1. Discovery (ignoring any spoofed Host header, always Cache-Control: no-store).
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let (status, headers, body) = send(
            &db.state,
            Request::builder()
                .uri(path)
                .header("host", "evil.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["resource"], RESOURCE);
        assert_eq!(body["authorization_servers"], json!([PUBLIC_URL]));
        assert_eq!(body["scopes_supported"], json!(["read", "prepare"]));
    }

    let (status, headers, meta) = send(
        &db.state,
        Request::builder()
            .uri("/.well-known/oauth-authorization-server")
            .header("host", "evil.example.com")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(meta["issuer"], PUBLIC_URL);
    assert_eq!(
        meta["authorization_endpoint"],
        format!("{PUBLIC_URL}/connect/authorize")
    );
    assert_eq!(meta["token_endpoint"], format!("{PUBLIC_URL}/oauth/token"));
    assert_eq!(
        meta["registration_endpoint"],
        format!("{PUBLIC_URL}/oauth/register")
    );
    assert_eq!(
        meta["revocation_endpoint"],
        format!("{PUBLIC_URL}/oauth/revoke")
    );
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        meta["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );

    // 2. Unauthenticated POST /mcp returns 401 with WWW-Authenticate pointing at metadata.
    let (status, headers, _) = mcp_call(
        &db.state,
        None,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let www = headers
        .get(header::WWW_AUTHENTICATE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www.contains(
        "resource_metadata=\"https://app.payvy.test/.well-known/oauth-protected-resource/mcp\""
    ));

    // 3. Register client.
    let (status, headers, reg) =
        register_client(&db.state, "Test AI Client", &[REDIRECT_URI]).await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let client_id = reg["client_id"].as_str().unwrap().to_owned();

    // 4. Approve connection (read-only).
    let (verifier, challenge) = pkce_pair("full-flow");
    let approved = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "state": "xyz123",
        }),
    )
    .await
    .unwrap();
    let redirect_url = approved["result"]["redirect_url"].as_str().unwrap();
    let code = extract_code(redirect_url);
    assert!(redirect_url.contains("state=xyz123"));
    assert_eq!(approved["result"]["connection"]["actor"], "test-ai-client");

    // 5. Exchange code for tokens.
    let (status, headers, tok) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{tok}");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let access = tok["access_token"].as_str().unwrap().to_owned();
    let refresh = tok["refresh_token"].as_str().unwrap().to_owned();
    assert_eq!(tok["scope"], "read");

    // 6. MCP initialize, tools/list, and a read command.
    let (status, _, init) = mcp_call(
        &db.state,
        Some(&access),
        Some("https://claude.ai"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

    let (status, _, tools_res) = mcp_call(
        &db.state,
        Some(&access),
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tool_names: Vec<&str> = tools_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"vendor_list"));
    assert!(!tool_names.contains(&"vendor_create"));
    assert!(!tool_names.contains(&"bill_approve"));

    let (status, _, read_res) = mcp_call(
        &db.state,
        Some(&access),
        None,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "vendor_list", "arguments": {}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(read_res["result"]["isError"].is_null());

    // 7. Refresh rotates tokens and never widens scope.
    let (status, _, widened) = exchange_token(
        &db.state,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", &client_id),
            ("scope", "read prepare"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{widened}");

    let (status, _, refreshed) = exchange_token(
        &db.state,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    let access2 = refreshed["access_token"].as_str().unwrap().to_owned();
    let refresh2 = refreshed["refresh_token"].as_str().unwrap().to_owned();
    assert_ne!(access2, access);
    assert_ne!(refresh2, refresh);

    // 8. Revoke refresh token -> access tokens stop working.
    let (status, headers, _) = revoke_token(&db.state, &refresh2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let (status, _, _) = mcp_call(
        &db.state,
        Some(&access2),
        None,
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // 9. Client revoke wrote a connection.revoked event under the agent's name,
    // and no secret (code, verifier, access, refresh) ever appears in any event payload.
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let events = payvy_store::list_events(&mut tx, None, 100).await.unwrap();
    tx.rollback().await.unwrap();
    let dump = serde_json::to_string(&events).unwrap();
    assert!(dump.contains("connection.approved"));
    let client_revoked = events
        .iter()
        .find(|e| e.kind == "connection.revoked" && e.payload["reason"] == "client_revoke")
        .expect("POST /oauth/revoke with refresh token must emit connection.revoked");
    assert_eq!(client_revoked.actor, "test-ai-client");
    assert_eq!(client_revoked.payload["agent"], "test-ai-client");
    assert_eq!(client_revoked.payload["client_name"], "Test AI Client");
    assert_eq!(
        client_revoked.payload["connection_id"],
        approved["result"]["connection"]["id"]
    );
    for secret in [&code, &verifier, &access, &refresh, &access2, &refresh2] {
        assert!(!dump.contains(secret), "secret leaked into events!");
    }

    db.drop().await;
}

#[tokio::test]
async fn read_only_vs_prepare_scopes_and_shared_dispatcher_enforcement() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    with_oauth(&mut db);
    let admin = person("robert");

    let (_, _, reg) = register_client(&db.state, "Scope Tester", &[REDIRECT_URI]).await;
    let client_id = reg["client_id"].as_str().unwrap().to_owned();

    // Read-only connection.
    let (v1, c1) = pkce_pair("ro-scope");
    let ro = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c1,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "ro-agent",
        }),
    )
    .await
    .unwrap();
    let ro_conn_id: uuid::Uuid =
        serde_json::from_value(ro["result"]["connection"]["id"].clone()).unwrap();
    let code1 = extract_code(ro["result"]["redirect_url"].as_str().unwrap());
    let (_, _, tok1) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code1),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v1),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let ro_access = tok1["access_token"].as_str().unwrap().to_owned();

    // Calling a non-read tool via MCP returns a tool error (HTTP 200, isError: true), NOT 401.
    let (status, _, res) = mcp_call(
        &db.state,
        Some(&ro_access),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "vendor_create", "arguments": {"name": "Blocked"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["result"]["isError"], true);

    // Calling a non-read command directly through the shared dispatcher is refused with Forbidden.
    let ro_actor =
        payvy_server::Actor::connection(DEFAULT_ORG, ro_conn_id, "ro-agent", vec!["read".into()]);
    let err = commit(
        &db.state,
        &ro_actor,
        "vendor.create",
        json!({"name": "Blocked"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err:?}");

    // Prepare connection.
    let (v2, c2) = pkce_pair("prep-scope");
    let prep = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c2,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read", "prepare"],
            "name": "prep-agent",
        }),
    )
    .await
    .unwrap();
    let prep_conn_id = prep["result"]["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let code2 = extract_code(prep["result"]["redirect_url"].as_str().unwrap());
    let (_, _, tok2) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code2),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v2),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let prep_access = tok2["access_token"].as_str().unwrap().to_owned();

    // Agent command works and records agent name + connection_id on the event.
    let (status, _, created) = mcp_call(
        &db.state,
        Some(&prep_access),
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "vendor_create", "arguments": {"name": "Acme Prepared"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert!(created["result"]["isError"].is_null(), "{created}");

    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let events = payvy_store::list_events(&mut tx, None, 50).await.unwrap();
    tx.rollback().await.unwrap();
    let vc = events.iter().find(|e| e.kind == "vendor.created").unwrap();
    assert_eq!(vc.actor, "prep-agent");
    assert_eq!(vc.payload["connection_id"], prep_conn_id);

    // Person-only command is absent from tools/list and refused.
    let (_, _, prep_tools) = mcp_call(
        &db.state,
        Some(&prep_access),
        None,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
    )
    .await;
    let names: Vec<&str> = prep_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"vendor_create"));
    assert!(!names.contains(&"bill_approve"));
    assert!(!names.contains(&"agent_key_create"));

    let (status, _, denied) = mcp_call(
        &db.state,
        Some(&prep_access),
        None,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "agent_key_create", "arguments": {"name": "sneaky"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(denied["result"]["isError"], true);

    db.drop().await;
}

#[tokio::test]
async fn refusals_pkce_resource_redirect_reuse_expiry_origin_and_auth_boundaries() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    with_oauth(&mut db);
    let admin = person("robert");

    // Non-loopback http redirect URI is refused at registration.
    let (status, _, _) =
        register_client(&db.state, "Bad HTTP", &["http://example.com/callback"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Loopback http IS allowed.
    let (status, _, _) =
        register_client(&db.state, "Native CLI", &["http://127.0.0.1:8765/cb"]).await;
    assert_eq!(status, StatusCode::CREATED);

    // Confidential client is refused.
    let (status, _, _) = send(
        &db.state,
        Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "client_name": "Confidential",
                    "redirect_uris": [REDIRECT_URI],
                    "token_endpoint_auth_method": "client_secret_basic",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, _, reg) = register_client(&db.state, "Main Client", &[REDIRECT_URI]).await;
    let client_id = reg["client_id"].as_str().unwrap().to_owned();
    let (verifier, challenge) = pkce_pair("refusals-1");

    // Plain challenge refused.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": REDIRECT_URI,
                "code_challenge": challenge,
                "code_challenge_method": "plain",
                "resource": RESOURCE,
                "scopes": ["read"],
            }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Wrong resource refused at approve.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": REDIRECT_URI,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "resource": "https://other.example.com/mcp",
                "scopes": ["read"],
            }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Redirect URI differing by one character refused at approve.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": format!("{REDIRECT_URI}x"),
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "resource": RESOURCE,
                "scopes": ["read"],
            }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Unknown scope refused.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": REDIRECT_URI,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "resource": RESOURCE,
                "scopes": ["read", "approve"],
            }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Agent key and non-Admin person cannot call connection.approve.
    assert!(matches!(
        commit(
            &db.state,
            &agent("some-agent"),
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": REDIRECT_URI,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "resource": RESOURCE,
                "scopes": ["read"],
            }),
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    commit(
        &db.state,
        &admin,
        "person.add",
        json!({"name": "Clerk", "actor": "clerk", "email": "clerk@example.com", "roles": ["ap_clerk"]}),
    )
    .await
    .unwrap();
    let clerk = payvy_server::Actor::person(DEFAULT_ORG, "clerk");
    assert!(matches!(
        commit(
            &db.state,
            &clerk,
            "connection.approve",
            json!({
                "client_id": client_id,
                "redirect_uri": REDIRECT_URI,
                "code_challenge": challenge,
                "code_challenge_method": "S256",
                "resource": RESOURCE,
                "scopes": ["read"],
            }),
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));

    // Valid approval.
    let approved = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "client-one",
        }),
    )
    .await
    .unwrap();
    let code = extract_code(approved["result"]["redirect_url"].as_str().unwrap());

    // Wrong verifier, missing verifier, missing/wrong resource, 1-char-off redirect URI all refused.
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            (
                "code_verifier",
                "wrong-verifier-0123456789abcdefghijklmnopqrstuvwxyz",
            ),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &format!("{REDIRECT_URI}x")),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Valid exchange succeeds.
    let (s, _, tok) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{tok}");
    let access = tok["access_token"].as_str().unwrap().to_owned();

    // OAuth token is refused on /api/commands.
    let (s, _, _) = send(
        &db.state,
        Request::builder()
            .method("POST")
            .uri("/api/commands/vendor.list")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {access}"))
            .body(Body::from(json!({"input": {}}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Disallowed Origin on /mcp is 403; GET and DELETE /mcp are 405.
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&access),
        Some("https://evil.example.com"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    for method in ["GET", "DELETE"] {
        let (s, _, _) = send(
            &db.state,
            Request::builder()
                .method(method)
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} /mcp");
    }

    // Session cookie cannot authenticate /mcp.
    let (s, _, _) = send(
        &db.state,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("cookie", "payvy_session=anything")
            .header("x-payvy-client", "web")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // An API key still works on /mcp.
    let key_res = commit(
        &db.state,
        &admin,
        "agent_key.create",
        json!({"name": "classic-agent"}),
    )
    .await
    .unwrap();
    let api_key = key_res["result"]["key"].as_str().unwrap().to_owned();
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&api_key),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Reusing the already-consumed authorization code revokes the entire connection!
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Reusing again does not emit a duplicate connection.revoked event.
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &verifier),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Access token issued from that connection is now 401.
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&access),
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Verify code_reuse emitted exactly one connection.revoked event with no secrets.
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let events = payvy_store::list_events(&mut tx, None, 100).await.unwrap();
        tx.rollback().await.unwrap();
        let code_reuse_events: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "connection.revoked" && e.payload["reason"] == "code_reuse")
            .collect();
        assert_eq!(code_reuse_events.len(), 1);
        assert_eq!(code_reuse_events[0].actor, "payvy");
        assert_eq!(code_reuse_events[0].payload["agent"], "client-one");
        assert_eq!(code_reuse_events[0].payload["client_name"], "Main Client");
        let dump = serde_json::to_string(&events).unwrap();
        assert!(!dump.contains(&code));
        assert!(!dump.contains(&verifier));
        assert!(!dump.contains(&access));
    }

    // Test refresh-token reuse revokes connection, and access-token expiry at 15+ min.
    let (v2, c2) = pkce_pair("refusals-2");
    let app2 = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c2,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "client-two",
        }),
    )
    .await
    .unwrap();
    let code2 = extract_code(app2["result"]["redirect_url"].as_str().unwrap());
    let (_, _, tok2) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code2),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v2),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let r1 = tok2["refresh_token"].as_str().unwrap().to_owned();
    let (_, _, tok3) = exchange_token(
        &db.state,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &client_id),
        ],
    )
    .await;
    let a3 = tok3["access_token"].as_str().unwrap().to_owned();

    // Advance clock by 1 day (> 15 min access token TTL, < 30d refresh TTL) -> access token a3 is expired (401).
    db.advance(1);
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&a3),
        None,
        json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Reusing rotated refresh token r1 revokes the entire connection (including r2).
    let r2 = tok3["refresh_token"].as_str().unwrap().to_owned();
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r1),
            ("client_id", &client_id),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &r2),
            ("client_id", &client_id),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Verify refresh_reuse emitted a connection.revoked event with no secrets.
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let events = payvy_store::list_events(&mut tx, None, 100).await.unwrap();
        tx.rollback().await.unwrap();
        let refresh_reuse_events: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "connection.revoked" && e.payload["reason"] == "refresh_reuse")
            .collect();
        assert_eq!(refresh_reuse_events.len(), 1);
        assert_eq!(refresh_reuse_events[0].actor, "payvy");
        assert_eq!(refresh_reuse_events[0].payload["agent"], "client-two");
        assert_eq!(
            refresh_reuse_events[0].payload["client_name"],
            "Main Client"
        );
        let dump = serde_json::to_string(&events).unwrap();
        assert!(!dump.contains(&r1));
        assert!(!dump.contains(&r2));
        assert!(!dump.contains(&a3));
    }

    // Unknown paths under /.well-known/ and /oauth/ are JSON 404s.
    for path in ["/.well-known/anything-else", "/oauth/nope"] {
        let (s, headers, body) = send(
            &db.state,
            Request::builder().uri(path).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["error"], "not_found");
    }

    db.drop().await;
}

#[tokio::test]
async fn removing_approver_or_admin_role_revokes_connections() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    with_oauth(&mut db);
    let bootstrap = person("robert");

    // Add two Admins so one can be demoted/removed without tripping last-admin protection.
    commit(
        &db.state,
        &bootstrap,
        "person.add",
        json!({"name": "Alice", "actor": "alice", "email": "alice@example.com", "roles": ["admin"]}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &bootstrap,
        "person.add",
        json!({"name": "Bob", "actor": "bob", "email": "bob@example.com", "roles": ["admin"]}),
    )
    .await
    .unwrap();
    let alice = payvy_server::Actor::person(DEFAULT_ORG, "alice");
    let bob = payvy_server::Actor::person(DEFAULT_ORG, "bob");

    let (_, _, reg) = register_client(&db.state, "Approver Test", &[REDIRECT_URI]).await;
    let client_id = reg["client_id"].as_str().unwrap().to_owned();

    // Alice approves conn1.
    let (v1, c1) = pkce_pair("alice-conn");
    let app1 = commit(
        &db.state,
        &alice,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c1,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "alice-agent",
        }),
    )
    .await
    .unwrap();
    let code1 = extract_code(app1["result"]["redirect_url"].as_str().unwrap());
    let (_, _, t1) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code1),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v1),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let a1 = t1["access_token"].as_str().unwrap().to_owned();

    // Removing Alice's Admin role revokes conn1 immediately.
    commit(
        &db.state,
        &bob,
        "person.set_roles",
        json!({"actor": "alice", "roles": ["ap_clerk"]}),
    )
    .await
    .unwrap();
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&a1),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Give Alice Admin back, approve conn2, then remove Alice -> revokes conn2.
    commit(
        &db.state,
        &bob,
        "person.set_roles",
        json!({"actor": "alice", "roles": ["admin"]}),
    )
    .await
    .unwrap();
    let (v2, c2) = pkce_pair("alice-conn-2");
    let app2 = commit(
        &db.state,
        &alice,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c2,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "alice-agent-2",
        }),
    )
    .await
    .unwrap();
    let code2 = extract_code(app2["result"]["redirect_url"].as_str().unwrap());
    let (_, _, t2) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code2),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v2),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let a2 = t2["access_token"].as_str().unwrap().to_owned();

    commit(&db.state, &bob, "person.remove", json!({"actor": "alice"}))
        .await
        .unwrap();
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&a2),
        None,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    db.drop().await;
}

#[tokio::test]
async fn feature_off_without_public_url() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    // auth is None (PAYVY_PUBLIC_URL unset).
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
    ] {
        let (s, _, _) = send(
            &db.state,
            Request::builder().uri(path).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}");
    }
    let (s, _, _) = register_client(&db.state, "Off Client", &[REDIRECT_URI]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // /mcp 401 has NO WWW-Authenticate header when feature is off.
    let (s, headers, _) = mcp_call(
        &db.state,
        None,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(headers.get(header::WWW_AUTHENTICATE).is_none());

    // API key still works on /mcp.
    let admin = person("robert");
    let key_res = commit(
        &db.state,
        &admin,
        "agent_key.create",
        json!({"name": "still-works"}),
    )
    .await
    .unwrap();
    let api_key = key_res["result"]["key"].as_str().unwrap().to_owned();
    let (s, _, _) = mcp_call(
        &db.state,
        Some(&api_key),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    db.drop().await;
}

#[tokio::test]
async fn actor_name_uniqueness_bidirectional_and_dead_connections_do_not_hold_names() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    with_oauth(&mut db);
    let admin = person("robert");

    let (_, _, reg) = register_client(&db.state, "Name Reuse Client", &[REDIRECT_URI]).await;
    let client_id = reg["client_id"].as_str().unwrap().to_owned();

    // 1. Live connection blocks agent_key.create, person.add, and another connection.approve.
    let (v1, c1) = pkce_pair("live-name");
    let app1 = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c1,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "shared-bot",
        }),
    )
    .await
    .unwrap();
    let code1 = extract_code(app1["result"]["redirect_url"].as_str().unwrap());
    let (s, _, _) = exchange_token(
        &db.state,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code1),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", &v1),
            ("client_id", &client_id),
            ("resource", RESOURCE),
        ],
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // agent_key.create refused with Conflict.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "agent_key.create",
            json!({"name": "shared-bot"}),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // person.add refused with Conflict.
    assert!(matches!(
        commit(
            &db.state,
            &admin,
            "person.add",
            json!({"name": "Shared Bot", "actor": "shared-bot", "email": "bot@example.com"}),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Second connection.approve with the same name while live is refused with Conflict
    // pointing to Settings > Agents.
    let (_, c2) = pkce_pair("live-name-dup");
    let err = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c2,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "shared-bot",
        }),
    )
    .await
    .unwrap_err();
    match err {
        CommandError::Conflict(msg) => assert!(msg.contains("Settings > Agents"), "{msg}"),
        other => panic!("expected Conflict, got {other:?}"),
    }

    // 2. Direct unique-index conflict on insert_agent_connection returns Ok(None) (not 500).
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let now = (db.state.clock)();
        let cid: uuid::Uuid = client_id.parse().unwrap();
        let inserted = payvy_store::insert_agent_connection(
            &mut tx,
            &payvy_store::NewAgentConnection {
                id: uuid::Uuid::new_v4(),
                org_id: DEFAULT_ORG,
                client_id: cid,
                client_name: "Name Reuse Client",
                redirect_host: "client.example.com",
                actor: "shared-bot",
                scopes: &["read".to_owned()],
                approved_by: "robert",
                approved_at: now,
                expires_at: now + chrono::Duration::days(90),
            },
        )
        .await
        .unwrap();
        assert!(inserted.is_none());
        tx.rollback().await.unwrap();
    }

    // 3. Abandoned approval (code never exchanged, code expired) does NOT hold its name.
    let (_, c3) = pkce_pair("abandoned-1");
    let ab1 = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c3,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "abandoned-bot",
        }),
    )
    .await
    .unwrap();
    let ab1_id = ab1["result"]["connection"]["id"].clone();

    // Advance clock past the 1-minute code TTL (1 day).
    db.advance(1);

    let (_, c4) = pkce_pair("abandoned-2");
    let ab2 = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c4,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "abandoned-bot",
        }),
    )
    .await
    .unwrap();
    assert_ne!(ab2["result"]["connection"]["id"], ab1_id);
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let events = payvy_store::list_events(&mut tx, None, 50).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(events.iter().any(|e| {
            e.kind == "connection.revoked"
                && e.payload["connection_id"] == ab1_id
                && e.payload["reason"] == "abandoned"
        }));
    }

    // 4. Expired connection (past 90-day expires_at) does NOT hold its name.
    db.advance(91);
    let (_, c5) = pkce_pair("expired-reuse");
    let reapproved = commit(
        &db.state,
        &admin,
        "connection.approve",
        json!({
            "client_id": client_id,
            "redirect_uri": REDIRECT_URI,
            "code_challenge": c5,
            "code_challenge_method": "S256",
            "resource": RESOURCE,
            "scopes": ["read"],
            "name": "shared-bot",
        }),
    )
    .await
    .unwrap();
    assert_ne!(
        reapproved["result"]["connection"]["id"],
        app1["result"]["connection"]["id"]
    );
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let events = payvy_store::list_events(&mut tx, None, 50).await.unwrap();
        tx.rollback().await.unwrap();
        assert!(events.iter().any(|e| {
            e.kind == "connection.revoked"
                && e.payload["connection_id"] == app1["result"]["connection"]["id"]
                && e.payload["reason"] == "expired"
        }));
    }

    db.drop().await;
}
