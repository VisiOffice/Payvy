//! Entering a vendor's bank details for Airwallex (#212).
//!
//! `bank.recipient_form` asks Airwallex which fields a beneficiary needs
//! for a rail and entity type (its form schema) and `vendor.create_recipient`
//! sends a person's values for those fields: the preview has Airwallex
//! validate them, which lists every field error at once and creates
//! nothing; the commit creates the beneficiary once and proposes it as the
//! vendor's payee with its destination fingerprint. A second person
//! accepts it as for any payee.
//!
//! The numbers go straight to Airwallex. They are never stored, logged, or
//! put in a result, event or error: what comes back is the beneficiary's id,
//! last four and fingerprint, and Airwallex's error texts are scrubbed by
//! the client. Creating is never retried (Airwallex documents no
//! idempotency key for it): an unclear answer asks the person to look in
//! Airwallex and propose the beneficiary if it is there.
//!
//! Creating needs Beneficiaries Write, which can't be probed without
//! creating, so like Transfers Write it is `unknown` until Airwallex first
//! answers, and once refused Payvy asks for a new key before trying again.
//!
//! Phase 1 is US bank accounts in USD (ACH, Fedwire, FedNow, paper check).
//! The form comes from Airwallex, so another country is a new scenario
//! here, not new form code.
//!
//! Each form is kept in memory for a month per connection and scenario, as
//! Airwallex recommends refreshing cached schemas monthly. It is
//! Airwallex's description of a form, not company data and not secret, so
//! it needs no table: a restart costs one call per form.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use payvy_pay::airwallex::{
    Airwallex, AirwallexRail, Beneficiary, BeneficiaryError, BeneficiaryForm,
    BeneficiarySchemaQuery, EntityType, FIXED_PATHS, FieldError, NewBeneficiary,
};
use payvy_pay::{BankError, Method};
use payvy_store::{self as store, BankConnection};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::provider::{self, Capability, Provider};
use super::{CommandError, Cx, airwallex, bank};

/// Phase 1: US bank accounts in USD, with US addresses.
const BANK_COUNTRY: &str = "US";
const CURRENCY: &str = "USD";
const ADDRESS_COUNTRY: &str = "US";
/// How long a form is used before Airwallex is asked again.
const FORM_LIFETIME: Duration = Duration::days(30);
/// No field Airwallex asks for is longer.
const MAX_VALUE: usize = 500;

const WRITE_REFUSED: &str = "Airwallex refused this key permission to create beneficiaries; replace it (bank.replace_token) with one that has Beneficiaries Write, or add the beneficiary in Airwallex and choose it with vendor.propose_payee";

type FormKey = (Uuid, &'static str, &'static str, &'static str, EntityType);
type Forms = HashMap<FormKey, (DateTime<Utc>, Arc<BeneficiaryForm>)>;

static FORMS: LazyLock<Mutex<Forms>> = LazyLock::new(Default::default);

fn query(rail: AirwallexRail, entity: EntityType) -> BeneficiarySchemaQuery {
    BeneficiarySchemaQuery {
        bank_country: BANK_COUNTRY.into(),
        currency: CURRENCY.into(),
        rail,
        entity_type: entity,
        address_country: ADDRESS_COUNTRY.into(),
    }
}

fn rail_of(method: Method) -> Result<AirwallexRail, CommandError> {
    method.airwallex_rail().ok_or_else(|| {
        CommandError::Invalid(
            "Airwallex sends FedNow, not RTP (real_time_payment); choose ach, domestic_wire, fednow or check".into(),
        )
    })
}

fn entity_of(s: Option<&str>) -> Result<EntityType, CommandError> {
    match s.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(EntityType::Company),
        Some(s) => EntityType::parse(s)
            .ok_or_else(|| CommandError::Invalid("entity_type is company or personal".into())),
    }
}

/// Records what Airwallex said about Beneficiaries Write in its own
/// transaction, so it stands even though the command fails (or is a
/// preview, or the form). It is a fact about the key, like what connecting
/// probes.
async fn record_refused(cx: &Cx<'_>, c: &BankConnection) -> Result<(), CommandError> {
    let mut tx = cx.store.begin(cx.org).await?;
    store::airwallex::set_beneficiaries_write(&mut tx, c.id, "refused").await?;
    tx.commit().await.map_err(anyhow::Error::from)?;
    Ok(())
}

async fn refuse_if_known(cx: &mut Cx<'_>, c: &BankConnection) -> Result<(), CommandError> {
    if let Some(d) = store::airwallex::get(&mut cx.tx, c.id).await?
        && d.beneficiaries_write == "refused"
    {
        return Err(CommandError::Conflict(WRITE_REFUSED.into()));
    }
    Ok(())
}

/// Airwallex's form for this scenario: from memory when fetched in the
/// last month, otherwise asked again.
async fn form(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    rail: AirwallexRail,
    entity: EntityType,
) -> Result<(DateTime<Utc>, Arc<BeneficiaryForm>), CommandError> {
    let key: FormKey = (c.id, BANK_COUNTRY, CURRENCY, rail.as_str(), entity);
    if let Some((at, f)) = FORMS.lock().unwrap().get(&key)
        && cx.now - *at < FORM_LIFETIME
        && *at <= cx.now
    {
        return Ok((*at, f.clone()));
    }
    let client = airwallex::client(cx, c).await?;
    let fetched = match client.beneficiary_schema(&query(rail, entity)).await {
        Ok(f) => Arc::new(f),
        Err(BankError::Unauthorized(_)) => {
            record_refused(cx, c).await?;
            return Err(CommandError::Conflict(WRITE_REFUSED.into()));
        }
        Err(BankError::Refused(m)) => {
            return Err(CommandError::Bank(format!(
                "Airwallex has no beneficiary form for {} {} by {}: {m}",
                BANK_COUNTRY,
                CURRENCY,
                rail.as_str()
            )));
        }
        Err(e) => return Err(e.into()),
    };
    FORMS.lock().unwrap().insert(key, (cx.now, fetched.clone()));
    Ok((cx.now, fetched))
}

/// The fields a person fills in: enabled, and not one Payvy sets itself.
fn shown(form: &BeneficiaryForm) -> impl Iterator<Item = &payvy_pay::airwallex::FormField> {
    form.fields
        .iter()
        .filter(|f| f.enabled && !FIXED_PATHS.contains(&f.path.as_str()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipientForm {
    method: String,
    entity_type: Option<String>,
    /// Which paying bank's form; default: the first that has one.
    connection_id: Option<Uuid>,
}

/// `bank.recipient_form`: the fields to ask a person for.
pub async fn recipient_form(cx: &mut Cx<'_>, input: RecipientForm) -> Result<Value, CommandError> {
    const WHAT: Capability = Capability::CreatePayees;
    let method = Method::parse(&input.method).ok_or_else(|| {
        CommandError::Invalid("method is ach, check, domestic_wire or fednow".into())
    })?;
    let entity = entity_of(input.entity_type.as_deref())?;
    let c = bank::pick_kind(cx, input.connection_id, WHAT, Some(Provider::Airwallex)).await?;
    match provider::require(&c, WHAT)? {
        Provider::Airwallex => {}
        Provider::Mercury => {
            return Err(CommandError::Invalid(
                "Mercury's details are fixed: vendor.create_recipient lists them".into(),
            ));
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => return Err(p.unsupported(WHAT)),
    }
    let rail = rail_of(method)?;
    refuse_if_known(cx, &c).await?;
    let (fetched_at, form) = form(cx, &c, rail, entity).await?;
    let fields = field_views(&form);
    Ok(json!({
        "provider": "airwallex", "connection_id": c.id, "method": method,
        "entity_type": entity, "bank_country": BANK_COUNTRY, "currency": CURRENCY,
        "address_country": ADDRESS_COUNTRY, "fields": fields,
        "fetched_at": fetched_at, "refresh_after": fetched_at + FORM_LIFETIME,
        "next": "send the values as fields (keyed by path) to vendor.create_recipient; a person previews and confirms it",
    }))
}

/// The fields a person fills in, as the web form shows them.
fn field_views(form: &BeneficiaryForm) -> Vec<Value> {
    shown(form)
        .map(|f| {
            let select = matches!(f.kind.as_str(), "SELECT" | "RADIO") && !f.options.is_empty();
            json!({
                "path": f.path, "label": f.label, "description": f.description,
                "example": f.example, "required": f.required, "pattern": f.pattern,
                "default": f.default,
                "input": if select { "select" } else { "text" },
                "options": if select { json!(f.options) } else { json!([]) },
            })
        })
        .collect()
}

// ── The vendor portal (#184) ────────────────────────────────────────────────
//
// A vendor contact fills in the same form for its own bank details. The
// values are checked against the form and validated by Airwallex (which
// creates nothing), then sealed and held. The beneficiary is created from
// them (#213) at once, or when a person accepts them if the company
// requires that (#234): [`held_ready`] then [`create_held`], once. Errors
// that only a person at the company can act on (the key's permissions)
// come back as they are here; the portal command words them for the
// vendor.

/// The form a vendor fills in: ACH to a US account in USD.
pub(super) async fn portal_form(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    entity_type: Option<&str>,
) -> Result<(EntityType, Vec<Value>), CommandError> {
    let entity = entity_of(entity_type)?;
    let rail = rail_of(Method::Ach)?;
    refuse_if_known(cx, c).await?;
    let (_, form) = form(cx, c, rail, entity).await?;
    Ok((entity, field_views(&form)))
}

/// A vendor's values checked against the form and validated by Airwallex,
/// which creates nothing. The details to hold: never logged, never stored
/// unsealed.
pub(super) async fn portal_check(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    entity_type: Option<&str>,
    fields: BTreeMap<String, String>,
) -> Result<(EntityType, NewBeneficiary), CommandError> {
    let entity = entity_of(entity_type)?;
    let rail = rail_of(Method::Ach)?;
    refuse_if_known(cx, c).await?;
    let (_, form) = form(cx, c, rail, entity).await?;
    let new = NewBeneficiary {
        schema: query(rail, entity),
        values: values(&form, vendor, fields)?,
    };
    let client = airwallex::client(cx, c).await?;
    match client.validate_beneficiary(&new).await {
        Ok(()) => Ok((entity, new)),
        Err(BeneficiaryError::Fields(e)) => Err(CommandError::Invalid(describe(&e, &form))),
        Err(BeneficiaryError::Bank(BankError::Unauthorized(_))) => {
            record_refused(cx, c).await?;
            Err(CommandError::Conflict(WRITE_REFUSED.into()))
        }
        Err(BeneficiaryError::Bank(BankError::Refused(m))) => Err(CommandError::Invalid(format!(
            "Airwallex refused these details, and nothing was created: {m}"
        ))),
        Err(BeneficiaryError::Bank(BankError::Unclear(m))) => Err(CommandError::Bank(m)),
    }
}

/// Everything creating a beneficiary from held portal values needs, got
/// before the attempt is recorded: nothing that fails here spends the one
/// attempt.
pub(super) struct HeldReady {
    form: Arc<BeneficiaryForm>,
    client: Arc<Airwallex>,
    rail: AirwallexRail,
    entity: EntityType,
}

pub(super) async fn held_ready(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    entity_type: &str,
) -> Result<HeldReady, CommandError> {
    let entity = entity_of(Some(entity_type))?;
    let rail = rail_of(Method::Ach)?;
    refuse_if_known(cx, c).await?;
    let (_, form) = form(cx, c, rail, entity).await?;
    let client = airwallex::client(cx, c).await?;
    Ok(HeldReady {
        form,
        client,
        rail,
        entity,
    })
}

/// What Airwallex said to creating a beneficiary from held values.
pub(super) enum HeldCreate {
    /// Created, as a USD beneficiary paid by ACH.
    Made(Beneficiary),
    /// No clear answer (or a beneficiary Payvy can't pay): it may exist.
    /// A person looks in Airwallex; Payvy never sends the values again.
    Unclear,
    /// Refused: nothing was created. Why, with no number in it; `key`
    /// when the company's key may not create beneficiaries.
    Refused { why: String, key: bool },
}

/// Sends a vendor's held values to Airwallex, once (#213). The caller has
/// recorded the attempt and committed it, and deleted the sealed values,
/// so a crash or an unclear answer never sends them again.
pub(super) async fn create_held(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    ready: HeldReady,
    values: BTreeMap<String, String>,
) -> Result<HeldCreate, CommandError> {
    let new = NewBeneficiary {
        schema: query(ready.rail, ready.entity),
        values,
    };
    let answer = ready.client.create_beneficiary(&new).await;
    drop(new);
    Ok(match answer {
        Ok(b) => {
            store::airwallex::set_beneficiaries_write(&mut cx.tx, c.id, "allowed").await?;
            if airwallex::payable(&b) && airwallex::has_rail(&b, ready.rail) {
                HeldCreate::Made(b)
            } else {
                tracing::warn!(connection = %c.id, beneficiary = %b.id,
                    "Airwallex created a beneficiary from portal details that Payvy can't pay by ACH");
                HeldCreate::Unclear
            }
        }
        Err(BeneficiaryError::Fields(e)) => HeldCreate::Refused {
            why: describe(&e, &ready.form),
            key: false,
        },
        Err(BeneficiaryError::Bank(BankError::Unauthorized(_))) => {
            record_refused(cx, c).await?;
            HeldCreate::Refused {
                why: WRITE_REFUSED.into(),
                key: true,
            }
        }
        Err(BeneficiaryError::Bank(BankError::Refused(m))) => HeldCreate::Refused {
            why: format!("Airwallex refused the beneficiary: {m}"),
            key: false,
        },
        Err(BeneficiaryError::Bank(BankError::Unclear(_))) => {
            tracing::warn!(connection = %c.id,
                "Airwallex gave no clear answer to creating a beneficiary from portal details; not retried");
            HeldCreate::Unclear
        }
    })
}

/// What `vendor.create_recipient` takes for Airwallex.
pub(super) struct Create {
    pub vendor_id: Uuid,
    pub method: String,
    pub entity_type: Option<String>,
    pub fields: BTreeMap<String, String>,
}

/// Every field error at once, by the form's labels. Paths and codes only:
/// the client already scrubbed any number from Airwallex's text.
fn describe(errors: &[FieldError], form: &BeneficiaryForm) -> String {
    let parts: Vec<String> = errors
        .iter()
        .map(|e| {
            let label = form
                .fields
                .iter()
                .find(|f| f.path == e.path)
                .map(|f| f.label.clone())
                .unwrap_or_else(|| e.path.clone());
            let mut why = e
                .message
                .clone()
                .unwrap_or_else(|| "not accepted".to_owned());
            if !e.code.is_empty() {
                why = format!("{why} (code {})", e.code);
            }
            let min = e.params["length_min"].as_i64();
            let max = e.params["length_max"].as_i64();
            match (min, max) {
                (Some(a), Some(b)) => why = format!("{why}, {a} to {b} characters"),
                (None, Some(b)) => why = format!("{why}, at most {b} characters"),
                (Some(a), None) => why = format!("{why}, at least {a} characters"),
                (None, None) => {}
            }
            format!("{label} [{}]: {why}", e.path)
        })
        .collect();
    format!(
        "Airwallex refused these details, and nothing was created: {}",
        parts.join("; ")
    )
}

/// A person's values checked against the form: every problem at once.
fn values(
    form: &BeneficiaryForm,
    vendor: &store::Vendor,
    given: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, CommandError> {
    let mut problems: Vec<String> = Vec::new();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut given: BTreeMap<String, String> = given
        .into_iter()
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    for (path, value) in &given {
        if FIXED_PATHS.contains(&path.as_str()) {
            problems.push(format!(
                "{path} is set by Payvy from the method and entity_type"
            ));
        } else if !shown(form).any(|f| &f.path == path) {
            problems.push(format!("Airwallex's form has no field {path}"));
        } else if value.chars().count() > MAX_VALUE {
            problems.push(format!("{path} is longer than {MAX_VALUE} characters"));
        }
    }
    for f in &form.fields {
        if FIXED_PATHS.contains(&f.path.as_str()) {
            continue;
        }
        if !f.enabled {
            // Shown to nobody: Airwallex's own value (e.g. routing type aba).
            if let Some(d) = f.default.as_deref().filter(|d| !d.is_empty()) {
                out.insert(f.path.clone(), d.to_owned());
            }
            continue;
        }
        match given.remove(&f.path) {
            Some(v) => {
                out.insert(f.path.clone(), v);
            }
            None if f.path == "nickname" => {
                out.insert(f.path.clone(), vendor.name.clone());
            }
            None if f.required => problems.push(format!("{} [{}] is required", f.label, f.path)),
            None => {}
        }
    }
    if problems.is_empty() {
        Ok(out)
    } else {
        Err(CommandError::Invalid(format!(
            "Check these fields: {}",
            problems.join("; ")
        )))
    }
}

/// `vendor.create_recipient` on an Airwallex connection.
pub(super) async fn create_recipient(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    input: Create,
) -> Result<Value, CommandError> {
    let method = Method::parse(&input.method).ok_or_else(|| {
        CommandError::Invalid("method is ach, check, domestic_wire or fednow".into())
    })?;
    let rail = rail_of(method)?;
    let entity = entity_of(input.entity_type.as_deref())?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    refuse_if_known(cx, c).await?;
    let (_, form) = form(cx, c, rail, entity).await?;
    let new = NewBeneficiary {
        schema: query(rail, entity),
        values: values(&form, &vendor, input.fields)?,
    };
    let recipient_name = [
        "beneficiary.bank_details.account_name",
        "beneficiary.company_name",
    ]
    .iter()
    .find_map(|p| new.values.get(*p).cloned())
    .unwrap_or_else(|| vendor.name.clone());
    let destination = new.display();
    let client = airwallex::client(cx, c).await?;

    if cx.preview {
        match client.validate_beneficiary(&new).await {
            Ok(()) => {}
            Err(BeneficiaryError::Fields(e)) => {
                return Err(CommandError::Invalid(describe(&e, &form)));
            }
            Err(BeneficiaryError::Bank(BankError::Unauthorized(_))) => {
                record_refused(cx, c).await?;
                return Err(CommandError::Conflict(WRITE_REFUSED.into()));
            }
            Err(BeneficiaryError::Bank(BankError::Refused(m))) => {
                return Err(CommandError::Invalid(format!(
                    "Airwallex refused these details, and nothing was created: {m}"
                )));
            }
            Err(BeneficiaryError::Bank(BankError::Unclear(m))) => {
                return Err(CommandError::Bank(format!(
                    "Airwallex didn't answer the check clearly ({m}); nothing was created. Review again"
                )));
            }
        }
        return Ok(json!({
            "vendor_name": vendor.name, "recipient_name": recipient_name, "method": method,
            "entity_type": entity, "destination": destination, "bank": c.account_name,
            "validated": true,
            "next": "Airwallex creates the beneficiary; a person accepts it as this vendor's payee before it's paid",
        }));
    }

    // Sent once. Whatever happens, never again from here.
    let made = match client.create_beneficiary(&new).await {
        Ok(b) => b,
        Err(BeneficiaryError::Fields(e)) => {
            return Err(CommandError::Invalid(describe(&e, &form)));
        }
        Err(BeneficiaryError::Bank(BankError::Unauthorized(_))) => {
            record_refused(cx, c).await?;
            return Err(CommandError::Conflict(WRITE_REFUSED.into()));
        }
        Err(BeneficiaryError::Bank(BankError::Refused(m))) => {
            return Err(CommandError::Bank(format!(
                "Airwallex refused the beneficiary: {m}"
            )));
        }
        Err(BeneficiaryError::Bank(BankError::Unclear(m))) => {
            tracing::warn!(connection = %c.id, vendor = %vendor.id,
                "Airwallex gave no clear answer to creating a beneficiary; not retried");
            return Err(CommandError::Bank(format!(
                "{m}. Airwallex may have created the beneficiary: look for it in Airwallex, and if it's there propose it with vendor.propose_payee instead of entering the details again. Payvy doesn't send them again"
            )));
        }
    };
    drop(new);
    store::airwallex::set_beneficiaries_write(&mut cx.tx, c.id, "allowed").await?;
    if !airwallex::payable(&made) || !airwallex::has_rail(&made, rail) {
        return Err(CommandError::Bank(format!(
            "Airwallex created beneficiary {} ({}) but not as a USD {} beneficiary; look at it in Airwallex",
            made.id,
            made.display,
            rail.as_str()
        )));
    }
    cx.emit(
        "vendor.recipient_created",
        vendor.id,
        json!({ "vendor_id": vendor.id, "provider": "airwallex", "recipient_id": made.id,
                "recipient_name": made.name, "method": method, "destination": made.display,
                "destination_fingerprint": made.fingerprint }),
    )
    .await?;
    let reason = format!("Details entered in Payvy by {}", cx.actor.name);
    let (_, view) =
        airwallex::propose_beneficiary(cx, c, &vendor, method, &made, Some(&reason), None).await?;
    Ok(json!({
        "proposal": view, "recipient_id": made.id,
        "next": "a person accepts it with vendor.accept_payee, after checking the details with the vendor by phone",
    }))
}
