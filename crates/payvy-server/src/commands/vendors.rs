use payvy_store::{self as store, ActorKind};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, requests, text, workflows};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    name: String,
    email: Option<String>,
    terms_days: Option<i32>,
    custom: Option<Value>,
}

pub async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    let name = text(Some(input.name))
        .ok_or_else(|| CommandError::Invalid("name can't be empty".into()))?;
    if input.terms_days.is_some_and(|d| !(0..=365).contains(&d)) {
        return Err(CommandError::Invalid("terms_days is 0 to 365".into()));
    }
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let custom_outcome = super::custom_fields::validate_write(
        cx,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        &json!({}),
        input.custom.as_ref(),
    )?;
    let mut v = store::insert_vendor(
        &mut cx.tx,
        cx.org,
        &name,
        text(input.email).as_deref(),
        input.terms_days,
    )
    .await?;
    if custom_outcome.changed {
        store::custom_fields::set_vendor_custom(&mut cx.tx, v.id, &custom_outcome.merged).await?;
        v.custom = custom_outcome.merged;
    }
    let mut created_payload = json!({ "vendor_id": v.id, "name": v.name });
    if !custom_outcome.after.is_empty() {
        created_payload["custom"] = Value::Object(custom_outcome.after);
    }
    cx.emit("vendor.created", v.id, created_payload).await?;
    let mut out = json!(v);
    super::custom_fields::attach_read_fields(
        &mut out,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        &v.custom,
        false,
    );
    Ok(out)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    q: Option<String>,
    custom: Option<Value>,
}

/// Every vendor, with company-wide access. A Vendor owner alone sees only
/// the vendors they own, and only what isn't the company's business: no
/// open bill totals or workflow details.
pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let slots = super::custom_fields::parse_filter(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        input.custom.as_ref(),
    )?;
    let text_keys = payvy_domain::custom_fields::text_keys_for(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
    );
    let q = text(input.q);
    if !requests::company_wide(cx) {
        let mine = store::vendors_owned_by_filtered(
            &mut cx.tx,
            &cx.actor.name,
            q.as_deref(),
            &text_keys,
            &slots,
        )
        .await?;
        let mine_ids: Vec<Uuid> = mine.iter().map(|v| v.id).collect();
        let groups_map = store::vendor_groups::groups_for_vendors(&mut cx.tx, &mine_ids).await?;
        let mut out = Vec::new();
        for v in mine {
            let setup = payment_setup(cx, v.id).await?;
            let mut row = owner_summary(&v, setup);
            row["groups"] = json!(groups_map.get(&v.id).cloned().unwrap_or_default());
            super::custom_fields::attach_read_fields(
                &mut row,
                &cf_defs,
                payvy_domain::custom_fields::EntityKind::Vendor,
                &v.custom,
                false,
            );
            out.push(row);
        }
        return Ok(json!({ "vendors": out, "scope": "owned" }));
    }
    let rows = store::list_vendors_filtered(&mut cx.tx, q.as_deref(), &text_keys, &slots).await?;
    let vendor_ids: Vec<Uuid> = rows.iter().map(|s| s.vendor.id).collect();
    let groups_map = store::vendor_groups::groups_for_vendors(&mut cx.tx, &vendor_ids).await?;
    let vendors: Vec<Value> = rows
        .into_iter()
        .map(|s| {
            let vid = s.vendor.id;
            let raw_custom = s.vendor.custom.clone();
            let mut row = json!(s);
            row["groups"] = json!(groups_map.get(&vid).cloned().unwrap_or_default());
            super::custom_fields::attach_read_fields(
                &mut row,
                &cf_defs,
                payvy_domain::custom_fields::EntityKind::Vendor,
                &raw_custom,
                false,
            );
            row
        })
        .collect();
    Ok(json!({ "vendors": vendors, "scope": "company" }))
}

/// What a Vendor owner may see of their vendor.
fn owner_summary(v: &store::Vendor, payment_setup: &str) -> Value {
    json!({ "id": v.id, "name": v.name, "email": v.email, "terms_days": v.terms_days,
            "owner_actor": v.owner_actor, "payment_setup": payment_setup })
}

/// Whether the vendor can be paid: an accepted payee (`ready`), an
/// invitation out (`invite_pending`), or neither (`not_set`).
async fn payment_setup(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<&'static str, CommandError> {
    if !store::active_payees(&mut cx.tx, vendor_id)
        .await?
        .is_empty()
    {
        return Ok("ready");
    }
    let invites = store::vendor_payee_invites(&mut cx.tx, vendor_id).await?;
    // An invitation is out until the vendor finishes it and a person
    // accepts the payee it proposes.
    Ok(
        if invites
            .iter()
            .any(|i| matches!(i.status.as_str(), "unknown" | "created" | "completed"))
        {
            "invite_pending"
        } else {
            "not_set"
        },
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payments {
    vendor_id: Uuid,
    limit: Option<i64>,
}

/// Everything recorded as paid to a vendor, however it was paid.
pub async fn payments(cx: &mut Cx<'_>, input: Payments) -> Result<Value, CommandError> {
    let v = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let limit = input.limit.unwrap_or(200).clamp(1, 500);
    Ok(json!({ "payments": store::vendor_payments(&mut cx.tx, v.id, limit).await? }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    vendor_id: Uuid,
}

pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    // Another owner's vendor is "not found", so ids can't be probed.
    let v = requests::visible_vendor(cx, input.vendor_id).await?;
    let unapplied = store::credits::unapplied_total(&mut cx.tx, v.id).await?;
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let vendor_groups = store::vendor_groups::groups_for_vendor(&mut cx.tx, v.id).await?;
    if !requests::company_wide(cx) {
        let setup = payment_setup(cx, v.id).await?;
        let extras = requests::vendor_extras(cx, v.id).await?;
        let doc_summary = super::vendor_documents::vendor_summary(cx, v.id, false).await?;
        let mut summary = owner_summary(&v, setup);
        summary["groups"] = json!(vendor_groups);
        super::custom_fields::attach_read_fields(
            &mut summary,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Vendor,
            &v.custom,
            false,
        );
        let mut out = json!({ "vendor": summary, "groups": vendor_groups, "unapplied_credit_cents": unapplied, "documents": doc_summary["documents"],
                              "document_requests": doc_summary["document_requests"],
                              "document_expiry": doc_summary["document_expiry"],
                              "requests": extras["requests"], "scope": "owned" });
        super::custom_fields::attach_read_fields(
            &mut out,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Vendor,
            &v.custom,
            false,
        );
        return Ok(out);
    }
    let extras = requests::vendor_extras(cx, v.id).await?;
    let doc_summary = super::vendor_documents::vendor_summary(cx, v.id, true).await?;
    let accounts = store::vendor_accounts(&mut cx.tx, v.id).await?;
    let workflow = workflows::current(cx, Some(v.id)).await?;
    let payees = store::vendor_payees(&mut cx.tx, v.id).await?;
    let accepters = super::bank::payee_accepters(cx).await?;
    let banks_live = store::live_paying_connections(&mut cx.tx).await?;
    let preferred = store::vendor_preferred_connection(&mut cx.tx, v.id).await?;
    let mut payee_views: Vec<Value> = Vec::with_capacity(payees.len());
    for p in payees {
        let is_current = banks_live.iter().any(|c| c.id == p.connection_id);
        let mut value = super::bank::payee_view(cx, &p, &accepters);
        value["is_current_connection"] = json!(is_current);
        if p.status == "proposed" {
            value["change_notice_to"] =
                json!(super::portal_payee::notice_recipients(cx, &p).await?);
        }
        payee_views.push(value);
    }
    // Payees grouped by paying bank (#242): one accepted payee per bank,
    // and the proposals waiting there.
    let mut banks: Vec<Value> = Vec::with_capacity(banks_live.len());
    for c in &banks_live {
        let p = super::provider::Provider::of(c)?;
        let here: Vec<&Value> = payee_views
            .iter()
            .filter(|x| x["connection_id"] == c.id.to_string())
            .collect();
        banks.push(json!({
            "connection_id": c.id, "provider": c.provider, "provider_name": p.name(),
            "account_name": c.account_name, "is_default": c.is_default,
            "is_preferred": preferred == Some(c.id),
            "can_pay": p.can(super::provider::Capability::Pay),
            "can_cards": p.can(super::provider::Capability::Cards),
            "payee": here.iter().find(|x| x["status"] == "active"),
            "proposals": here.iter().filter(|x| x["status"] == "proposed").collect::<Vec<_>>(),
        }));
    }
    let payees = payee_views;
    let card = super::cards::on_file(cx, v.id).await?;
    let (od_count, od_total) = store::open_dispute_totals(&mut cx.tx, v.id).await?;
    let open_disputes = json!({ "count": od_count, "total_cents": od_total });
    let mut cards_list = Vec::new();
    for k in store::cards::active_vendor_cards(&mut cx.tx, v.id).await? {
        cards_list.push(super::cards::described_card(cx, &k).await?);
    }
    let raw_charges = store::cards::list_charges(&mut cx.tx, Some(v.id), false, 20).await?;
    let card_charges: Vec<Value> = super::cards::described_charges(cx, raw_charges).await?;
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let auto_pay_limit = json!({
        "own_cents": limits.vendors.get(&v.id),
        "in_force": limits.for_vendor(v.id),
        "company_cents": payvy_domain::workflow::AutoPayLimit::effective(limits.company, None).cents,
    });
    let field_examples =
        store::purchase_orders::list_live_vendor_field_examples(&mut cx.tx, v.id).await?;
    // An uncertain card issue on any live bank that issues cards.
    let mut pending_card_issue = None;
    let mut pending_card_issue_bank = None;
    if cx.can("vendor.link_card") {
        for c in &banks_live {
            if let Some((id, _)) = store::cards::pending_issue(&mut cx.tx, v.id, c.id).await? {
                let p = super::provider::Provider::of(c)?;
                pending_card_issue = Some(id);
                pending_card_issue_bank = Some(json!({
                    "connection_id": c.id,
                    "provider": p.as_str(),
                    "provider_name": p.name(),
                }));
                break;
            }
        }
    }
    let page_rules = store::active_vendor_page_rules(&mut cx.tx, v.id).await?;
    let markers = store::list_vendor_markers(&mut cx.tx, Some(v.id), false).await?;
    let mut vendor_json = json!(v);
    vendor_json["groups"] = json!(vendor_groups);
    super::custom_fields::attach_read_fields(
        &mut vendor_json,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        &v.custom,
        false,
    );
    let mut out = json!({ "vendor": vendor_json, "groups": vendor_groups, "accounts": accounts, "markers": markers, "workflow": workflow, "payees": payees,
               "banks": banks, "preferred_connection_id": preferred, "payee_invites": store::vendor_payee_invites(&mut cx.tx, v.id).await?, "auto_pay_limit": auto_pay_limit,
               "card": card.as_ref().map(super::cards::shown), "cards": cards_list, "pending_card_issue":pending_card_issue, "pending_card_issue_bank": pending_card_issue_bank, "card_charges": card_charges,
               "open_disputes": open_disputes, "unapplied_credit_cents": unapplied, "field_examples": field_examples, "page_rules": page_rules,
               "documents": doc_summary["documents"], "document_requests": doc_summary["document_requests"],
               "document_expiry": doc_summary["document_expiry"], "tax_id": doc_summary["tax_id"],
               "requests": extras["requests"], "scope": "company" });
    out["portal_payment_details"] = json!(
        store::portal_payment_details::for_vendor(&mut cx.tx, v.id, 20)
            .await?
            .iter()
            .map(super::portal_payee::company_view)
            .collect::<Vec<_>>()
    );
    super::custom_fields::attach_read_fields(
        &mut out,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        &v.custom,
        false,
    );
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddAccount {
    vendor_id: Uuid,
    account_number: String,
    location: Option<String>,
}

pub async fn add_account(cx: &mut Cx<'_>, input: AddAccount) -> Result<Value, CommandError> {
    store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let number = text(Some(input.account_number))
        .ok_or_else(|| CommandError::Invalid("account_number can't be empty".into()))?;
    let account = store::insert_vendor_account(
        &mut cx.tx,
        cx.org,
        input.vendor_id,
        &number,
        text(input.location).as_deref(),
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!("this vendor already has account number {number}"))
    })?;
    cx.emit(
        "vendor.account_added",
        input.vendor_id,
        json!({ "vendor_id": input.vendor_id, "account_number": account.account_number, "location": account.location }),
    )
    .await?;
    Ok(json!(account))
}

/// Remember the reading's account only when this company has no owner for
/// its matching key. A manual vendor.add_account retains its own duplicate rules.
pub(super) async fn remember_account(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
    number: &str,
) -> Result<bool, CommandError> {
    let key = payvy_domain::bills::invoice_key(number);
    if key.is_empty() {
        return Err(CommandError::Invalid(
            "the reading has no usable account number".into(),
        ));
    }
    store::lock_vendor_account(&mut cx.tx, cx.org, number).await?;
    let candidates = store::vendor_candidates(&mut cx.tx).await?;
    let mut already_on_file = false;
    for vendor in candidates.iter().filter(|v| v.has_account_key(&key)) {
        if vendor.id != vendor_id {
            return Err(CommandError::Conflict(format!(
                "Account {number} is already on file for {}",
                vendor.name
            )));
        }
        already_on_file = true;
    }
    if already_on_file {
        return Ok(false);
    }
    add_account(
        cx,
        AddAccount {
            vendor_id,
            account_number: number.into(),
            location: None,
        },
    )
    .await?;
    Ok(true)
}

/// Tells a field left out (keep it) from one sent as null (clear it).
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    vendor_id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    email: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    terms_days: Option<Option<i32>>,
    #[serde(default, deserialize_with = "present")]
    owner_actor: Option<Option<String>>,
    custom: Option<Value>,
}

/// Changes a vendor's name, email or payment terms. Name and email decide
/// which vendor an incoming invoice matches, and email is where payment-detail
/// invitations go, so only a person changes those; an agent may change terms.
pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let current = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let name = match input.name {
        Some(n) => {
            text(Some(n)).ok_or_else(|| CommandError::Invalid("name can't be empty".into()))?
        }
        None => current.name.clone(),
    };
    let email = match input.email {
        Some(e) => text(e),
        None => current.email.clone(),
    };
    if let Some(e) = &email
        && (!e.contains('@') || e.contains(char::is_whitespace))
    {
        return Err(CommandError::Invalid(format!("{e} isn't an email address")));
    }
    let terms_days = input.terms_days.unwrap_or(current.terms_days);
    if terms_days.is_some_and(|d| !(0..=365).contains(&d)) {
        return Err(CommandError::Invalid("terms_days is 0 to 365".into()));
    }
    let owner = match input.owner_actor {
        Some(o) => text(o),
        None => current.owner_actor.clone(),
    };
    if let Some(o) = &owner
        && owner != current.owner_actor
        && !store::requests::people_names(&mut cx.tx, cx.org)
            .await?
            .iter()
            .any(|(actor, _)| actor == o)
    {
        return Err(CommandError::Invalid(format!(
            "{o} isn't a person in this company"
        )));
    }

    let mut changes = serde_json::Map::new();
    if name != current.name {
        changes.insert("name".into(), json!({ "from": current.name, "to": name }));
    }
    if email != current.email {
        changes.insert(
            "email".into(),
            json!({ "from": current.email, "to": email }),
        );
    }
    if terms_days != current.terms_days {
        changes.insert(
            "terms_days".into(),
            json!({ "from": current.terms_days, "to": terms_days }),
        );
    }
    if owner != current.owner_actor {
        changes.insert(
            "owner_actor".into(),
            json!({ "from": current.owner_actor, "to": owner }),
        );
    }
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let custom_outcome = if input.custom.is_some() {
        Some(super::custom_fields::validate_write(
            cx,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Vendor,
            &current.custom,
            input.custom.as_ref(),
        )?)
    } else {
        None
    };
    let custom_changed = custom_outcome.as_ref().is_some_and(|o| o.changed);
    if changes.is_empty() && !custom_changed {
        if input.custom.is_some() {
            return Err(CommandError::Conflict("no custom fields changed".into()));
        }
        let mut out = json!(current);
        super::custom_fields::attach_read_fields(
            &mut out,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Vendor,
            &current.custom,
            false,
        );
        return Ok(out);
    }
    if cx.actor.kind != ActorKind::Person
        && (changes.contains_key("name") || changes.contains_key("email"))
    {
        return Err(CommandError::Forbidden(
            "only a person can change a vendor's name or email: they decide which invoices match it and where payment-detail invitations go".into(),
        ));
    }
    if cx.actor.kind != ActorKind::Person && changes.contains_key("owner_actor") {
        return Err(CommandError::Forbidden(
            "only a person can change who owns a vendor: the owner sees the vendor and its requests".into(),
        ));
    }
    let mut v = if !changes.is_empty() {
        let mut updated =
            store::update_vendor(&mut cx.tx, current.id, &name, email.as_deref(), terms_days)
                .await?
                .ok_or(CommandError::NotFound("vendor"))?;
        if owner != current.owner_actor {
            updated = store::set_vendor_owner(&mut cx.tx, current.id, owner.as_deref())
                .await?
                .ok_or(CommandError::NotFound("vendor"))?;
        }
        cx.emit(
            "vendor.updated",
            updated.id,
            json!({ "vendor_id": updated.id, "changes": changes }),
        )
        .await?;
        updated
    } else {
        current
    };
    if let Some(outcome) = custom_outcome
        && outcome.changed
    {
        store::custom_fields::set_vendor_custom(&mut cx.tx, v.id, &outcome.merged).await?;
        v.custom = outcome.merged;
        cx.emit(
            "vendor.custom_changed",
            v.id,
            json!({
                "vendor_id": v.id,
                "from": outcome.before,
                "to": outcome.after,
            }),
        )
        .await?;
    }
    let mut out = json!(v);
    super::custom_fields::attach_read_fields(
        &mut out,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Vendor,
        &v.custom,
        false,
    );
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRemittanceEmail {
    vendor_id: Uuid,
    email: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorOnly {
    vendor_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRemittanceMode {
    vendor_id: Uuid,
    mode: String,
}

fn remit_email(raw: &str) -> Result<String, CommandError> {
    let email = raw.trim().to_lowercase();
    let ok = email.len() <= 320
        && !email.contains(char::is_whitespace)
        && !email.chars().any(char::is_control)
        && match email.split_once('@') {
            Some((local, domain)) => !local.is_empty() && domain.contains('.'),
            None => false,
        };
    if ok {
        Ok(email)
    } else {
        Err(CommandError::Invalid(format!(
            "{email} isn't an email address"
        )))
    }
}

/// Set where this vendor's remittance emails go. A person-only address,
/// deliberately separate from the vendor's contact email, which agents
/// and extraction can write.
pub async fn set_remittance_email(
    cx: &mut Cx<'_>,
    input: SetRemittanceEmail,
) -> Result<Value, CommandError> {
    let email = remit_email(&input.email)?;
    let current = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if current.remittance_email.as_deref() == Some(email.as_str()) {
        return Err(CommandError::Conflict(
            "that is already the vendor's remittance address".into(),
        ));
    }
    let v = store::set_vendor_remittance_email(&mut cx.tx, current.id, Some(&email))
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    cx.emit(
        "vendor.remittance_email_set",
        v.id,
        json!({ "vendor_id": v.id, "from": current.remittance_email, "to": email }),
    )
    .await?;
    Ok(json!(v))
}

pub async fn clear_remittance_email(
    cx: &mut Cx<'_>,
    input: VendorOnly,
) -> Result<Value, CommandError> {
    let current = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if current.remittance_email.is_none() {
        return Err(CommandError::Conflict(
            "the vendor has no remittance address to clear".into(),
        ));
    }
    let v = store::set_vendor_remittance_email(&mut cx.tx, current.id, None)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    cx.emit(
        "vendor.remittance_email_cleared",
        v.id,
        json!({ "vendor_id": v.id, "from": current.remittance_email, "to": null }),
    )
    .await?;
    Ok(json!(v))
}

/// follow the company setting (default), always send, or never send.
pub async fn set_remittance_mode(
    cx: &mut Cx<'_>,
    input: SetRemittanceMode,
) -> Result<Value, CommandError> {
    if !["follow", "always", "never"].contains(&input.mode.as_str()) {
        return Err(CommandError::Invalid(
            "mode is follow, always or never".into(),
        ));
    }
    let current = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if current.remittance_mode == input.mode {
        return Err(CommandError::Conflict(format!(
            "the vendor's remittances already {}",
            match input.mode.as_str() {
                "always" => "always send",
                "never" => "never send",
                _ => "follow the company setting",
            }
        )));
    }
    let v = store::set_vendor_remittance_mode(&mut cx.tx, current.id, &input.mode)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    cx.emit(
        "vendor.remittance_mode_set",
        v.id,
        json!({ "vendor_id": v.id, "from": current.remittance_mode, "to": input.mode }),
    )
    .await?;
    Ok(json!(v))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveAccount {
    vendor_id: Uuid,
    account_id: Uuid,
}

pub async fn remove_account(cx: &mut Cx<'_>, input: RemoveAccount) -> Result<Value, CommandError> {
    let account = store::delete_vendor_account(&mut cx.tx, input.vendor_id, input.account_id)
        .await?
        .ok_or(CommandError::NotFound("account number"))?;
    cx.emit(
        "vendor.account_removed",
        input.vendor_id,
        json!({ "vendor_id": input.vendor_id, "account_number": account.account_number, "location": account.location }),
    )
    .await?;
    Ok(json!(account))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkExternal {
    vendor_id: Uuid,
    source: String,
    external_id: String,
}

/// Link a Payvy vendor to its id in another system, once per source.
/// The same link again is a no-op. A different id, or another vendor
/// already holding this id, is refused.
pub async fn link_external(cx: &mut Cx<'_>, input: LinkExternal) -> Result<Value, CommandError> {
    let source = text(Some(input.source))
        .ok_or_else(|| CommandError::Invalid("source is required".into()))?;
    let external_id = text(Some(input.external_id))
        .ok_or_else(|| CommandError::Invalid("external_id is required".into()))?;
    store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let links = store::purchase_orders::vendor_links_touching(
        &mut cx.tx,
        &source,
        input.vendor_id,
        &external_id,
    )
    .await?;
    let same = links
        .iter()
        .any(|l| l.vendor_id == input.vendor_id && l.external_id == external_id);
    if links
        .iter()
        .any(|l| l.vendor_id == input.vendor_id && l.external_id != external_id)
    {
        return Err(CommandError::Conflict(
            "this vendor is already linked to a different id for that source".into(),
        ));
    }
    if links.iter().any(|l| l.vendor_id != input.vendor_id) {
        return Err(CommandError::Conflict(
            "that external id is already linked to another vendor".into(),
        ));
    }
    if !same {
        store::purchase_orders::insert_vendor_link(
            &mut cx.tx,
            cx.org,
            input.vendor_id,
            &source,
            &external_id,
            &cx.actor.name,
            cx.now,
        )
        .await?;
        cx.emit(
            "vendor.external_linked",
            input.vendor_id,
            json!({ "vendor_id": input.vendor_id, "source": source, "external_id": external_id }),
        )
        .await?;
    }
    Ok(json!({
        "vendor_id": input.vendor_id,
        "source": source,
        "external_id": external_id,
        "outcome": if same { "unchanged" } else { "linked" },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddPageRule {
    vendor_id: Uuid,
    page_kind: String,
}

/// Adds an active page rule for a vendor (person-only via registry).
pub async fn page_rule_add(cx: &mut Cx<'_>, input: AddPageRule) -> Result<Value, CommandError> {
    let kind = payvy_domain::extraction::PageKind::parse_rule_kind(&input.page_kind)
        .map_err(CommandError::Invalid)?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let rule = store::insert_vendor_page_rule(
        &mut cx.tx,
        cx.org,
        vendor.id,
        kind.as_str(),
        &cx.actor.name,
        cx.now,
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "{} already has an active rule for {} pages",
            vendor.name,
            kind.as_str()
        ))
    })?;
    cx.emit(
        "vendor.page_rule_added",
        vendor.id,
        json!({
            "rule_id": rule.id,
            "vendor_id": vendor.id,
            "page_kind": rule.page_kind,
        }),
    )
    .await?;
    Ok(json!(rule))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetirePageRule {
    rule_id: Uuid,
}

/// Retires an active vendor page rule (person-only via registry).
pub async fn page_rule_retire(
    cx: &mut Cx<'_>,
    input: RetirePageRule,
) -> Result<Value, CommandError> {
    let existing = store::get_vendor_page_rule(&mut cx.tx, input.rule_id)
        .await?
        .ok_or(CommandError::NotFound("page rule"))?;
    if existing.status != "active" {
        return Err(CommandError::Conflict(
            "this page rule is already retired".into(),
        ));
    }
    let rule = store::retire_vendor_page_rule(&mut cx.tx, existing.id, &cx.actor.name, cx.now)
        .await?
        .ok_or_else(|| CommandError::Conflict("this page rule is already retired".into()))?;
    cx.emit(
        "vendor.page_rule_retired",
        rule.vendor_id,
        json!({
            "rule_id": rule.id,
            "vendor_id": rule.vendor_id,
            "page_kind": rule.page_kind,
        }),
    )
    .await?;
    Ok(json!(rule))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPreferredBank {
    vendor_id: Uuid,
    /// A live paying connection that can send payments, or null to go
    /// back to the company's default bank.
    #[serde(deserialize_with = "explicit_option")]
    connection_id: Option<Uuid>,
    reason: Option<String>,
}

fn explicit_option<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    Option::deserialize(d)
}

/// `vendor.set_preferred_bank` (#242): the bank this vendor is paid
/// through when it has an accepted payee there; release offers the others,
/// and auto-pay uses it, else the default, never another. Person-only.
pub async fn set_preferred_bank(
    cx: &mut Cx<'_>,
    input: SetPreferredBank,
) -> Result<Value, CommandError> {
    use super::provider::{Capability, Provider};
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let vendor = store::lock_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let bank = match input.connection_id {
        Some(id) => {
            let c = super::bank::live_by_id(cx, id).await?;
            if !Provider::of(&c)?.can(Capability::Pay) {
                return Err(Provider::of(&c)?.unsupported(Capability::Pay));
            }
            Some(c)
        }
        None => None,
    };
    let before = store::vendor_preferred_connection(&mut cx.tx, vendor.id).await?;
    if !store::set_vendor_preferred_connection(&mut cx.tx, vendor.id, input.connection_id).await? {
        return Err(CommandError::Conflict(match &bank {
            Some(c) => format!(
                "{} is already {}'s preferred bank",
                c.account_name, vendor.name
            ),
            None => format!("{} has no preferred bank", vendor.name),
        }));
    }
    let payee = match &bank {
        Some(c) => store::active_payee_on(&mut cx.tx, vendor.id, c.id).await?,
        None => None,
    };
    cx.emit(
        "vendor.preferred_bank_set",
        vendor.id,
        json!({ "vendor_id": vendor.id, "connection_id": input.connection_id,
                "account_name": bank.as_ref().map(|c| c.account_name.clone()),
                "previous_connection_id": before, "reason": text(input.reason) }),
    )
    .await?;
    let note = match (&bank, &payee) {
        (Some(c), Some(_)) => format!(
            "{} is paid through {} from now on, by release and by auto-pay.",
            vendor.name, c.account_name
        ),
        (Some(c), None) => format!(
            "{} has no accepted payee at {} yet: until a person accepts one there, release offers its other banks and auto-pay uses the default bank.",
            vendor.name, c.account_name
        ),
        (None, _) => format!(
            "{} is paid through the company's default bank.",
            vendor.name
        ),
    };
    Ok(
        json!({ "vendor_id": vendor.id, "preferred_connection_id": input.connection_id,
               "note": note }),
    )
}

// ── Vendor markers ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddMarker {
    vendor_id: Uuid,
    document_id: Uuid,
    quote: String,
    page: Option<u32>,
    source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireMarker {
    marker_id: Uuid,
    reason: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListMarkers {
    vendor_id: Option<Uuid>,
    #[serde(default)]
    include_retired: bool,
}

pub(super) fn parse_marker_source(raw: Option<&str>) -> Result<&'static str, CommandError> {
    match raw.unwrap_or("person_selected") {
        "person_selected" => Ok("person_selected"),
        "printed_name" => Ok("printed_name"),
        other => Err(CommandError::Invalid(format!(
            "source must be person_selected or printed_name, got {other:?}"
        ))),
    }
}

fn has_source_text_for(
    pages: &[payvy_domain::invoice_evidence::SourcePage],
    page: Option<u32>,
) -> bool {
    match page {
        Some(n) => pages.iter().any(|p| p.page == n && p.text.is_some()),
        None => pages.iter().any(|p| p.text.is_some()),
    }
}

fn locate_quote_page(
    quote: &str,
    page: Option<u32>,
    pages: &[payvy_domain::invoice_evidence::SourcePage],
) -> Option<u32> {
    match page {
        Some(n) => {
            payvy_domain::invoice_evidence::quote_located(quote, Some(n), pages).then_some(n)
        }
        None => pages.iter().find_map(|p| {
            payvy_domain::invoice_evidence::quote_located(
                quote,
                Some(p.page),
                std::slice::from_ref(p),
            )
            .then_some(p.page)
        }),
    }
}

/// Loads `source_pages` for `doc`, preferring stored `analysis["source_pages"]`
/// and falling back to `source_text::read` from storage when the needed page(s)
/// are missing. Call before taking write locks.
pub(super) async fn load_marker_source_pages(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    page: Option<u32>,
    release_tx_for_io: bool,
) -> Result<
    (
        Vec<payvy_domain::invoice_evidence::SourcePage>,
        Option<String>,
    ),
    CommandError,
> {
    let extractions = store::document_extractions(&mut cx.tx, doc.id).await?;
    let latest_read = extractions.iter().find(|e| e.status == "read");
    let printed_vendor_name = latest_read
        .and_then(|e| e.draft.as_ref())
        .and_then(|d| d["vendor_name"].as_str())
        .map(str::to_owned);
    let stored: Vec<payvy_domain::invoice_evidence::SourcePage> = latest_read
        .and_then(|e| e.analysis.as_ref())
        .and_then(|a| serde_json::from_value(a["source_pages"].clone()).ok())
        .unwrap_or_default();
    if has_source_text_for(&stored, page) {
        return Ok((stored, printed_vendor_name));
    }
    let Ok(storage) = cx.storage() else {
        return Ok((stored, printed_vendor_name));
    };
    let arrangement = super::documents::current_arrangement(cx, doc.id).await?;
    let originals =
        super::reading_files::ReadingFiles::capture(cx, doc, arrangement.as_ref()).await?;
    let target_pages: Vec<u32> = match page {
        Some(p) => vec![p],
        None => {
            let (doc_pages, hint) = super::documents::pages_to_read(cx, doc).await?;
            let vis = hint.unwrap_or(doc_pages);
            if vis.is_empty() { vec![1] } else { vis }
        }
    };
    if release_tx_for_io && !cx.preview {
        let next = cx.store.begin(cx.org).await?;
        let previous = std::mem::replace(&mut cx.tx, next);
        previous.commit().await.map_err(anyhow::Error::from)?;
    }
    let fetched = match originals.fetch(storage).await {
        Ok(files) => originals.source_text(&files, &target_pages).await,
        Err(_) => stored,
    };
    Ok((fetched, printed_vendor_name))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn save_marker(
    cx: &mut Cx<'_>,
    vendor: &store::Vendor,
    document_id: Uuid,
    quote: &str,
    page: Option<u32>,
    source: &'static str,
    source_pages: &[payvy_domain::invoice_evidence::SourcePage],
    printed_vendor_name: Option<&str>,
    allow_same_vendor_noop: bool,
    exclude_recheck_doc: Option<Uuid>,
) -> Result<Option<(store::VendorMarker, Vec<Uuid>)>, CommandError> {
    let org = store::organization(&mut cx.tx, cx.org)
        .await?
        .ok_or(CommandError::NotFound("organization"))?;
    let trimmed = quote.trim();
    let key = payvy_domain::vendor_markers::validate_marker(trimmed, &org.name)
        .map_err(CommandError::Invalid)?;
    if page == Some(0) {
        return Err(CommandError::Invalid("page must be >= 1".into()));
    }
    let located_page = locate_quote_page(trimmed, page, source_pages);
    let grounded = located_page.is_some()
        || (source == "printed_name"
            && page.is_none()
            && printed_vendor_name
                .map(payvy_domain::vendor_markers::marker_key)
                .as_deref()
                == Some(key.as_str()));
    if !grounded {
        return Err(CommandError::Invalid(match page {
            Some(p) => format!("quote {trimmed:?} was not found on page {p} of this document"),
            None => format!("quote {trimmed:?} was not found in this document's text"),
        }));
    }
    store::lock_vendor_marker(&mut cx.tx, cx.org, &key).await?;
    if let Some(existing) = store::live_vendor_marker_by_key(&mut cx.tx, &key).await? {
        if existing.vendor_id != vendor.id {
            let other_name = store::get_vendor(&mut cx.tx, existing.vendor_id)
                .await?
                .map_or_else(|| existing.vendor_id.to_string(), |v| v.name);
            return Err(CommandError::Conflict(format!(
                "Marker {:?} is already remembered for {other_name}",
                existing.quote
            )));
        }
        if allow_same_vendor_noop {
            return Ok(None);
        }
        return Err(CommandError::Conflict(format!(
            "{} already has marker {:?}",
            vendor.name, existing.quote
        )));
    }
    let page_i32 = located_page
        .map(i32::try_from)
        .transpose()
        .map_err(|_| CommandError::Invalid("page number is out of range".into()))?;
    let marker = store::insert_vendor_marker(
        &mut cx.tx,
        cx.org,
        &store::NewVendorMarker {
            vendor_id: vendor.id,
            quote: trimmed,
            key: &key,
            document_id,
            page: page_i32,
            source,
            created_by: &cx.actor.name,
            created_at: cx.now,
        },
    )
    .await?
    .ok_or_else(|| CommandError::Conflict(format!("marker {trimmed:?} is already remembered")))?;
    cx.emit(
        "vendor.marker_added",
        vendor.id,
        json!({
            "marker_id": marker.id,
            "vendor_id": vendor.id,
            "quote": marker.quote,
            "key": marker.key,
            "document_id": marker.document_id,
            "page": marker.page,
            "source": marker.source,
        }),
    )
    .await?;
    let rematched = super::extract::recheck_unmatched_inbox(cx, exclude_recheck_doc).await?;
    Ok(Some((marker, rematched)))
}

/// `vendor.marker_add`: person-only, Prepare. Grounds the quote against the
/// document's page text, saves the marker, emits `vendor.marker_added`, and
/// re-checks unmatched inbox documents using stored page text.
pub async fn marker_add(cx: &mut Cx<'_>, input: AddMarker) -> Result<Value, CommandError> {
    let source = parse_marker_source(input.source.as_deref())?;
    if input.page == Some(0) {
        return Err(CommandError::Invalid("page must be >= 1".into()));
    }
    store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let (source_pages, printed_vendor_name) =
        load_marker_source_pages(cx, &doc, input.page, true).await?;

    // Re-check permissions and entities after any storage/OCR I/O.
    cx.roles = crate::permissions::roles(&mut cx.tx, cx.actor).await?;
    if !cx.can("vendor.marker_add") {
        return Err(CommandError::Forbidden(
            "Permission changed while grounding vendor marker".into(),
        ));
    }
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;

    let (marker, rematched) = save_marker(
        cx,
        &vendor,
        input.document_id,
        &input.quote,
        input.page,
        source,
        &source_pages,
        printed_vendor_name.as_deref(),
        false,
        None,
    )
    .await?
    .ok_or_else(|| CommandError::Conflict("marker already exists".into()))?;
    let mut out = json!(marker);
    out["rematched_documents"] = json!(rematched);
    Ok(out)
}

/// `vendor.marker_retire`: person-only, Prepare. Retires a live marker with a
/// reason so future readings stop matching by it.
pub async fn marker_retire(cx: &mut Cx<'_>, input: RetireMarker) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason is required".into()))?;
    if reason.chars().count() > 500 {
        return Err(CommandError::Invalid(
            "reason is at most 500 characters".into(),
        ));
    }
    let existing = store::get_vendor_marker(&mut cx.tx, input.marker_id)
        .await?
        .ok_or(CommandError::NotFound("vendor marker"))?;
    if existing.retired_at.is_some() {
        return Err(CommandError::Conflict(
            "this vendor marker is already retired".into(),
        ));
    }
    let marker =
        store::retire_vendor_marker(&mut cx.tx, existing.id, &cx.actor.name, cx.now, &reason)
            .await?
            .ok_or_else(|| {
                CommandError::Conflict("this vendor marker is already retired".into())
            })?;
    cx.emit(
        "vendor.marker_retired",
        marker.vendor_id,
        json!({
            "marker_id": marker.id,
            "vendor_id": marker.vendor_id,
            "quote": marker.quote,
            "key": marker.key,
            "reason": reason,
        }),
    )
    .await?;
    Ok(json!(marker))
}

/// `vendor.marker_list`: lists vendor markers (live only by default; agents
/// may list markers).
pub async fn marker_list(cx: &mut Cx<'_>, input: ListMarkers) -> Result<Value, CommandError> {
    if let Some(vid) = input.vendor_id {
        store::get_vendor(&mut cx.tx, vid)
            .await?
            .ok_or(CommandError::NotFound("vendor"))?;
    }
    let markers =
        store::list_vendor_markers(&mut cx.tx, input.vendor_id, input.include_retired).await?;
    Ok(json!({ "markers": markers }))
}
