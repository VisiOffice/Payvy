use super::{Link, card_client, card_connection, link_known};
use crate::commands::provider::{Capability, Provider};
use crate::commands::{CommandError, Cx, airwallex, bank};
use payvy_pay::{
    BankError, Card,
    cards::{CardLimit, CreateCardRequest, LimitInterval, ManagedCard},
    mercury_cards::CardKind,
};
use payvy_store::{self as store, BankConnection, Vendor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    vendor_id: Uuid,
    #[serde(default)]
    connection_id: Option<Uuid>,
    #[serde(default)]
    user_id: Option<Uuid>,
    #[serde(default)]
    kind: Option<CardKind>,
    #[serde(default)]
    account_id: Option<Uuid>,
    #[serde(default)]
    cardholder_id: Option<String>,
    #[serde(default)]
    po_ids: Vec<Uuid>,
    #[serde(default)]
    site_ids: Vec<Uuid>,
}

impl Issue {
    fn link(&self, card_id: &str, connection_id: Uuid) -> Link {
        Link {
            vendor_id: self.vendor_id,
            connection_id: Some(connection_id),
            card_id: card_id.into(),
            issue_attempt_id: None,
            reason: Some("Card issued through Payvy".into()),
            charges_from: None,
            po_ids: Some(self.po_ids.clone()),
            site_ids: Some(self.site_ids.clone()),
        }
    }
}

pub(super) async fn lock(cx: &mut Cx<'_>) -> Result<(), CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    Ok(())
}

async fn resolve_airwallex_cardholder(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    requested: Option<&str>,
) -> Result<String, CommandError> {
    let client = airwallex::client(cx, c).await?;
    if let Some(id) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let holder = client.get_cardholder(id).await?;
        if !holder.is_ready_delegate() {
            return Err(CommandError::Conflict(format!(
                "Airwallex cardholder {id} is {} ({}); issuing requires a READY DELEGATE cardholder",
                holder.status, holder.kind
            )));
        }
        return Ok(holder.cardholder_id);
    }
    if let Some(stored) = store::airwallex::get(&mut cx.tx, c.id)
        .await?
        .and_then(|d| d.delegate_cardholder_id)
        && let Ok(holder) = client.get_cardholder(&stored).await
        && holder.is_ready_delegate()
    {
        return Ok(holder.cardholder_id);
    }
    let ready = client
        .list_cardholders()
        .await?
        .into_iter()
        .find(|h| h.is_ready_delegate());
    match ready {
        Some(h) => Ok(h.cardholder_id),
        None => Err(CommandError::Conflict(
            "No READY DELEGATE cardholder was found on this Airwallex connection. Create one with bank.create_cardholder first.".into(),
        )),
    }
}

pub async fn issue(cx: &mut Cx<'_>, mut input: Issue) -> Result<Value, CommandError> {
    lock(cx).await?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let c = card_connection(cx, input.connection_id).await?;
    let provider = Provider::of(&c)?;
    if store::cards::pending_issue(&mut cx.tx, vendor.id, c.id)
        .await?
        .is_some()
    {
        return Err(CommandError::Conflict(format!(
            "A card issue is uncertain. Check {} and recover the card before issuing another for this vendor.",
            provider.name()
        )));
    }

    // Validate provider-specific inputs and prepare preview metadata.
    let (sample_kind, preview_extra) = match provider {
        Provider::Mercury => {
            let user_id = input.user_id.ok_or_else(|| {
                CommandError::Invalid("Choose a Mercury cardholder (user_id)".into())
            })?;
            let kind = input.kind.ok_or_else(|| {
                CommandError::Invalid("Choose a card kind (debit or credit)".into())
            })?;
            let mercury = bank::mercury(cx, &c, Capability::Cards)?;
            if kind == CardKind::Debit {
                let account = input.account_id.ok_or_else(|| {
                    CommandError::Invalid(
                        "Choose a Mercury checking account for the debit card".into(),
                    )
                })?;
                if !mercury
                    .card_checking_accounts()
                    .await?
                    .iter()
                    .any(|a| a.id == account)
                {
                    return Err(CommandError::Invalid(
                        "Choose an active Mercury checking account for the debit card".into(),
                    ));
                }
            }
            let holder = mercury
                .list_card_holders()
                .await?
                .into_iter()
                .find(|h| h.user_id == user_id)
                .ok_or(CommandError::NotFound("Mercury cardholder"))?;
            let kind_str = match kind {
                CardKind::Debit => "debit",
                CardKind::Credit => "credit",
            };
            (
                kind_str,
                json!({
                    "provider": "mercury",
                    "connection_id": c.id,
                    "holder": holder,
                    "kind": kind,
                    "account_id": input.account_id,
                    "interval": "yearly",
                }),
            )
        }
        Provider::Airwallex => {
            let holder_id =
                resolve_airwallex_cardholder(cx, &c, input.cardholder_id.as_deref()).await?;
            input.cardholder_id = Some(holder_id.clone());
            if !cx.preview {
                store::airwallex::set_delegate_cardholder(&mut cx.tx, c.id, &holder_id).await?;
            }
            (
                "debit",
                json!({
                    "provider": "airwallex",
                    "connection_id": c.id,
                    "cardholder_id": holder_id,
                    "interval": "all_time",
                }),
            )
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(Capability::Cards));
        }
    };

    let mut names = vec![vendor.name.clone()];
    let mut sites = input.site_ids.clone();
    sites.sort_unstable();
    sites.dedup();
    for site_id in sites {
        let site = store::sites::get(&mut cx.tx, site_id)
            .await?
            .filter(|s| s.vendor_id == vendor.id && s.retired_at.is_none())
            .ok_or(CommandError::NotFound("live vendor site"))?;
        names.push(site.name);
    }
    let nickname = names.join(" · ");
    let attempt = Uuid::new_v4();
    // Exercise the real linking and released-bill route checks before issuing at
    // the bank. Roll back the simulated row and event before the issue checkpoint.
    let sample = Card {
        id: attempt.to_string(),
        last_four: "".into(),
        nickname: Some(nickname.clone()),
        name_on_card: None,
        kind: sample_kind.into(),
        status: "active".into(),
        card_type: Some("virtual".into()),
    };
    let event_count = cx.events.len();
    store::cards::start_link_preview(&mut cx.tx).await?;
    link_known(
        cx,
        input.link(&sample.id, c.id),
        &vendor,
        &c,
        &sample,
        "per_bill",
    )
    .await?;
    store::cards::rollback_link_preview(&mut cx.tx).await?;
    cx.events.truncate(event_count);
    if cx.preview {
        let replaces = if input.po_ids.is_empty() && input.site_ids.is_empty() {
            store::cards::general_vendor_card(&mut cx.tx, vendor.id)
                .await?
                .map(|card| card.last_four)
        } else {
            None
        };
        let mut out = json!({
            "nickname": nickname,
            "replaces_last_four": replaces,
            "site_ids": input.site_ids,
            "po_ids": input.po_ids,
            "limit_cents": 0,
        });
        if let (Some(dst), Some(src)) = (out.as_object_mut(), preview_extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        return Ok(out);
    }

    store::cards::start_issue(
        &mut cx.tx,
        cx.org,
        attempt,
        vendor.id,
        c.id,
        &serde_json::to_value(&input).map_err(anyhow::Error::from)?,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "card.issue_started",
        vendor.id,
        json!({"attempt_id": attempt, "state": "unknown", "nickname": nickname, "provider": provider.as_str()}),
    )
    .await?;
    let next = cx.store.begin(cx.org).await?;
    std::mem::replace(&mut cx.tx, next)
        .commit()
        .await
        .map_err(anyhow::Error::from)?;

    store::cards::funding::lock_mode_change(&mut cx.tx, cx.org).await?;
    lock(cx).await?;
    if store::live_paying_connection_by_id(&mut cx.tx, c.id)
        .await?
        .is_none()
    {
        return Err(CommandError::Conflict(format!(
            "The {} connection changed before issuance",
            provider.name()
        )));
    }
    if store::cards::pending_issue(&mut cx.tx, vendor.id, c.id)
        .await?
        .is_none_or(|(id, _)| id != attempt)
    {
        return Err(CommandError::Conflict(
            "This card issue was already resolved".into(),
        ));
    }

    let client = card_client(cx, &c).await?;
    let attempt_key = attempt.to_string();
    let vendor_str = vendor.id.to_string();
    let create_req = match provider {
        Provider::Mercury => CreateCardRequest::Mercury {
            holder: input.user_id.expect("validated above"),
            kind: input.kind.expect("validated above"),
            account: input.account_id,
            nickname: &nickname,
        },
        Provider::Airwallex => CreateCardRequest::Airwallex {
            request_id: &attempt_key,
            cardholder_id: input.cardholder_id.as_deref().expect("resolved above"),
            created_by: &cx.actor.name,
            nickname: &nickname,
            vendor_id: &vendor_str,
        },
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(Capability::Cards));
        }
    };

    match client.create_card(create_req).await {
        Ok(card) => finish(cx, attempt, &input, &vendor, &c, card).await,
        Err(BankError::Unclear(_)) => Ok(json!({
            "attempt_id": attempt,
            "state": "unknown",
            "next": format!(
                "Check {}. If it created the card, select it with vendor.link_card and this attempt ID.",
                provider.name()
            ),
        })),
        Err(BankError::Refused(_) | BankError::Unauthorized(_)) => {
            store::cards::finish_issue(&mut cx.tx, attempt, None).await?;
            cx.emit(
                "card.issue_failed",
                vendor.id,
                json!({"attempt_id": attempt}),
            )
            .await?;
            Ok(json!({
                "attempt_id": attempt,
                "state": "failed",
                "next": format!(
                    "{} refused the card. Check the chosen cardholder and API permissions.",
                    provider.name()
                ),
            }))
        }
    }
}

pub(super) async fn recover(
    cx: &mut Cx<'_>,
    id: Uuid,
    vendor: &Vendor,
    c: &BankConnection,
    card_id: &str,
) -> Result<Value, CommandError> {
    store::cards::funding::lock_mode_change(&mut cx.tx, cx.org).await?;
    lock(cx).await?;
    let (pending, scope) = store::cards::pending_issue(&mut cx.tx, vendor.id, c.id)
        .await?
        .filter(|(p, _)| *p == id)
        .ok_or(CommandError::NotFound("uncertain card issue"))?;
    let input: Issue = serde_json::from_value(scope).map_err(anyhow::Error::from)?;
    let provider = Provider::of(c)?;
    let client = card_client(cx, c).await?;
    let card = client.get_card(card_id).await?;
    match provider {
        Provider::Mercury => {
            if input.kind.is_some_and(|k| card.kind != Some(k))
                || input
                    .user_id
                    .is_some_and(|u| card.holder_id != u.to_string())
                || input
                    .account_id
                    .is_some_and(|a| card.account_id.as_deref() != Some(&a.to_string()))
            {
                return Err(CommandError::Conflict(
                    "The selected card does not match the original cardholder, kind and funding account".into(),
                ));
            }
        }
        Provider::Airwallex => {
            if input
                .cardholder_id
                .as_deref()
                .is_some_and(|h| card.holder_id != h)
            {
                return Err(CommandError::Conflict(
                    "The selected Airwallex card does not match the original delegate cardholder"
                        .into(),
                ));
            }
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(Capability::Cards));
        }
    }
    finish(cx, pending, &input, vendor, c, card).await
}

async fn finish(
    cx: &mut Cx<'_>,
    id: Uuid,
    input: &Issue,
    vendor: &Vendor,
    c: &BankConnection,
    managed: ManagedCard,
) -> Result<Value, CommandError> {
    let provider = Provider::of(c)?;
    let (interval_str, next_msg) = match provider {
        Provider::Mercury => {
            // An attempt recorded before a deploy may have been issued with a
            // zero daily limit; either zero limit is safe, and the next sync
            // converts it to yearly.
            if managed.limit.amount_cents != 0
                || !matches!(
                    managed.limit.interval,
                    LimitInterval::Daily | LimitInterval::Yearly
                )
                || managed.card.status != "active"
            {
                return Err(CommandError::Conflict(
                    "The issued card must be active with a zero daily or yearly limit in Mercury"
                        .into(),
                ));
            }
            (
                "yearly",
                "Give the vendor the card details from the Mercury app.",
            )
        }
        Provider::Airwallex => {
            if managed.limit
                != (CardLimit {
                    amount_cents: 0,
                    interval: LimitInterval::AllTime,
                })
                || managed.card.status != "active"
            {
                return Err(CommandError::Conflict(
                    "The issued card must be active with a zero all-time limit in Airwallex".into(),
                ));
            }
            (
                "all_time",
                "Give the vendor the card details from the Airwallex app.",
            )
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(Capability::Cards));
        }
    };
    let linked = link_known(
        cx,
        input.link(&managed.card.id, c.id),
        vendor,
        c,
        &managed.card,
        "per_bill",
    )
    .await?;
    let card_id =
        serde_json::from_value(linked["card"]["id"].clone()).map_err(anyhow::Error::from)?;
    let initial = store::cards::funding::Attempt {
        id: Uuid::new_v4(),
        vendor_card_id: card_id,
        bill_id: None,
        purpose: "issue".into(),
        old_target: 0,
        new_target: 0,
        state: "applied".into(),
        created_at: cx.now,
    };
    store::cards::funding::record(&mut cx.tx, cx.org, &initial, interval_str, &cx.actor.name)
        .await?;
    store::cards::finish_issue(&mut cx.tx, id, Some(card_id)).await?;
    cx.emit(
        "card.issued",
        vendor.id,
        json!({
            "attempt_id": id,
            "vendor_card_id": card_id,
            "last_four": managed.card.last_four,
            "limit_cents": 0,
            "interval": interval_str,
            "provider": provider.as_str(),
        }),
    )
    .await?;
    Ok(json!({
        "attempt_id": id,
        "state": "applied",
        "card": linked["card"],
        "next": next_msg,
    }))
}
