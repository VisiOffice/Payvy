//! Adding and removing vendors on a standing PO sender authorization,
//! and refusals that say which of the three things is wrong.

use payvy_server::Actor;
use payvy_server::commands::CommandError;
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, vendor};

const SOURCE: &str = "acme-ops";

async fn po_on(db: &TestDb) {
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let r = commit(&db.state, &person("admin"), "person.add",
                   json!({ "email": "robert@example.com", "name": "Robert", "actor": "robert", "roles": ["admin"] })).await;
    if let Err(e) = r {
        assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    }
}

/// A sender key and its standing authorization over `vendor_ids`.
async fn sender(db: &TestDb, vendor_ids: &[String]) -> (Actor, String, Uuid) {
    let key_id = db
        .state
        .store
        .insert_api_key(
            DEFAULT_ORG,
            SOURCE,
            ActorKind::Agent,
            &payvy_server::hash_key(&format!("{SOURCE}-key-{}", Uuid::new_v4())),
        )
        .await
        .unwrap();
    let granted = commit(
        &db.state,
        &person("robert"),
        "po.source_authorize",
        json!({
            "source": SOURCE, "key_id": key_id, "vendor_ids": vendor_ids,
            "max_cents": 500_000, "owner": "robert",
        }),
    )
    .await
    .unwrap();
    (
        agent(SOURCE).with_key(key_id),
        granted["result"]["id"].as_str().unwrap().to_owned(),
        key_id,
    )
}

fn upsert(vendor_id: &str, number: &str, ext: &str, cents: i64) -> Value {
    json!({
        "vendor_id": vendor_id, "po_number": number, "external_source": SOURCE,
        "external_id": ext, "authorized_cents": cents,
        "lines": [{ "description": "Service", "amount_cents": cents }],
    })
}

async fn add_vendors(db: &TestDb, auth: &str, ids: &[&String]) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &person("robert"),
        "po.source_add_vendors",
        json!({ "authorization_id": auth, "vendor_ids": ids }),
    )
    .await
}

async fn remove_vendors(
    db: &TestDb,
    who: &Actor,
    auth: &str,
    ids: &[&String],
) -> Result<Value, CommandError> {
    commit(
        &db.state,
        who,
        "po.source_remove_vendors",
        json!({ "authorization_id": auth, "vendor_ids": ids }),
    )
    .await
}

async fn events(db: &TestDb) -> Vec<Value> {
    let out = commit(
        &db.state,
        &agent("auditor"),
        "event.list",
        json!({ "limit": 500 }),
    )
    .await
    .unwrap();
    out["result"]["events"].as_array().unwrap().clone()
}

#[tokio::test]
async fn add_then_remove_a_vendor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let v2 = vendor(&db.state, &robert, "Acme Two").await;
    let (key, auth, _) = sender(&db, std::slice::from_ref(&v1)).await;

    // Before the add, the refusal names the vendor and carries the marker.
    let e = commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&v2, "PO-A", "a-1", 10_000),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().starts_with("po_source_vendor:"), "{e}");
    assert!(e.to_string().contains("Acme Two"), "{e}");
    assert!(e.to_string().contains("Settings > Purchase orders"), "{e}");

    let added = add_vendors(&db, &auth, &[&v2]).await.unwrap();
    let names: Vec<&str> = added["result"]["authorization"]["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Acme One", "Acme Two"]);
    let ev = events(&db)
        .await
        .into_iter()
        .find(|e| e["kind"] == "po.source_vendors_added")
        .unwrap();
    assert_eq!(ev["payload"]["source"], SOURCE);
    assert_eq!(ev["payload"]["vendor_ids"], json!([v2]));
    assert_eq!(ev["payload"]["vendors_after"].as_array().unwrap().len(), 2);

    // Now the key can send for the second vendor, and its PO stands.
    let po2 = commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&v2, "PO-A", "a-1", 10_000),
    )
    .await
    .unwrap();
    let po2_id = po2["result"]["id"].as_str().unwrap().to_owned();
    let b = bill(&db.state, &agent("clerk"), &v2, "inv-a", 5_000).await;
    confirm(
        &db.state,
        &agent("clerk"),
        "po.match_apply",
        json!({ "bill_id": b, "allocations": [{ "po_id": po2_id, "amount_cents": 5_000 }] }),
    )
    .await
    .unwrap();

    let removed = remove_vendors(&db, &robert, &auth, &[&v2]).await.unwrap();
    assert_eq!(removed["result"]["removed_po_count"], 1);
    assert_eq!(
        removed["result"]["authorization"]["vendors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let ev = events(&db)
        .await
        .into_iter()
        .find(|e| e["kind"] == "po.source_vendors_removed")
        .unwrap();
    assert_eq!(ev["payload"]["removed_po_count"], 1);
    assert_eq!(ev["payload"]["vendors_after"], json!([v1]));

    // The key can no longer create, close or cancel for that vendor…
    let e = commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&v2, "PO-B", "a-2", 10_000),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().starts_with("po_source_vendor:"), "{e}");
    let e = commit(
        &db.state,
        &key,
        "po.close",
        json!({ "external_source": SOURCE, "external_id": "a-1", "reason": "done" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    let e = commit(
        &db.state,
        &key,
        "po.cancel",
        json!({ "external_source": SOURCE, "external_id": "a-1", "reason": "done" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    // …but the PO and its allocation stand, and the other vendor still works.
    let got = commit(&db.state, &robert, "po.get", json!({ "po_id": po2_id }))
        .await
        .unwrap();
    assert_eq!(got["result"]["bills"].as_array().unwrap().len(), 1);
    commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&v1, "PO-C", "a-3", 10_000),
    )
    .await
    .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn add_and_remove_refusals() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let v2 = vendor(&db.state, &robert, "Acme Two").await;
    let v3 = vendor(&db.state, &robert, "Acme Three").await;
    let (key, auth, _) = sender(&db, &[v1.clone(), v2.clone()]).await;
    // A second standing authorization of the same source, another key.
    let key2_id = db
        .state
        .store
        .insert_api_key(
            DEFAULT_ORG,
            SOURCE,
            ActorKind::Agent,
            &payvy_server::hash_key(&format!("{SOURCE}-key2-{}", Uuid::new_v4())),
        )
        .await
        .unwrap();
    commit(&db.state, &robert, "po.source_authorize", json!({
        "source": SOURCE, "key_id": key2_id, "vendor_ids": [v3], "max_cents": 500_000, "owner": "robert",
    })).await.unwrap();

    // Already on this authorization.
    let e = add_vendors(&db, &auth, &[&v1]).await.unwrap_err();
    assert!(
        e.to_string().contains("Acme One")
            && e.to_string()
                .contains("already named on this authorization"),
        "{e}"
    );
    // On another standing authorization of the same source: names vendor.
    let e = add_vendors(&db, &auth, &[&v3]).await.unwrap_err();
    assert!(e.to_string().contains("Acme Three"), "{e}");
    // All-or-nothing: a mixed add adds none.
    let v4 = vendor(&db.state, &robert, "Acme Four").await;
    let e = add_vendors(&db, &auth, &[&v4, &v1]).await.unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    let list = commit(&db.state, &robert, "po.source_list", json!({}))
        .await
        .unwrap();
    let mine = list["result"]["authorizations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == auth)
        .unwrap();
    assert_eq!(
        mine["vendors"].as_array().unwrap().len(),
        2,
        "nothing was added: {mine}"
    );

    // Removing a vendor not on it, then the last vendor.
    let e = remove_vendors(&db, &robert, &auth, &[&v3])
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("Acme Three") && e.to_string().contains("isn't named"),
        "{e}"
    );
    remove_vendors(&db, &robert, &auth, &[&v2]).await.unwrap();
    let e = remove_vendors(&db, &robert, &auth, &[&v1])
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("revoke the authorization instead"),
        "{e}"
    );

    // An agent key and a non-Admin person are both refused.
    let e = commit(
        &db.state,
        &key,
        "po.source_add_vendors",
        json!({ "authorization_id": auth, "vendor_ids": [v2] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    commit(&db.state, &person("admin"), "person.add",
           json!({ "email": "clerk@example.com", "name": "Clerk", "actor": "clerk", "roles": ["ap_clerk"] })).await.unwrap();
    let e = commit(
        &db.state,
        &Actor::person(DEFAULT_ORG, "clerk"),
        "po.source_remove_vendors",
        json!({ "authorization_id": auth, "vendor_ids": [v1] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // Adding to a revoked authorization is a conflict saying so.
    commit(
        &db.state,
        &robert,
        "po.source_revoke",
        json!({ "authorization_id": auth }),
    )
    .await
    .unwrap();
    let e = add_vendors(&db, &auth, &[&v2]).await.unwrap_err();
    assert!(e.to_string().contains("was revoked"), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn the_three_refusals_say_different_things() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let v2 = vendor(&db.state, &robert, "Acme Two").await;

    // No sender for the source at all.
    let (key, _auth, _) = sender(&db, std::slice::from_ref(&v1)).await;
    let no_sender = commit(
        &db.state,
        &agent("other-key"),
        "po.upsert",
        json!({
            "vendor_id": v1, "po_number": "PO-X", "external_source": "other-source",
            "external_id": "x-1", "authorized_cents": 10_000,
            "lines": [{ "description": "Service", "amount_cents": 10_000 }],
        }),
    )
    .await
    .unwrap_err();
    assert!(
        no_sender.to_string().contains("no system is authorized"),
        "{no_sender}"
    );
    assert!(
        no_sender.to_string().contains("Settings > Purchase orders"),
        "{no_sender}"
    );

    // A different key holds the sender: the existing message, no marker.
    let stranger_id = db
        .state
        .store
        .insert_api_key(
            DEFAULT_ORG,
            SOURCE,
            ActorKind::Agent,
            &payvy_server::hash_key(&format!("{SOURCE}-stranger-{}", Uuid::new_v4())),
        )
        .await
        .unwrap();
    let e = commit(
        &db.state,
        &agent(SOURCE).with_key(stranger_id),
        "po.upsert",
        upsert(&v1, "PO-Y", "y-1", 10_000),
    )
    .await
    .unwrap_err();
    assert_eq!(
        e.to_string(),
        "po_source: only the authorized key can create a purchase order for this source"
    );

    // The right key, a vendor missing from its list: the marker case.
    let e = commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&v2, "PO-Z", "z-1", 10_000),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().starts_with("po_source_vendor:"), "{e}");
    assert!(!e.to_string().contains("only the authorized key"), "{e}");

    // source_authorize now names the vendor too.
    let e = commit(
        &db.state,
        &robert,
        "po.source_authorize",
        json!({
            "source": SOURCE, "key_id": stranger_id, "vendor_ids": [v1],
            "max_cents": 500_000, "owner": "robert",
        }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("Acme One"), "{e}");
    assert!(
        e.to_string()
            .contains("add vendors to the existing authorization"),
        "{e}"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_revoked_key_refuses_add_and_remove() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let v2 = vendor(&db.state, &robert, "Acme Two").await;
    let (_key, auth, key_id) = sender(&db, &[v1.clone(), v2.clone()]).await;
    commit(
        &db.state,
        &robert,
        "agent_key.revoke",
        json!({ "id": key_id }),
    )
    .await
    .unwrap();

    let e = add_vendors(&db, &auth, &[&v1]).await.unwrap_err();
    assert!(
        e.to_string().contains("agent key on the authorization")
            && e.to_string().contains("was revoked"),
        "{e}"
    );
    let e = remove_vendors(&db, &robert, &auth, &[&v2])
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("agent key on the authorization")
            && e.to_string().contains("was revoked"),
        "{e}"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_removal_in_flight_blocks_the_feed_check_until_it_commits() {
    use std::time::Duration;

    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let v2 = vendor(&db.state, &robert, "Acme Two").await;
    let (_key, auth, key_id) = sender(&db, &[v1, v2.clone()]).await;
    let auth_id = Uuid::parse_str(&auth).unwrap();
    let v2_id = Uuid::parse_str(&v2).unwrap();

    // T1: locks the authorization and deletes the vendor row, uncommitted.
    let mut hold = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    payvy_store::purchase_orders::lock_source_auth(&mut hold, auth_id)
        .await
        .unwrap();
    payvy_store::purchase_orders::remove_auth_vendors(&mut hold, auth_id, &[v2_id])
        .await
        .unwrap();

    // T2: the feed check for that vendor blocks on the authorization lock.
    let state = db.state.clone();
    let mut up = tokio::spawn(async move {
        let actor = agent(SOURCE).with_key(key_id);
        commit(
            &state,
            &actor,
            "po.upsert",
            upsert(&v2, "PO-RACE", "race-1", 10_000),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(400), &mut up)
            .await
            .is_err(),
        "the upsert must wait while the removal holds the authorization"
    );

    // T1 commits: the membership read after the lock sees the removal, so
    // the refused vendor case answers, and no PO is created.
    hold.commit().await.unwrap();
    let e = up.await.unwrap().unwrap_err();
    assert!(e.to_string().starts_with("po_source_vendor:"), "{e}");
    assert!(e.to_string().contains("Acme Two"), "{e}");
    let list = commit(&db.state, &robert, "po.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["purchase_orders"], json!([]));
    db.drop().await;
}

#[tokio::test]
async fn a_refusal_never_names_another_companys_vendor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v1 = vendor(&db.state, &robert, "Acme One").await;
    let (key, _auth, _) = sender(&db, &[v1]).await;

    // A vendor id from another company is simply not found here; the
    // refusal that comes back cannot carry its name.
    let other = db.add_org().await;
    let foreign = Uuid::new_v4(); // a vendor id this company cannot see
    let outsider = Actor::administrator(other, "outsider");
    commit(
        &db.state,
        &outsider,
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let e = commit(
        &db.state,
        &outsider,
        "po.source_add_vendors",
        json!({ "authorization_id": Uuid::new_v4(), "vendor_ids": [foreign] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let e = commit(
        &db.state,
        &key,
        "po.upsert",
        upsert(&foreign.to_string(), "PO-F", "f-1", 10_000),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.drop().await;
}
