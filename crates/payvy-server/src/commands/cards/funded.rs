use super::{Link, link_known, mercury_connection};
use crate::commands::provider::Capability;
use crate::commands::{CommandError, Cx, bank};
use payvy_pay::{
    BankError, Card,
    mercury_cards::{CardKind, ControlledCard, Interval},
};
use payvy_store::{self as store, BankConnection, Vendor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Issue {
    vendor_id: Uuid,
    user_id: Uuid,
    kind: CardKind,
    account_id: Option<Uuid>,
    #[serde(default)]
    po_ids: Vec<Uuid>,
    #[serde(default)]
    site_ids: Vec<Uuid>,
}

impl Issue {
    fn link(&self, card_id: &str) -> Link {
        Link {
            vendor_id: self.vendor_id,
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

pub async fn issue(cx: &mut Cx<'_>, input: Issue) -> Result<Value, CommandError> {
    lock(cx).await?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let c = mercury_connection(cx).await?;
    let client = bank::mercury(cx, &c, Capability::Cards)?;
    if store::cards::pending_issue(&mut cx.tx, vendor.id, c.id)
        .await?
        .is_some()
    {
        return Err(CommandError::Conflict("A card issue is uncertain. Check Mercury and recover the card before issuing another for this vendor.".into()));
    }
    if input.kind == CardKind::Debit {
        let account = input.account_id.ok_or_else(|| {
            CommandError::Invalid("Choose a Mercury checking account for the debit card".into())
        })?;
        if !client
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
    let holder = client
        .list_card_holders()
        .await?
        .into_iter()
        .find(|h| h.user_id == input.user_id)
        .ok_or(CommandError::NotFound("Mercury cardholder"))?;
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
    // Mercury. Roll back the simulated row and event before the issue checkpoint.
    let sample = Card {
        id: attempt.to_string(),
        last_four: "".into(),
        nickname: Some(nickname.clone()),
        name_on_card: None,
        kind: match input.kind {
            CardKind::Debit => "debit",
            CardKind::Credit => "credit",
        }
        .into(),
        status: "active".into(),
        card_type: Some("virtual".into()),
    };
    let event_count = cx.events.len();
    store::cards::start_link_preview(&mut cx.tx).await?;
    link_known(cx, input.link(&sample.id), &vendor, &c, &sample, "per_bill").await?;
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
        return Ok(
            json!({"nickname":nickname,"replaces_last_four":replaces,"holder":holder,"kind":input.kind,"account_id":input.account_id,"site_ids":input.site_ids,"po_ids":input.po_ids,"limit_cents":0,"interval":"yearly"}),
        );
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
        json!({"attempt_id":attempt,"state":"unknown","nickname":nickname}),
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
        return Err(CommandError::Conflict(
            "The Mercury connection changed before issuance".into(),
        ));
    }
    if store::cards::pending_issue(&mut cx.tx, vendor.id, c.id)
        .await?
        .is_none_or(|(id, _)| id != attempt)
    {
        return Err(CommandError::Conflict(
            "This card issue was already resolved".into(),
        ));
    }
    match client
        .create_card(input.user_id, input.kind, input.account_id, &nickname)
        .await
    {
        Ok(card) => finish(cx, attempt, &input, &vendor, &c, card).await,
        Err(BankError::Unclear(_)) => Ok(
            json!({"attempt_id":attempt,"state":"unknown","next":"Check Mercury. If it created the card, select it with vendor.link_card and this attempt ID."}),
        ),
        Err(BankError::Refused(_) | BankError::Unauthorized(_)) => {
            store::cards::finish_issue(&mut cx.tx, attempt, None).await?;
            cx.emit(
                "card.issue_failed",
                vendor.id,
                json!({"attempt_id":attempt}),
            )
            .await?;
            Ok(
                json!({"attempt_id":attempt,"state":"failed","next":"Mercury refused the card. Check the chosen account and cardholder, and the token’s permissions."}),
            )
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
    let card = bank::mercury(cx, c, Capability::Cards)?
        .get_card(card_id)
        .await?;
    if card.kind != input.kind
        || card.holder != input.user_id
        || input.account_id.is_some_and(|id| id != card.account_id)
    {
        return Err(CommandError::Conflict(
            "The selected card does not match the original cardholder, kind and funding account"
                .into(),
        ));
    }
    finish(cx, pending, &input, vendor, c, card).await
}

async fn finish(
    cx: &mut Cx<'_>,
    id: Uuid,
    input: &Issue,
    vendor: &Vendor,
    c: &BankConnection,
    controlled: ControlledCard,
) -> Result<Value, CommandError> {
    // An attempt recorded before a deploy may have been issued with a
    // zero daily limit; either zero limit is safe, and the next sync
    // converts it to yearly.
    if controlled.limit.amount_cents != 0
        || !matches!(
            controlled.limit.interval,
            Interval::Daily | Interval::Yearly
        )
        || controlled.card.status != "active"
    {
        return Err(CommandError::Conflict(
            "The issued card must be active with a zero daily or yearly limit in Mercury".into(),
        ));
    }
    let linked = link_known(
        cx,
        input.link(&controlled.card.id),
        vendor,
        c,
        &controlled.card,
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
    store::cards::funding::record(&mut cx.tx, cx.org, &initial, "yearly", &cx.actor.name).await?;
    store::cards::finish_issue(&mut cx.tx, id, Some(card_id)).await?;
    cx.emit("card.issued",vendor.id,json!({"attempt_id":id,"vendor_card_id":card_id,"last_four":controlled.card.last_four,"limit_cents":0,"interval":"yearly"})).await?;
    Ok(
        json!({"attempt_id":id,"state":"applied","card":linked["card"],"next":"Give the vendor the card details from the Mercury app."}),
    )
}
