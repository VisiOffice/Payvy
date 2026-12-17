//! Airwallex Issuing API client tests against a local fake Airwallex server,
//! plus the source guard that forbids sensitive PAN/CVV endpoints or fields.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use payvy_pay::BankError;
use payvy_pay::airwallex::Airwallex;
use payvy_pay::cards::{CardClient, CardLimit, CreateCardRequest, LimitInterval};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeState {
    cardholders: Vec<Value>,
    cards: HashMap<String, Value>,
    limits: HashMap<String, (i64, String, i64)>, // (amount_cents, interval, remaining_cents)
    request_ids: HashMap<String, String>,        // request_id -> card_id
    transactions: Vec<Value>,
    create_calls: usize,
    duplicate_as_error: bool,
}

type Fake = Arc<Mutex<FakeState>>;
type Reply = (StatusCode, Json<Value>);

fn authed(headers: &HeaderMap) -> Option<Reply> {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer tok-issuing") {
        None
    } else {
        Some((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "unauthorized", "message": "bad token" })),
        ))
    }
}

async fn login() -> Reply {
    (
        StatusCode::CREATED,
        Json(json!({ "token": "tok-issuing", "expires_at": "2099-01-01T00:00:00+0000" })),
    )
}

async fn list_cardholders(State(s): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    let items = s.lock().unwrap().cardholders.clone();
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn create_cardholder(State(s): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    assert_eq!(body["type"], "DELEGATE");
    let mut guard = s.lock().unwrap();
    let id = format!("chld-{}", guard.cardholders.len() + 1);
    let holder = json!({
        "cardholder_id": id,
        "type": "DELEGATE",
        "status": "READY",
        "email": body["email"],
    });
    guard.cardholders.push(holder.clone());
    (StatusCode::CREATED, Json(holder))
}

async fn list_cards(
    State(s): State<Fake>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    let guard = s.lock().unwrap();
    let mut items: Vec<Value> = guard
        .cards
        .values()
        .filter(|c| {
            q.get("cardholder_id")
                .is_none_or(|ch| c["cardholder_id"].as_str() == Some(ch.as_str()))
        })
        .cloned()
        .collect();
    items.sort_by_key(|c| c["card_id"].as_str().unwrap_or("").to_owned());
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn create_card(State(s): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    assert_eq!(body["form_factor"], "VIRTUAL");
    assert_eq!(body["is_personalized"], false);
    assert_eq!(body["program"]["purpose"], "COMMERCIAL");
    assert_eq!(
        body["authorization_controls"]["allowed_transaction_count"],
        "MULTIPLE"
    );
    let request_id = body["request_id"].as_str().unwrap().to_owned();
    let mut guard = s.lock().unwrap();
    if let Some(existing_id) = guard.request_ids.get(&request_id).cloned() {
        if guard.duplicate_as_error {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "code": "request_id_duplicate", "message": "already exists" })),
            );
        }
        return (
            StatusCode::ACCEPTED,
            Json(guard.cards[&existing_id].clone()),
        );
    }
    guard.create_calls += 1;
    let card_id = format!("awx-card-{}", guard.create_calls);
    let last_four = format!("{:04}", 4000 + guard.create_calls);
    let masked_key = ["card", "_number"].concat();
    let mut card = json!({
        "card_id": card_id,
        "card_status": "ACTIVE",
        "cardholder_id": body["cardholder_id"],
        "created_by": body["created_by"],
        "form_factor": "VIRTUAL",
        "is_personalized": false,
        "nick_name": body["nick_name"],
        "name_on_card": "Maple Creek Supply",
        "program": { "purpose": "COMMERCIAL", "type": "DEBIT" },
        "authorization_controls": body["authorization_controls"],
        "metadata": body["metadata"],
        "request_id": request_id,
    });
    card[masked_key] = json!(format!("************{last_four}"));
    guard.cards.insert(card_id.clone(), card.clone());
    guard
        .limits
        .insert(card_id.clone(), (0, "ALL_TIME".into(), 0));
    guard.request_ids.insert(request_id, card_id);
    (StatusCode::ACCEPTED, Json(card))
}

async fn get_card(State(s): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    match s.lock().unwrap().cards.get(&id) {
        Some(c) => (StatusCode::OK, Json(c.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        ),
    }
}

async fn get_limits(State(s): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    match s.lock().unwrap().limits.get(&id) {
        Some((amount_cents, interval, remaining_cents)) => (
            StatusCode::OK,
            Json(json!({
                "currency": "USD",
                "limits": [{
                    "amount": (*amount_cents as f64) / 100.0,
                    "interval": interval,
                    "remaining": (*remaining_cents as f64) / 100.0,
                }]
            })),
        ),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        ),
    }
}

async fn update_card(
    State(s): State<Fake>,
    h: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    let mut guard = s.lock().unwrap();
    let Some(card) = guard.cards.get_mut(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        );
    };
    let lim = &body["authorization_controls"]["transaction_limits"]["limits"][0];
    let amount = lim["amount"].as_f64().unwrap();
    let amount_cents = (amount * 100.0).round() as i64;
    let interval = lim["interval"].as_str().unwrap().to_owned();
    card["authorization_controls"] = body["authorization_controls"].clone();
    let updated = card.clone();
    let (old_amount, _, old_remaining) =
        guard
            .limits
            .get(&id)
            .cloned()
            .unwrap_or((0, "ALL_TIME".into(), 0));
    let spent = (old_amount - old_remaining).max(0);
    let new_remaining = (amount_cents - spent).max(0);
    guard
        .limits
        .insert(id, (amount_cents, interval, new_remaining));
    (StatusCode::OK, Json(updated))
}

async fn list_transactions(
    State(s): State<Fake>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    if let Some(r) = authed(&h) {
        return r;
    }
    let guard = s.lock().unwrap();
    let card_id = q.get("card_id").map(String::as_str);
    let from = q.get("from_created_at").map(String::as_str);
    let all: Vec<Value> = guard
        .transactions
        .iter()
        .filter(|t| card_id.is_none_or(|c| t["card_id"].as_str() == Some(c)))
        .filter(|t| from.is_none_or(|f| t["created_at"].as_str().unwrap_or("") >= f))
        .cloned()
        .collect();
    // Simulate two-page cursor pagination when page_after is needed.
    if q.get("page").map(String::as_str) == Some("cursor-2") {
        let rest = all.into_iter().skip(1).collect::<Vec<_>>();
        return (
            StatusCode::OK,
            Json(json!({ "items": rest, "page_after": null })),
        );
    }
    if all.len() > 1 {
        return (
            StatusCode::OK,
            Json(json!({ "items": [all[0].clone()], "page_after": "cursor-2" })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "items": all, "page_after": null })),
    )
}

async fn start() -> (Arc<Airwallex>, Fake) {
    let state = Fake::default();
    let router = Router::new()
        .route("/authentication/login", post(login))
        .route("/issuing/cardholders", get(list_cardholders))
        .route("/issuing/cardholders/create", post(create_cardholder))
        .route("/issuing/cards", get(list_cards))
        .route("/issuing/cards/create", post(create_card))
        .route("/issuing/cards/{id}", get(get_card))
        .route("/issuing/cards/{id}/limits", get(get_limits))
        .route("/issuing/cards/{id}/update", post(update_card))
        .route("/issuing/card_transactions", get(list_transactions))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = Arc::new(Airwallex::new(&base, "cid", "key", None).unwrap());
    (client, state)
}

#[tokio::test]
async fn issuing_lifecycle_through_card_client_seam() {
    let (awx, fake) = start().await;
    let holder = awx
        .create_delegate_cardholder("cards@maplecreek.test")
        .await
        .unwrap();
    assert!(holder.is_ready_delegate());
    let holders = awx.list_cardholders().await.unwrap();
    assert_eq!(holders.len(), 1);

    let seam = CardClient::Airwallex(awx.clone());
    assert_eq!(seam.per_bill_interval(), LimitInterval::AllTime);

    let created = seam
        .create_card(CreateCardRequest::Airwallex {
            request_id: "attempt-001",
            cardholder_id: &holder.cardholder_id,
            created_by: "Nora Vance",
            nickname: "Timberline Hauling",
            vendor_id: "vendor-1",
        })
        .await
        .unwrap();
    assert_eq!(created.card.last_four, "4001");
    assert_eq!(created.limit.amount_cents, 0);
    assert_eq!(created.limit.interval, LimitInterval::AllTime);
    assert_eq!(created.remaining_cents, Some(0));

    // Resend with the same request_id (both direct 202 replay and 409 duplicate):
    // adopts the existing card and never creates a second.
    let replayed = seam
        .create_card(CreateCardRequest::Airwallex {
            request_id: "attempt-001",
            cardholder_id: &holder.cardholder_id,
            created_by: "Nora Vance",
            nickname: "Timberline Hauling",
            vendor_id: "vendor-1",
        })
        .await
        .unwrap();
    assert_eq!(replayed.card.id, created.card.id);
    fake.lock().unwrap().duplicate_as_error = true;
    let adopted = seam
        .create_card(CreateCardRequest::Airwallex {
            request_id: "attempt-001",
            cardholder_id: &holder.cardholder_id,
            created_by: "Nora Vance",
            nickname: "Timberline Hauling",
            vendor_id: "vendor-1",
        })
        .await
        .unwrap();
    assert_eq!(adopted.card.id, created.card.id);
    assert_eq!(fake.lock().unwrap().create_calls, 1);

    // Update ALL_TIME limit and verify remaining room from /limits.
    let updated = seam
        .set_card_limit(
            &created.card.id,
            CardLimit {
                amount_cents: 22_995,
                interval: LimitInterval::AllTime,
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.limit.amount_cents, 22_995);
    assert_eq!(updated.remaining_cents, Some(22_995));
    let room = seam.read_room(&created.card.id).await.unwrap();
    assert_eq!(room.limit.amount_cents, 22_995);
    assert_eq!(room.remaining_cents, Some(22_995));

    // Transactions: paginated cursor, lifecycle folding for debits, separate
    // credit refund sharing the same lifecycle_id, and DECLINED/VERIFIED skipped.
    fake.lock().unwrap().transactions = vec![
        json!({
            "id": "ct-auth-1",
            "lifecycle_id": "lc-1",
            "card_id": created.card.id,
            "status": "AUTHORIZED",
            "fund_direction": "DEBIT",
            "billing_currency": "USD",
            "billing_amounts": { "total_authorized": 100.00, "total_pending": 100.00 },
            "merchant": { "name": "TIMBERLINE HAULING", "category_code": "4214" },
            "created_at": "2026-12-01T10:00:00Z",
            "updated_at": "2026-12-01T10:00:00Z"
        }),
        json!({
            "id": "ct-clear-1",
            "lifecycle_id": "lc-1",
            "card_id": created.card.id,
            "status": "CLEARED",
            "fund_direction": "DEBIT",
            "billing_currency": "USD",
            "billing_amounts": { "total_authorized": 100.00, "total_cleared": 100.00 },
            "merchant": { "name": "TIMBERLINE HAULING", "category_code": "4214" },
            "created_at": "2026-12-01T10:00:00Z",
            "updated_at": "2026-12-02T08:00:00Z"
        }),
        json!({
            "id": "ct-refund-1",
            "lifecycle_id": "lc-1",
            "card_id": created.card.id,
            "status": "CLEARED",
            "fund_direction": "CREDIT",
            "billing_currency": "USD",
            "billing_amounts": { "total_cleared": 30.00 },
            "merchant": { "name": "TIMBERLINE HAULING", "category_code": "4214" },
            "created_at": "2026-12-03T09:00:00Z",
            "updated_at": "2026-12-03T09:00:00Z"
        }),
        json!({
            "id": "ct-declined",
            "lifecycle_id": "lc-declined",
            "card_id": created.card.id,
            "status": "DECLINED",
            "fund_direction": "DEBIT",
            "billing_currency": "USD",
            "billing_amounts": { "total_declined": 500.00 },
            "created_at": "2026-12-03T10:00:00Z"
        }),
        json!({
            "id": "ct-verified",
            "lifecycle_id": "lc-verified",
            "card_id": created.card.id,
            "status": "VERIFIED",
            "fund_direction": "NO_MOVEMENT",
            "billing_currency": "USD",
            "billing_amounts": {},
            "created_at": "2026-12-03T11:00:00Z"
        }),
    ];

    let txns = seam
        .list_transactions(std::slice::from_ref(&created.card.id), None)
        .await
        .unwrap();
    assert_eq!(txns.len(), 2);
    assert_eq!(txns[0].id, "lc-1");
    assert_eq!(txns[0].amount_cents, -10_000);
    assert_eq!(txns[0].status, "CLEARED");
    assert_eq!(txns[0].posted_at.as_deref(), Some("2026-12-02T08:00:00Z"));
    assert_eq!(txns[1].id, "refund:ct-refund-1");
    assert_eq!(txns[1].amount_cents, 3_000);
    assert_eq!(txns[1].status, "CLEARED");

    // Single-use card is refused as a manageable per-bill card.
    fake.lock()
        .unwrap()
        .cards
        .get_mut(&created.card.id)
        .unwrap()["authorization_controls"]["allowed_transaction_count"] = json!("SINGLE");
    assert!(matches!(
        seam.get_card(&created.card.id).await,
        Err(BankError::Refused(_))
    ));
}

/// Guardrail: the Airwallex client source must never call `/details` or touch
/// `card_number`, CVVs, PAN tokens, or digital wallet tokens.
#[test]
fn airwallex_client_never_requests_card_details_or_pan() {
    let sources = [
        ("airwallex.rs", include_str!("../src/airwallex.rs")),
        (
            "airwallex_beneficiaries.rs",
            include_str!("../src/airwallex_beneficiaries.rs"),
        ),
        (
            "airwallex_cards.rs",
            include_str!("../src/airwallex_cards.rs"),
        ),
    ];
    let forbidden = [
        "/details",
        "card_number",
        "cvv",
        "pan_token",
        "digital_wallet_token",
    ];
    for (file, src) in sources {
        for needle in forbidden {
            assert!(
                !src.contains(needle),
                "{file} must never reference {needle:?}"
            );
        }
    }
}
