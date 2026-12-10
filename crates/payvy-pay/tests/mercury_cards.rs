use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use payvy_pay::{
    BankError, Mercury,
    mercury_cards::{CardKind, Interval, SpendLimit},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const HOLDER: Uuid = Uuid::from_u128(1);
const ACCOUNT: Uuid = Uuid::from_u128(2);
const OTHER: Uuid = Uuid::from_u128(3);

type Cards = Arc<Mutex<Vec<Value>>>;

async fn create(State(cards): State<Cards>, Json(input): Json<Value>) -> Json<Value> {
    assert_eq!(input["type"], "virtual");
    assert_eq!(input["userId"], json!(HOLDER));
    assert_eq!(
        input["spendLimit"],
        json!({"amountCents":0,"interval":"yearly"})
    );
    if input["kind"] == "debit" {
        assert_eq!(input["accountId"], json!(ACCOUNT));
    } else {
        assert!(input.get("accountId").is_none());
    }
    let mut card = input;
    let mut cards = cards.lock().unwrap();
    card["id"] = json!(cards.len().to_string());
    card["accountId"] = json!(ACCOUNT);
    card["status"] = json!("active");
    card["lastFour"] = json!("1234");
    card["isAgentCard"] = json!(false);
    card["isSingleUse"] = json!(false);
    card["spendLimitType"] = json!("cardLimit");
    cards.push(card.clone());
    Json(card)
}

async fn users(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let (id, next) = if query.contains_key("start_after") {
        assert_eq!(query["start_after"], HOLDER.to_string());
        (OTHER, None)
    } else {
        (HOLDER, Some(HOLDER))
    };
    Json(
        json!({"users":[{"userId":id,"firstName":"Test","lastName":"Holder","email":"unused@example.test"}],"page":{"nextPage":next}}),
    )
}

async fn bank() -> (Mercury, Cards) {
    let cards = Cards::default();
    let router =
        Router::new()
            .route("/users", get(users))
            .route("/cards", post(create))
            .route(
                "/cards/{id}",
                get(
                    |State(cards): State<Cards>, Path(id): Path<usize>| async move {
                        Json(cards.lock().unwrap()[id].clone())
                    },
                )
                .post(
                    |State(cards): State<Cards>,
                     Path(id): Path<usize>,
                     Json(input): Json<Value>| async move {
                        if input["spendLimit"]["amountCents"] == 999 {
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(json!({"message":"sensitive bank response"})),
                            );
                        }
                        assert_eq!(input.as_object().unwrap().len(), 1);
                        let mut cards = cards.lock().unwrap();
                        cards[id]["spendLimit"] = input["spendLimit"].clone();
                        (StatusCode::OK, Json(cards[id].clone()))
                    },
                ),
            )
            .with_state(cards.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mercury = Mercury::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "fake",
    )
    .unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (mercury, cards)
}

#[tokio::test]
async fn both_card_kinds_use_absolute_controls_and_only_card_limits_govern_purchases() {
    let (client, cards) = bank().await;
    let holders = client.list_card_holders().await.unwrap();
    assert_eq!(
        holders.iter().map(|h| h.user_id).collect::<Vec<_>>(),
        [HOLDER, OTHER]
    );
    assert!(
        client
            .create_card(HOLDER, CardKind::Debit, None, "Test")
            .await
            .is_err()
    );
    for (kind, account) in [(CardKind::Debit, Some(ACCOUNT)), (CardKind::Credit, None)] {
        let initial = client
            .create_card(HOLDER, kind, account, "Test")
            .await
            .unwrap();
        assert_eq!(
            initial.limit,
            SpendLimit {
                amount_cents: 0,
                interval: Interval::Yearly
            }
        );
        let id = &initial.card.id;
        let limit = SpendLimit {
            amount_cents: 22_995,
            interval: Interval::Yearly,
        };
        assert_eq!(client.set_card_limit(id, limit).await.unwrap().limit, limit);
        assert_eq!(client.get_card(id).await.unwrap().limit, limit);
        let err = client
            .set_card_limit(
                id,
                SpendLimit {
                    amount_cents: 999,
                    ..limit
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BankError::Unclear(_)));
        assert!(!err.to_string().contains("sensitive bank response"));
        cards.lock().unwrap().last_mut().unwrap()["spendLimitType"] = json!("budget");
        assert!(client.get_card(id).await.is_err());
    }
    assert_eq!(cards.lock().unwrap().len(), 2);
}
